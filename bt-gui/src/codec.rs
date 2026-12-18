//! IMA-ADPCM encoder and a drift-free linear resampler (host side of the wired UART audio link).

pub const TARGET_RATE: u32 = 44_100;
pub const PKT_FRAMES: usize = 512; // ~11.6 ms per framed packet (526 bytes on the wire)

const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];
const IMA_INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

pub struct ImaState {
    pub pred: i32,
    pub idx: i32,
}

impl ImaState {
    pub fn new() -> Self {
        Self { pred: 0, idx: 0 }
    }

    #[inline]
    pub fn encode(&mut self, sample: i16) -> u8 {
        let mut diff = sample as i32 - self.pred;
        let mut code = 0u8;
        if diff < 0 {
            code = 8;
            diff = -diff;
        }
        let step = IMA_STEP_TABLE[self.idx as usize];
        let mut delta = step >> 3;
        if diff >= step {
            code |= 4;
            diff -= step;
            delta += step;
        }
        let step2 = step >> 1;
        if diff >= step2 {
            code |= 2;
            diff -= step2;
            delta += step2;
        }
        let step4 = step >> 2;
        if diff >= step4 {
            code |= 1;
            delta += step4;
        }
        if (code & 8) != 0 {
            self.pred -= delta;
        } else {
            self.pred += delta;
        }
        self.pred = self.pred.clamp(-32768, 32767);
        self.idx = (self.idx + IMA_INDEX_TABLE[code as usize]).clamp(0, 88);
        code & 0x0F
    }
}

/// Continuous fractional phase-accumulator linear resampler.
/// Carries phase and the previous input sample seamlessly across WASAPI callback chunks
/// so 48 kHz -> 44.1 kHz (or any rate) has zero drift and zero boundary clicks.
pub struct Resampler {
    step: f64,
    phase: f64,
    prev_l: f32,
    prev_r: f32,
    has_prev: bool,
}

impl Resampler {
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            step: src_rate as f64 / dst_rate as f64,
            phase: 0.0,
            prev_l: 0.0,
            prev_r: 0.0,
            has_prev: false,
        }
    }

    pub fn process(&mut self, samples: &[f32], src_ch: usize, out: &mut Vec<(i16, i16)>) {
        let in_frames = samples.len() / src_ch;
        if in_frames == 0 {
            return;
        }
        let get_lr = |idx: usize| -> (f32, f32) {
            let base = idx * src_ch;
            let l = samples[base];
            let r = if src_ch >= 2 { samples[base + 1] } else { l };
            (l, r)
        };

        out.clear();
        if (self.step - 1.0).abs() < 1e-9 {
            out.reserve(in_frames);
            for i in 0..in_frames {
                let (l, r) = get_lr(i);
                out.push((
                    (l.clamp(-1.0, 1.0) * 32767.0) as i16,
                    (r.clamp(-1.0, 1.0) * 32767.0) as i16,
                ));
            }
            return;
        }

        if !self.has_prev {
            let (l, r) = get_lr(0);
            self.prev_l = l;
            self.prev_r = r;
            self.has_prev = true;
        }

        let est = ((in_frames as f64) / self.step).ceil() as usize + 2;
        out.reserve(est);
        while self.phase < in_frames as f64 {
            let idx = self.phase.floor() as isize;
            let frac = (self.phase - idx as f64) as f32;
            let (l0, r0) = if idx < 0 {
                (self.prev_l, self.prev_r)
            } else {
                get_lr(idx as usize)
            };
            let next_idx = idx + 1;
            let (l1, r1) = if next_idx >= in_frames as isize {
                (l0, r0)
            } else if next_idx < 0 {
                (self.prev_l, self.prev_r)
            } else {
                get_lr(next_idx as usize)
            };
            let l = l0 + (l1 - l0) * frac;
            let r = r0 + (r1 - r0) * frac;
            out.push((
                (l.clamp(-1.0, 1.0) * 32767.0) as i16,
                (r.clamp(-1.0, 1.0) * 32767.0) as i16,
            ));
            self.phase += self.step;
        }
        self.phase -= in_frames as f64;
        let (last_l, last_r) = get_lr(in_frames - 1);
        self.prev_l = last_l;
        self.prev_r = last_r;
    }
}

/// Frames PCM into `0xAA 0x55 "AD"` packets, one encoder state per output.
pub struct PacketEncoder {
    left: ImaState,
    right: ImaState,
    pub pending: Vec<(i16, i16)>,
}

impl PacketEncoder {
    pub fn new() -> Self {
        Self {
            left: ImaState::new(),
            right: ImaState::new(),
            pending: Vec::with_capacity(PKT_FRAMES * 2),
        }
    }

    /// Push frames; call `emit` for every complete packet.
    pub fn push(&mut self, frames: &[(i16, i16)], mut emit: impl FnMut(&[u8])) {
        self.pending.extend_from_slice(frames);
        let mut buf = Vec::with_capacity(14 + PKT_FRAMES);
        while self.pending.len() >= PKT_FRAMES {
            buf.clear();
            buf.extend_from_slice(&[0xAA, 0x55]);
            buf.extend_from_slice(b"AD");
            buf.extend_from_slice(&(PKT_FRAMES as u16).to_le_bytes());
            buf.extend_from_slice(&(self.left.pred as i16).to_le_bytes());
            buf.push(self.left.idx as u8);
            buf.push(0);
            buf.extend_from_slice(&(self.right.pred as i16).to_le_bytes());
            buf.push(self.right.idx as u8);
            buf.push(0);
            for i in 0..PKT_FRAMES {
                let (l, r) = self.pending[i];
                let nl = self.left.encode(l);
                let nr = self.right.encode(r);
                buf.push(nl | (nr << 4));
            }
            self.pending.drain(0..PKT_FRAMES);
            emit(&buf);
        }
    }
}
