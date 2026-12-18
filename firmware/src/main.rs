use core::ffi::{c_char, c_void, CStr};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use esp_idf_sys as sys;
use std::sync::Mutex;

macro_rules! info {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), "[INFO] {}", format_args!($($arg)*));
        let _ = std::io::stdout().flush();
    }};
}
macro_rules! warn {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), "[WARN] {}", format_args!($($arg)*));
        let _ = std::io::stdout().flush();
    }};
}

const NVS_NAMESPACE: &[u8] = b"bt_cfg\0";
const NVS_KEY_BDA: &[u8] = b"bda\0";
const NVS_KEY_NAME: &[u8] = b"name\0";

const AUDIO_UART_BAUD: i32 = 921_600;

/// Standard IMA-ADPCM tables (4:1 compression: 44.1 kHz stereo PCM 176.4 KB/s -> 44.1 KB/s).
const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];
const IMA_INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

#[inline]
fn ima_decode_nibble(nibble: u8, pred: &mut i32, idx: &mut i32) -> i16 {
    let step = IMA_STEP_TABLE[*idx as usize];
    let mut diff = step >> 3;
    if (nibble & 4) != 0 {
        diff += step;
    }
    if (nibble & 2) != 0 {
        diff += step >> 1;
    }
    if (nibble & 1) != 0 {
        diff += step >> 2;
    }
    if (nibble & 8) != 0 {
        *pred -= diff;
    } else {
        *pred += diff;
    }
    *pred = (*pred).clamp(-32768, 32767);
    *idx = (*idx + IMA_INDEX_TABLE[(nibble & 0x0F) as usize]).clamp(0, 88);
    *pred as i16
}

/// Fixed-slot compressed IMA-ADPCM packet ring buffer:
/// 60 slots x 524 bytes = 31,440 bytes DRAM (~697 ms of 44.1 kHz stereo audio, ~3.75x deeper than raw PCM!).
/// Self-contained packets make 4-byte PCM misalignment mathematically impossible.
const MAX_PKT_FRAMES: usize = 512;
const PKT_RING_CAP: usize = 60;
const PREBUFFER_PKTS: usize = 4; // ~46 ms low-latency cushion (wired UART has <5 ms jitter)

#[repr(C)]
#[derive(Copy, Clone)]
struct AdpcmSlot {
    frames: u16,
    pred_l: i16,
    idx_l: u8,
    pred_r: i16,
    idx_r: u8,
    data: [u8; MAX_PKT_FRAMES],
}

const EMPTY_SLOT: AdpcmSlot = AdpcmSlot {
    frames: 0,
    pred_l: 0,
    idx_l: 0,
    pred_r: 0,
    idx_r: 0,
    data: [0u8; MAX_PKT_FRAMES],
};

static mut PKT_RING: [AdpcmSlot; PKT_RING_CAP] = [EMPTY_SLOT; PKT_RING_CAP];
static PKT_HEAD: AtomicUsize = AtomicUsize::new(0); // written by UDP thread
static PKT_TAIL: AtomicUsize = AtomicUsize::new(0); // read by A2DP callback
static STREAMING_ACTIVE: AtomicBool = AtomicBool::new(false);
static PREBUFFER_READY: AtomicBool = AtomicBool::new(false);
static TONE_ENABLED: AtomicBool = AtomicBool::new(false);
static TOTAL_RX_BYTES: AtomicUsize = AtomicUsize::new(0);
static TOTAL_RX_PKTS: AtomicUsize = AtomicUsize::new(0);
static DROPPED_PKTS: AtomicUsize = AtomicUsize::new(0);
static UNDERRUNS: AtomicUsize = AtomicUsize::new(0);
/// Bytes seen outside a packet while streaming (non-zero = sync was lost on the wire).
static STRAY_BYTES: AtomicUsize = AtomicUsize::new(0);
/// Longest pause between two received packets, in ms (stream jitter on the wire).
static MAX_GAP_MS: AtomicUsize = AtomicUsize::new(0);

// Decoder cursor state owned exclusively by bt_a2d_data_cb (single consumer).
struct DecoderState {
    active: bool,
    slot_idx: usize,
    frame_pos: usize,
    frames: usize,
    pred_l: i32,
    idx_l: i32,
    pred_r: i32,
    idx_r: i32,
    last_l: i16,
    last_r: i16,
    empty_streak: u32,
}

static mut DEC_STATE: DecoderState = DecoderState {
    active: false,
    slot_idx: 0,
    frame_pos: 0,
    frames: 0,
    pred_l: 0,
    idx_l: 0,
    pred_r: 0,
    idx_r: 0,
    last_l: 0,
    last_r: 0,
    empty_streak: 0,
};

extern "C" {
    fn uart0_audio_init(baud_rate: i32) -> sys::esp_err_t;
    fn uart0_audio_read(buf: *mut u8, max_len: usize, timeout_ms: u32) -> i32;
}

#[inline]
fn pkt_ring_len() -> usize {
    let head = PKT_HEAD.load(Ordering::Acquire);
    let tail = PKT_TAIL.load(Ordering::Acquire);
    head.wrapping_sub(tail)
}

#[inline]
fn pkt_ring_free() -> usize {
    PKT_RING_CAP.saturating_sub(pkt_ring_len() + 1)
}

fn pkt_ring_clear() {
    let head = PKT_HEAD.load(Ordering::Acquire);
    PKT_TAIL.store(head, Ordering::Release);
    unsafe {
        let dec = core::ptr::addr_of_mut!(DEC_STATE);
        (*dec).active = false;
        (*dec).empty_streak = 0;
    }
}

fn pkt_ring_push(
    frames: usize,
    pred_l: i16,
    idx_l: u8,
    pred_r: i16,
    idx_r: u8,
    payload: &[u8],
) -> bool {
    let head = PKT_HEAD.load(Ordering::Relaxed);
    let tail = PKT_TAIL.load(Ordering::Acquire);
    if head.wrapping_sub(tail) >= PKT_RING_CAP - 1 {
        return false;
    }
    let idx = head % PKT_RING_CAP;
    unsafe {
        let slot = (core::ptr::addr_of_mut!(PKT_RING) as *mut AdpcmSlot).add(idx);
        (*slot).frames = frames as u16;
        (*slot).pred_l = pred_l;
        (*slot).idx_l = idx_l;
        (*slot).pred_r = pred_r;
        (*slot).idx_r = idx_r;
        let copy_len = frames.min(MAX_PKT_FRAMES).min(payload.len());
        core::ptr::copy_nonoverlapping(payload.as_ptr(), (*slot).data.as_mut_ptr(), copy_len);
    }
    PKT_HEAD.store(head.wrapping_add(1), Ordering::Release);
    true
}

#[derive(Clone)]
struct DiscoveredDevice {
    bda: [u8; 6],
    name: String,
}

static DISCOVERED: Mutex<Vec<DiscoveredDevice>> = Mutex::new(Vec::new());
static CURRENT_PEER: Mutex<Option<DiscoveredDevice>> = Mutex::new(None);
static SAVED_PEER: Mutex<Option<DiscoveredDevice>> = Mutex::new(None);
static AVRC_CONNECTED: AtomicBool = AtomicBool::new(false);
static AVRC_TL: AtomicUsize = AtomicUsize::new(0);
static LAST_VOL_PCT: AtomicUsize = AtomicUsize::new(75);
static HFP_CONNECTED: AtomicBool = AtomicBool::new(false);
static MIC_ACTIVE: AtomicBool = AtomicBool::new(false);
static MIC_RX_BYTES: AtomicUsize = AtomicUsize::new(0);
static BATTERY_PCT: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(-1);
static A2DP_CONNECTED: AtomicBool = AtomicBool::new(false);
static CONNECTING: AtomicBool = AtomicBool::new(false);
static AUTO_SCAN_ON_STOP: AtomicBool = AtomicBool::new(false);
static PHASE_IDX: AtomicUsize = AtomicUsize::new(0);

/// 100-sample 16-bit sine LUT (~441 Hz @ 44.1 kHz sample rate).
const SINE_LEN: usize = 100;
const SINE_LUT: [i16; SINE_LEN] = [
    0, 502, 1003, 1499, 1990, 2472, 2945, 3406, 3853, 4286, 4701, 5098, 5475, 5830, 6162, 6469,
    6750, 7004, 7230, 7426, 7592, 7727, 7831, 7903, 7944, 7952, 7928, 7872, 7784, 7664, 7513, 7332,
    7121, 6882, 6616, 6323, 6005, 5663, 5299, 4914, 4509, 4087, 3648, 3195, 2729, 2252, 1766, 1273,
    775, 274, -228, -729, -1227, -1720, -2206, -2683, -3150, -3604, -4043, -4466, -4871, -5257,
    -5622, -5964, -6283, -6577, -6845, -7085, -7298, -7481, -7635, -7758, -7850, -7910, -7939,
    -7936, -7901, -7834, -7736, -7607, -7448, -7259, -7041, -6796, -6523, -6225, -5902, -5556,
    -5188, -4799, -4391, -3966, -3525, -3070, -2602, -2124, -1637, -1144, -646, -145,
];

fn fmt_bda(bda: &[u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        bda[0], bda[1], bda[2], bda[3], bda[4], bda[5]
    )
}

fn check(err: sys::esp_err_t, step: &str) {
    if err != sys::ESP_OK {
        let name = unsafe {
            let p = sys::esp_err_to_name(err);
            if p.is_null() {
                "UNKNOWN"
            } else {
                CStr::from_ptr(p).to_str().unwrap_or("INVALID")
            }
        };
        panic!("{step} failed: {err} ({name})");
    }
}

/// Save remembered peer (MAC + name) into NVS flash.
fn nvs_save_peer(dev: &DiscoveredDevice) {
    unsafe {
        let mut handle: sys::nvs_handle_t = 0;
        let err = sys::nvs_open(
            NVS_NAMESPACE.as_ptr() as *const c_char,
            sys::nvs_open_mode_t_NVS_READWRITE,
            &mut handle,
        );
        if err != sys::ESP_OK {
            warn!("nvs_open(RW) failed: {err}");
            return;
        }
        let _ = sys::nvs_set_blob(
            handle,
            NVS_KEY_BDA.as_ptr() as *const c_char,
            dev.bda.as_ptr() as *const _,
            6,
        );
        let mut name_c = dev.name.as_bytes().to_vec();
        name_c.push(0);
        let _ = sys::nvs_set_str(
            handle,
            NVS_KEY_NAME.as_ptr() as *const c_char,
            name_c.as_ptr() as *const c_char,
        );
        let _ = sys::nvs_commit(handle);
        sys::nvs_close(handle);
    }
    if let Ok(mut s) = SAVED_PEER.lock() {
        *s = Some(dev.clone());
    }
    info!("Remembered '{}' [{}] in NVS.", dev.name, fmt_bda(&dev.bda));
}

/// Load remembered peer from NVS flash (if any).
fn nvs_load_peer() -> Option<DiscoveredDevice> {
    unsafe {
        let mut handle: sys::nvs_handle_t = 0;
        let err = sys::nvs_open(
            NVS_NAMESPACE.as_ptr() as *const c_char,
            sys::nvs_open_mode_t_NVS_READONLY,
            &mut handle,
        );
        if err != sys::ESP_OK {
            return None;
        }
        let mut bda = [0u8; 6];
        let mut bda_len: usize = 6;
        let err_bda = sys::nvs_get_blob(
            handle,
            NVS_KEY_BDA.as_ptr() as *const c_char,
            bda.as_mut_ptr() as *mut _,
            &mut bda_len,
        );
        if err_bda != sys::ESP_OK || bda_len != 6 {
            sys::nvs_close(handle);
            return None;
        }
        let mut name_buf = [0u8; 64];
        let mut name_len: usize = name_buf.len();
        let err_name = sys::nvs_get_str(
            handle,
            NVS_KEY_NAME.as_ptr() as *const c_char,
            name_buf.as_mut_ptr() as *mut c_char,
            &mut name_len,
        );
        sys::nvs_close(handle);

        let name = if err_name == sys::ESP_OK && name_len > 1 {
            String::from_utf8_lossy(&name_buf[..name_len - 1]).into_owned()
        } else {
            "(unknown)".to_string()
        };
        Some(DiscoveredDevice { bda, name })
    }
}

/// Forget remembered peer from NVS flash and remove Bluetooth bond key.
fn nvs_clear_peer(bda_opt: Option<[u8; 6]>) {
    unsafe {
        let mut handle: sys::nvs_handle_t = 0;
        let err = sys::nvs_open(
            NVS_NAMESPACE.as_ptr() as *const c_char,
            sys::nvs_open_mode_t_NVS_READWRITE,
            &mut handle,
        );
        if err == sys::ESP_OK {
            let _ = sys::nvs_erase_all(handle);
            let _ = sys::nvs_commit(handle);
            sys::nvs_close(handle);
        }
        if let Some(bda) = bda_opt {
            let _ = sys::esp_bt_gap_remove_bond_device(bda.as_ptr() as *mut u8);
        }
    }
    if let Ok(mut s) = SAVED_PEER.lock() {
        *s = None;
    }
    info!("Cleared saved device & removed Bluetooth bond.");
}

/// A2DP Source PCM audio callback: writes 44.1 kHz, 16-bit signed stereo PCM.
/// Pulls live audio from the TCP ring buffer when streaming, or optional 441 Hz tone.
unsafe extern "C" fn bt_a2d_data_cb(data: *mut u8, len: i32) -> i32 {
    if data.is_null() || len <= 0 {
        return 0;
    }
    let byte_len = (len as usize) & !3; // align to 4-byte stereo frame
    let out_bytes = core::slice::from_raw_parts_mut(data, byte_len);

    if !A2DP_CONNECTED.load(Ordering::Relaxed) {
        out_bytes.fill(0);
        return byte_len as i32;
    }

    if STREAMING_ACTIVE.load(Ordering::Relaxed) {
        if !PREBUFFER_READY.load(Ordering::Relaxed) {
            if pkt_ring_len() >= PREBUFFER_PKTS {
                PREBUFFER_READY.store(true, Ordering::Release);
            } else {
                out_bytes.fill(0);
                return byte_len as i32;
            }
        }

        let frames_needed = byte_len / 4;
        let out = core::slice::from_raw_parts_mut(data as *mut i16, frames_needed * 2);
        let dec = &mut *core::ptr::addr_of_mut!(DEC_STATE);
        let mut written = 0usize;

        while written < frames_needed {
            if !dec.active {
                let tail = PKT_TAIL.load(Ordering::Relaxed);
                let head = PKT_HEAD.load(Ordering::Acquire);
                if tail == head {
                    // Brief underrun: decay last sample smoothly toward 0 instead of hard pop
                    dec.empty_streak += 1;
                    UNDERRUNS.fetch_add(1, Ordering::Relaxed);
                    while written < frames_needed {
                        dec.last_l = (dec.last_l as i32 * 31 / 32) as i16;
                        dec.last_r = (dec.last_r as i32 * 31 / 32) as i16;
                        out[written * 2] = dec.last_l;
                        out[written * 2 + 1] = dec.last_r;
                        written += 1;
                    }
                    // Only enter full re-prebuffer if completely dry for >4 callbacks
                    if dec.empty_streak >= 4 {
                        PREBUFFER_READY.store(false, Ordering::Release);
                        dec.empty_streak = 0;
                    }
                    return byte_len as i32;
                }
                dec.empty_streak = 0;
                let s_idx = tail % PKT_RING_CAP;
                let slot = &*(core::ptr::addr_of!(PKT_RING) as *const AdpcmSlot).add(s_idx);
                dec.slot_idx = s_idx;
                dec.frame_pos = 0;
                dec.frames = slot.frames as usize;
                dec.pred_l = slot.pred_l as i32;
                dec.idx_l = (slot.idx_l as i32).clamp(0, 88);
                dec.pred_r = slot.pred_r as i32;
                dec.idx_r = (slot.idx_r as i32).clamp(0, 88);
                dec.active = true;
            }

            let slot = &*(core::ptr::addr_of!(PKT_RING) as *const AdpcmSlot).add(dec.slot_idx);
            let avail = dec.frames.saturating_sub(dec.frame_pos);
            let take = avail.min(frames_needed - written);
            for _ in 0..take {
                let b = slot.data[dec.frame_pos];
                let sl = ima_decode_nibble(b & 0x0F, &mut dec.pred_l, &mut dec.idx_l);
                let sr = ima_decode_nibble(b >> 4, &mut dec.pred_r, &mut dec.idx_r);
                dec.last_l = sl;
                dec.last_r = sr;
                out[written * 2] = sl;
                out[written * 2 + 1] = sr;
                dec.frame_pos += 1;
                written += 1;
            }
            if dec.frame_pos >= dec.frames {
                dec.active = false;
                let tail = PKT_TAIL.load(Ordering::Relaxed);
                PKT_TAIL.store(tail.wrapping_add(1), Ordering::Release);
            }
        }
        return byte_len as i32;
    }

    if TONE_ENABLED.load(Ordering::Relaxed) {
        let frames = byte_len / 4;
        let out = core::slice::from_raw_parts_mut(data as *mut i16, frames * 2);
        let mut idx = PHASE_IDX.load(Ordering::Relaxed);
        for f in 0..frames {
            let sample = SINE_LUT[idx];
            out[f * 2] = sample;
            out[f * 2 + 1] = sample;
            idx = (idx + 1) % SINE_LEN;
        }
        PHASE_IDX.store(idx, Ordering::Relaxed);
        return (frames * 4) as i32;
    }

    out_bytes.fill(0);
    byte_len as i32
}

// Audio packets arrive framed over UART0 (921,600 baud):
//   [0xAA, 0x55] + [b'A', b'D', frames:u16 LE, pred_l:i16 LE, idx_l:u8, 0, pred_r:i16 LE, idx_r:u8, 0] + [frames bytes]

fn uuid16_name(u: u16) -> &'static str {
    match u {
        0x1101 => "SPP (Serial Port)",
        0x1108 => "HSP (Headset)",
        0x110A => "A2DP Audio Source",
        0x110B => "A2DP Audio Sink",
        0x110C => "AVRCP Target",
        0x110E => "AVRCP Controller",
        0x110F => "AVRCP",
        0x1112 => "HSP Audio Gateway",
        0x111E => "HFP Hands-Free",
        0x111F => "HFP Audio Gateway",
        0x1124 => "HID",
        0x1200 => "PnP Information",
        0x1800 => "GAP (GATT)",
        0x1801 => "GATT",
        0x180F => "Battery Service (BLE)",
        _ => "Unknown/Vendor",
    }
}

fn avrc_key_name(code: u8) -> &'static str {
    match code {
        0x41 => "VOL_UP",
        0x42 => "VOL_DOWN",
        0x43 => "MUTE",
        0x44 => "PLAY",
        0x45 => "STOP",
        0x46 => "PAUSE",
        0x47 => "RECORD",
        0x48 => "REWIND",
        0x49 => "FAST_FORWARD",
        0x4B => "NEXT",
        0x4C => "PREV",
        _ => "OTHER",
    }
}

unsafe extern "C" fn bt_avrc_ct_cb(
    event: sys::esp_avrc_ct_cb_event_t,
    param: *mut sys::esp_avrc_ct_cb_param_t,
) {
    if param.is_null() {
        return;
    }
    match event {
        sys::esp_avrc_ct_cb_event_t_ESP_AVRC_CT_CONNECTION_STATE_EVT => {
            let cs = &(*param).conn_stat;
            AVRC_CONNECTED.store(cs.connected, Ordering::SeqCst);
            info!(
                "AVRCP CT {} [{}]",
                if cs.connected {
                    "CONNECTED"
                } else {
                    "DISCONNECTED"
                },
                fmt_bda(&cs.remote_bda)
            );
            if cs.connected {
                let _ = sys::esp_avrc_ct_send_get_rn_capabilities_cmd(0);
            }
        }
        sys::esp_avrc_ct_cb_event_t_ESP_AVRC_CT_REMOTE_FEATURES_EVT => {
            let rf = &(*param).rmt_feats;
            info!(
                "AVRCP remote features: mask=0x{:08X}, tg_flags=0x{:04X}",
                rf.feat_mask, rf.tg_feat_flag
            );
        }
        sys::esp_avrc_ct_cb_event_t_ESP_AVRC_CT_SET_ABSOLUTE_VOLUME_RSP_EVT => {
            let vol = (*param).set_volume_rsp.volume;
            let pct = ((vol as usize) * 100 + 63) / 127;
            LAST_VOL_PCT.store(pct, Ordering::Relaxed);
            info!("AVRCP volume confirmed: {vol}/127 (~{pct}%)");
        }
        sys::esp_avrc_ct_cb_event_t_ESP_AVRC_CT_CHANGE_NOTIFY_EVT => {
            let n = &(*param).change_ntf;
            if n.event_id == sys::esp_avrc_rn_event_ids_t_ESP_AVRC_RN_VOLUME_CHANGE as u8 {
                let vol = n.event_parameter.volume;
                let pct = ((vol as usize) * 100 + 63) / 127;
                LAST_VOL_PCT.store(pct, Ordering::Relaxed);
                info!("AVRCP headset volume changed: {vol}/127 (~{pct}%)");
            } else if n.event_id
                == sys::esp_avrc_rn_event_ids_t_ESP_AVRC_RN_BATTERY_STATUS_CHANGE as u8
            {
                info!("AVRCP headset battery status: {:?}", n.event_parameter.batt);
            } else {
                info!("AVRCP notify event_id={}", n.event_id);
            }
        }
        sys::esp_avrc_ct_cb_event_t_ESP_AVRC_CT_GET_RN_CAPABILITIES_RSP_EVT => {
            let caps = &(*param).get_rn_caps_rsp;
            info!(
                "AVRCP TG supported notify events: count={}, bits=0x{:04X}",
                caps.cap_count, caps.evt_set.bits
            );
        }
        _ => {}
    }
}

unsafe extern "C" fn bt_avrc_tg_cb(
    event: sys::esp_avrc_tg_cb_event_t,
    param: *mut sys::esp_avrc_tg_cb_param_t,
) {
    if param.is_null() {
        return;
    }
    match event {
        sys::esp_avrc_tg_cb_event_t_ESP_AVRC_TG_PASSTHROUGH_CMD_EVT => {
            let p = &(*param).psth_cmd;
            let state = if p.key_state == 0 { "PRESS" } else { "RELEASE" };
            info!(
                "HEADSET BTN: {} (0x{:02X}) [{state}]",
                avrc_key_name(p.key_code),
                p.key_code
            );
        }
        sys::esp_avrc_tg_cb_event_t_ESP_AVRC_TG_SET_ABSOLUTE_VOLUME_CMD_EVT => {
            let vol = (*param).set_abs_vol.volume;
            let pct = ((vol as usize) * 100 + 63) / 127;
            LAST_VOL_PCT.store(pct, Ordering::Relaxed);
            info!("HEADSET VOL: {vol}/127 (~{pct}%)");
        }
        sys::esp_avrc_tg_cb_event_t_ESP_AVRC_TG_REMOTE_FEATURES_EVT => {
            let rf = &(*param).rmt_feats;
            info!(
                "AVRCP TG remote features: mask=0x{:08X}, ct_flags=0x{:04X}",
                rf.feat_mask, rf.ct_feat_flag
            );
        }
        _ => {}
    }
}

/// Parse battery % from HFP AT strings like:
///   AT+IPHONEACCEV=2,1,7,2,0  -> battery = (7 + 1) * 10 = 80%
///   AT+BIEV=2,85              -> battery = 85%
fn parse_hfp_battery(at: &str) -> Option<i32> {
    let s = at.trim().strip_prefix("AT").unwrap_or(at.trim());
    if let Some(rest) = s.strip_prefix("+BIEV=") {
        let mut parts = rest.split(',');
        let ind = parts.next()?.trim().parse::<i32>().ok()?;
        let val = parts.next()?.trim().parse::<i32>().ok()?;
        if ind == 2 && (0..=100).contains(&val) {
            return Some(val);
        }
    } else if let Some(rest) = s.strip_prefix("+IPHONEACCEV=") {
        let nums: Vec<i32> = rest
            .split(',')
            .filter_map(|p| p.trim().parse::<i32>().ok())
            .collect();
        if nums.len() >= 3 {
            let count = nums[0] as usize;
            for i in 0..count {
                let k_idx = 1 + i * 2;
                let v_idx = k_idx + 1;
                if v_idx < nums.len() && nums[k_idx] == 1 && (0..=9).contains(&nums[v_idx]) {
                    return Some((nums[v_idx] + 1) * 10);
                }
            }
        }
    }
    None
}

unsafe extern "C" fn hf_ag_incoming_data_cb(_buf: *const u8, len: u32) {
    MIC_RX_BYTES.fetch_add(len as usize, Ordering::Relaxed);
}

unsafe extern "C" fn hf_ag_outgoing_data_cb(buf: *mut u8, len: u32) -> u32 {
    if !buf.is_null() && len > 0 {
        core::ptr::write_bytes(buf, 0, len as usize);
    }
    len
}

unsafe extern "C" fn bt_hf_ag_cb(
    event: sys::esp_hf_cb_event_t,
    param: *mut sys::esp_hf_cb_param_t,
) {
    if param.is_null() {
        return;
    }
    match event {
        sys::esp_hf_cb_event_t_ESP_HF_CONNECTION_STATE_EVT => {
            let c = &(*param).conn_stat;
            let connected = c.state
                == sys::esp_hf_connection_state_t_ESP_HF_CONNECTION_STATE_CONNECTED
                || c.state == sys::esp_hf_connection_state_t_ESP_HF_CONNECTION_STATE_SLC_CONNECTED;
            HFP_CONNECTED.store(connected, Ordering::SeqCst);
            info!(
                "HFP AG state={} [{}] (peer_feat=0x{:08X})",
                c.state,
                fmt_bda(&c.remote_bda),
                c.peer_feat
            );
        }
        sys::esp_hf_cb_event_t_ESP_HF_AUDIO_STATE_EVT => {
            let a = &(*param).audio_stat;
            let active = a.state == sys::esp_hf_audio_state_t_ESP_HF_AUDIO_STATE_CONNECTED
                || a.state == sys::esp_hf_audio_state_t_ESP_HF_AUDIO_STATE_CONNECTED_MSBC;
            MIC_ACTIVE.store(active, Ordering::SeqCst);
            if active {
                MIC_RX_BYTES.store(0, Ordering::Relaxed);
            }
            info!(
                "HFP AG audio state={} (mic={})",
                a.state,
                if active { "ON" } else { "OFF" }
            );
        }
        sys::esp_hf_cb_event_t_ESP_HF_VOLUME_CONTROL_EVT => {
            let v = &(*param).volume_control;
            info!(
                "HFP AG volume control: type={}, gain={}/15",
                v.type_, v.volume
            );
        }
        sys::esp_hf_cb_event_t_ESP_HF_CIND_RESPONSE_EVT => {
            let mut bda = (*param).cind_rep.remote_addr;
            info!("HFP AG CIND? -> responding OK");
            let _ = sys::esp_hf_ag_cind_response(
                bda.as_mut_ptr(),
                sys::esp_hf_call_status_t_ESP_HF_CALL_STATUS_NO_CALLS,
                sys::esp_hf_call_setup_status_t_ESP_HF_CALL_SETUP_STATUS_IDLE,
                sys::esp_hf_network_state_t_ESP_HF_NETWORK_STATE_AVAILABLE,
                5,
                sys::esp_hf_roaming_status_t_ESP_HF_ROAMING_STATUS_INACTIVE,
                5,
                sys::esp_hf_call_held_status_t_ESP_HF_CALL_HELD_STATUS_NONE,
            );
        }
        sys::esp_hf_cb_event_t_ESP_HF_COPS_RESPONSE_EVT => {
            let mut bda = (*param).cops_rep.remote_addr;
            let mut op = *b"ESP32\0";
            let _ = sys::esp_hf_ag_cops_response(bda.as_mut_ptr(), op.as_mut_ptr());
        }
        sys::esp_hf_cb_event_t_ESP_HF_IND_UPDATE_EVT => {
            let mut bda = (*param).ind_upd.remote_addr;
            let _ = sys::esp_hf_ag_devices_status_indchange(
                bda.as_mut_ptr(),
                sys::esp_hf_call_status_t_ESP_HF_CALL_STATUS_NO_CALLS,
                sys::esp_hf_call_setup_status_t_ESP_HF_CALL_SETUP_STATUS_IDLE,
                sys::esp_hf_network_state_t_ESP_HF_NETWORK_STATE_AVAILABLE,
                5,
            );
        }
        sys::esp_hf_cb_event_t_ESP_HF_UNAT_RESPONSE_EVT => {
            let u = &(*param).unat_rep;
            if !u.unat.is_null() {
                if let Ok(s) = CStr::from_ptr(u.unat).to_str() {
                    info!("HFP AT: {s}");
                    if let Some(pct) = parse_hfp_battery(s.trim()) {
                        BATTERY_PCT.store(pct, Ordering::Relaxed);
                        info!("HEADSET BATTERY: {pct}%");
                    }
                    let mut ok_resp = *b"OK\0";
                    let _ = sys::esp_hf_ag_unknown_at_send(
                        u.remote_addr.as_ptr() as *mut u8,
                        ok_resp.as_mut_ptr(),
                    );
                }
            }
        }
        sys::esp_hf_cb_event_t_ESP_HF_BCS_RESPONSE_EVT => {
            // Suppress repeated codec-choice log spam
        }
        other => {
            info!("HFP AG evt={other}");
        }
    }
}

/// Helper: add or update a discovered Bluetooth device and print it.
fn upsert_device(bda: [u8; 6], new_name: Option<&str>) {
    if let Ok(mut list) = DISCOVERED.lock() {
        if let Some((idx, existing)) = list.iter_mut().enumerate().find(|(_, d)| d.bda == bda) {
            if let Some(n) = new_name {
                if !n.is_empty() && existing.name != n {
                    existing.name = n.to_string();
                    info!(
                        "  [{}] '{}' [{}] (name resolved)",
                        idx,
                        existing.name,
                        fmt_bda(&bda)
                    );
                }
            }
            return;
        }
        let idx = list.len();
        let display = new_name.filter(|s| !s.is_empty()).unwrap_or("(unnamed)");
        info!("  [{}] '{}' [{}]", idx, display, fmt_bda(&bda));
        list.push(DiscoveredDevice {
            bda,
            name: display.to_string(),
        });
    }
}

/// GAP discovery callback: shows ALL discovered devices (BDNAME, EIR 0x09/0x08, and unnamed)
/// and requests remote names for unnamed Classic BT devices.
unsafe extern "C" fn bt_gap_cb(
    event: sys::esp_bt_gap_cb_event_t,
    param: *mut sys::esp_bt_gap_cb_param_t,
) {
    if param.is_null() {
        return;
    }
    if event == sys::esp_bt_gap_cb_event_t_ESP_BT_GAP_DISC_RES_EVT {
        let disc = &(*param).disc_res;
        let bda = disc.bda;
        let props = core::slice::from_raw_parts(disc.prop, disc.num_prop as usize);
        let mut found_name = false;

        for p in props {
            if p.val.is_null() || p.len <= 0 {
                continue;
            }
            if p.type_ == sys::esp_bt_gap_dev_prop_type_t_ESP_BT_GAP_DEV_PROP_BDNAME {
                let bytes = core::slice::from_raw_parts(p.val as *const u8, p.len as usize);
                if let Ok(s) = core::str::from_utf8(bytes) {
                    let clean = s.trim_end_matches('\0');
                    if !clean.is_empty() {
                        upsert_device(bda, Some(clean));
                        found_name = true;
                    }
                }
            } else if p.type_ == sys::esp_bt_gap_dev_prop_type_t_ESP_BT_GAP_DEV_PROP_EIR {
                let eir = core::slice::from_raw_parts(p.val as *const u8, p.len as usize);
                for eir_type in [0x09u8, 0x08u8] {
                    // 0x09 = Complete Local Name, 0x08 = Shortened Local Name
                    let mut name_len: u8 = 0;
                    let ptr = sys::esp_bt_gap_resolve_eir_data(
                        eir.as_ptr() as *mut u8,
                        eir_type,
                        &mut name_len,
                    );
                    if !ptr.is_null() && name_len > 0 {
                        let bytes = core::slice::from_raw_parts(ptr, name_len as usize);
                        if let Ok(s) = core::str::from_utf8(bytes) {
                            let clean = s.trim_end_matches('\0');
                            if !clean.is_empty() {
                                upsert_device(bda, Some(clean));
                                found_name = true;
                                break;
                            }
                        }
                    }
                }
            }
        }

        if !found_name {
            upsert_device(bda, None);
            let _ = sys::esp_bt_gap_read_remote_name(bda.as_ptr() as *mut u8);
        }
    } else if event == sys::esp_bt_gap_cb_event_t_ESP_BT_GAP_READ_REMOTE_NAME_EVT {
        let r = &(*param).read_rmt_name;
        if r.stat == sys::esp_bt_status_t_ESP_BT_STATUS_SUCCESS {
            let cstr = CStr::from_ptr(r.rmt_name.as_ptr() as *const c_char);
            if let Ok(s) = cstr.to_str() {
                if !s.is_empty() {
                    upsert_device(r.bda, Some(s));
                }
            }
        }
    } else if event == sys::esp_bt_gap_cb_event_t_ESP_BT_GAP_RMT_SRVCS_EVT {
        let r = &(*param).rmt_srvcs;
        info!(
            "SDP services for [{}]: stat={}, count={}",
            fmt_bda(&r.bda),
            r.stat,
            r.num_uuids
        );
        if r.stat == sys::esp_bt_status_t_ESP_BT_STATUS_SUCCESS
            && !r.uuid_list.is_null()
            && r.num_uuids > 0
        {
            let list = core::slice::from_raw_parts(r.uuid_list, r.num_uuids as usize);
            for (i, u) in list.iter().enumerate() {
                let ulen = u.len;
                if ulen == 2 {
                    let id = u.uuid.uuid16;
                    info!("  [{}] 0x{:04X} - {}", i, id, uuid16_name(id));
                } else if ulen == 4 {
                    let id32 = u.uuid.uuid32;
                    info!("  [{}] 0x{:08X} (UUID32)", i, id32);
                } else {
                    info!("  [{}] (UUID128, len={})", i, ulen);
                }
            }
        }
    } else if event == sys::esp_bt_gap_cb_event_t_ESP_BT_GAP_DISC_STATE_CHANGED_EVT {
        let st = (*param).disc_st_chg.state;
        info!("GAP DISC state={st}");
        if st == sys::esp_bt_gap_discovery_state_t_ESP_BT_GAP_DISCOVERY_STARTED {
            info!("Radio inquiry STARTED (12.8s window)...");
        } else if st == sys::esp_bt_gap_discovery_state_t_ESP_BT_GAP_DISCOVERY_STOPPED {
            let count = DISCOVERED.lock().map(|l| l.len()).unwrap_or(0);
            info!("Scan finished ({count} device(s) found). Type 'connect <index>' or 'scan'.");
            if AUTO_SCAN_ON_STOP.load(Ordering::SeqCst)
                && !CONNECTING.load(Ordering::SeqCst)
                && !A2DP_CONNECTED.load(Ordering::SeqCst)
            {
                let _ = sys::esp_bt_gap_start_discovery(
                    sys::esp_bt_inq_mode_t_ESP_BT_INQ_MODE_GENERAL_INQUIRY,
                    10,
                    0,
                );
            }
        }
    }
}

/// A2DP Source callback: remembers connected peer in NVS and starts test tone.
unsafe extern "C" fn bt_a2d_cb(
    event: sys::esp_a2d_cb_event_t,
    param: *mut sys::esp_a2d_cb_param_t,
) {
    if param.is_null() {
        return;
    }
    match event {
        sys::esp_a2d_cb_event_t_ESP_A2D_CONNECTION_STATE_EVT => {
            let state = (*param).conn_stat.state;
            if state == sys::esp_a2d_connection_state_t_ESP_A2D_CONNECTION_STATE_CONNECTED {
                A2DP_CONNECTED.store(true, Ordering::SeqCst);
                CONNECTING.store(false, Ordering::SeqCst);
                if let Ok(cur) = CURRENT_PEER.lock() {
                    if let Some(dev) = cur.as_ref() {
                        nvs_save_peer(dev);
                    }
                }
                info!("A2DP CONNECTED! Ready for wired UART ADPCM audio @ {AUDIO_UART_BAUD} baud (or 'tone on').");
                let _ = sys::esp_a2d_media_ctrl(sys::esp_a2d_media_ctrl_t_ESP_A2D_MEDIA_CTRL_START);
            } else if state == sys::esp_a2d_connection_state_t_ESP_A2D_CONNECTION_STATE_DISCONNECTED
            {
                warn!("A2DP DISCONNECTED.");
                A2DP_CONNECTED.store(false, Ordering::SeqCst);
                CONNECTING.store(false, Ordering::SeqCst);
            }
        }
        sys::esp_a2d_cb_event_t_ESP_A2D_AUDIO_STATE_EVT => {
            info!("A2DP audio state: {:?}", (*param).audio_stat.state);
        }
        _ => {}
    }
}

fn start_scan() {
    if let Ok(mut list) = DISCOVERED.lock() {
        list.clear();
    }
    info!("Scanning Classic Bluetooth devices (12.8s)...");
    unsafe {
        let err = sys::esp_bt_gap_start_discovery(
            sys::esp_bt_inq_mode_t_ESP_BT_INQ_MODE_GENERAL_INQUIRY,
            10,
            0,
        );
        info!("esp_bt_gap_start_discovery returned: {err}");
    }
}

fn connect_device(dev: DiscoveredDevice) {
    info!("Connecting to '{}' [{}]...", dev.name, fmt_bda(&dev.bda));
    CONNECTING.store(true, Ordering::SeqCst);
    if let Ok(mut cur) = CURRENT_PEER.lock() {
        *cur = Some(dev.clone());
    }
    unsafe {
        let _ = sys::esp_bt_gap_cancel_discovery();
        let err = sys::esp_a2d_source_connect(dev.bda.as_ptr() as *mut u8);
        if err != sys::ESP_OK {
            warn!("esp_a2d_source_connect failed: {err}");
            CONNECTING.store(false, Ordering::SeqCst);
        }
    }
}

fn print_help() {
    println!("Commands:");
    println!("  scan                  - Scan for nearby Classic BT headsets");
    println!("  list                  - Show discovered devices with index");
    println!("  connect <index>       - Connect & remember device in NVS");
    println!("  disconnect            - Disconnect (keeps device remembered)");
    println!("  unpair                - Disconnect, forget NVS & remove bond");
    println!("  tone on|off           - Toggle 441 Hz test tone when idle");
    println!("  services              - Discover SDP profiles/UUIDs on connected headset");
    println!("  vol <0-100>           - Set headset absolute volume via AVRCP");
    println!("  mic on|off|status     - Open/close HFP mono mic link (pauses stereo A2DP)");
    println!("  hfp connect           - Connect HFP SLC (for mic & battery AT commands)");
    println!("  ota <bytes>           - Update firmware over this serial link (use `scripts/dev.sh ota`)");
    println!("  buf                   - Show ADPCM packet ring buffer stats");
    println!("  status                - Show connection & remembered device");
    println!("  help                  - Show this help");
}

/// Serial OTA: `ota <size>`, then `<size>` raw app-image bytes in 4096-byte blocks. Each block is
/// acknowledged with `OTA ACK <total>` before the host sends the next one (the UART ring is only
/// 8 KiB and flash writes are slower than 921 600 baud). Needs the two-slot table in partitions.csv.
fn serial_ota(size: usize) {
    STREAMING_ACTIVE.store(false, Ordering::SeqCst);
    pkt_ring_clear();
    unsafe {
        let part = sys::esp_ota_get_next_update_partition(core::ptr::null());
        if part.is_null() {
            warn!("OTA: no update partition (flash with partitions.csv)");
            return;
        }
        let capacity = (*part).size as usize;
        if size == 0 || size > capacity {
            warn!("OTA: image of {size} bytes does not fit the {capacity} byte slot");
            return;
        }
        let mut handle: sys::esp_ota_handle_t = 0;
        if sys::esp_ota_begin(part, size, &mut handle) != sys::ESP_OK as sys::esp_err_t {
            warn!("OTA: esp_ota_begin failed");
            return;
        }
        info!("OTA READY");
        let mut buf = [0u8; 4096];
        let mut done = 0usize;
        let mut naks = 0u32;
        while done < size {
            let want = (size - done).min(buf.len());
            let mut got = 0usize;
            let mut idle_ms = 0u32;
            while got < want {
                let n = uart0_audio_read(buf.as_mut_ptr().add(got), want - got, 100);
                if n > 0 {
                    got += n as usize;
                    idle_ms = 0;
                } else {
                    idle_ms += 100;
                    // The line went quiet in the middle of a block: bytes were lost. Drop the
                    // partial block and ask the host to send it again.
                    if got > 0 && idle_ms >= 1_000 {
                        naks += 1;
                        if naks > 50 {
                            warn!("OTA: too many lost blocks, giving up at {done} bytes");
                            let _ = sys::esp_ota_abort(handle);
                            return;
                        }
                        info!("OTA NAK {done} (got {got} of {want})");
                        got = 0;
                        idle_ms = 0;
                    } else if idle_ms >= 10_000 {
                        warn!("OTA: timed out after {done} bytes");
                        let _ = sys::esp_ota_abort(handle);
                        return;
                    }
                }
            }
            if sys::esp_ota_write(handle, buf.as_ptr() as *const c_void, got)
                != sys::ESP_OK as sys::esp_err_t
            {
                warn!("OTA: flash write failed at {done} bytes");
                let _ = sys::esp_ota_abort(handle);
                return;
            }
            done += got;
            info!("OTA ACK {done}");
        }
        if sys::esp_ota_end(handle) != sys::ESP_OK as sys::esp_err_t {
            warn!("OTA: image validation failed");
            return;
        }
        if sys::esp_ota_set_boot_partition(part) != sys::ESP_OK as sys::esp_err_t {
            warn!("OTA: could not switch the boot partition");
            return;
        }
        info!("OTA OK, rebooting");
        std::thread::sleep(std::time::Duration::from_millis(500));
        sys::esp_restart();
    }
}

fn split_args(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in line.trim().chars() {
        match quote {
            Some(q) if c == q => {
                quote = None;
            }
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
            }
            None if c.is_whitespace() => {
                if !cur.is_empty() {
                    args.push(core::mem::take(&mut cur));
                }
            }
            None => cur.push(c),
        }
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    args
}

fn handle_command(line: &str) {
    let parts = split_args(line);
    if parts.is_empty() {
        return;
    }
    match parts[0].as_str() {
        "scan" => start_scan(),
        "ota" => match parts.get(1).and_then(|v| v.parse::<usize>().ok()) {
            Some(size) => serial_ota(size),
            None => warn!("Usage: ota <image size in bytes>"),
        },
        "list" => {
            if let Ok(list) = DISCOVERED.lock() {
                if list.is_empty() {
                    info!("No devices discovered yet. Type 'scan'.");
                } else {
                    for (i, d) in list.iter().enumerate() {
                        println!("  [{}] '{}' [{}]", i, d.name, fmt_bda(&d.bda));
                    }
                }
            }
        }
        "connect" => {
            if parts.len() < 2 {
                warn!("Usage: connect <index>");
                return;
            }
            match parts[1].parse::<usize>() {
                Ok(idx) => {
                    let chosen = DISCOVERED.lock().ok().and_then(|l| l.get(idx).cloned());
                    if let Some(dev) = chosen {
                        connect_device(dev);
                    } else {
                        warn!("Invalid index {idx}. Run 'list' to see discovered devices.");
                    }
                }
                Err(_) => warn!("Index must be a number (e.g., 'connect 0')."),
            }
        }
        "disconnect" => {
            let bda = CURRENT_PEER
                .lock()
                .ok()
                .and_then(|c| c.as_ref().map(|d| d.bda));
            if let Some(b) = bda {
                info!("Disconnecting [{}]...", fmt_bda(&b));
                unsafe {
                    let _ = sys::esp_a2d_source_disconnect(b.as_ptr() as *mut u8);
                }
            } else {
                info!("No active peer.");
            }
        }
        "unpair" => {
            let bda = SAVED_PEER
                .lock()
                .ok()
                .and_then(|s| s.as_ref().map(|d| d.bda))
                .or_else(|| {
                    CURRENT_PEER
                        .lock()
                        .ok()
                        .and_then(|c| c.as_ref().map(|d| d.bda))
                });
            if let Some(b) = bda {
                if A2DP_CONNECTED.load(Ordering::SeqCst) {
                    unsafe {
                        let _ = sys::esp_a2d_source_disconnect(b.as_ptr() as *mut u8);
                    }
                }
            }
            nvs_clear_peer(bda);
            if let Ok(mut cur) = CURRENT_PEER.lock() {
                *cur = None;
            }
            A2DP_CONNECTED.store(false, Ordering::SeqCst);
            CONNECTING.store(false, Ordering::SeqCst);
            start_scan();
        }
        "tone" => {
            if parts.len() >= 2 && parts[1] == "on" {
                TONE_ENABLED.store(true, Ordering::SeqCst);
                info!("441 Hz test tone ON (when no PC stream is active).");
            } else if parts.len() >= 2 && parts[1] == "off" {
                TONE_ENABLED.store(false, Ordering::SeqCst);
                info!("441 Hz test tone OFF.");
            } else {
                warn!("Usage: tone on|off");
            }
        }
        "services" => {
            let bda = CURRENT_PEER
                .lock()
                .ok()
                .and_then(|c| c.as_ref().map(|d| d.bda))
                .or_else(|| {
                    SAVED_PEER
                        .lock()
                        .ok()
                        .and_then(|s| s.as_ref().map(|d| d.bda))
                });
            if let Some(mut b) = bda {
                info!("Querying SDP services for [{}]...", fmt_bda(&b));
                let err = unsafe { sys::esp_bt_gap_get_remote_services(b.as_mut_ptr()) };
                if err != sys::ESP_OK {
                    warn!("esp_bt_gap_get_remote_services failed: {err}");
                }
            } else {
                warn!("No connected or remembered device. Connect first.");
            }
        }
        "vol" => {
            if parts.len() < 2 {
                info!(
                    "Current volume: ~{}% (usage: vol <0-100>)",
                    LAST_VOL_PCT.load(Ordering::Relaxed)
                );
                return;
            }
            match parts[1].parse::<u32>() {
                Ok(pct) if pct <= 100 => {
                    let v127 = ((pct * 127 + 50) / 100).min(127) as u8;
                    let tl = (AVRC_TL.fetch_add(1, Ordering::Relaxed) & 0x0F) as u8;
                    let err = unsafe { sys::esp_avrc_ct_send_set_absolute_volume_cmd(tl, v127) };
                    if err == sys::ESP_OK {
                        LAST_VOL_PCT.store(pct as usize, Ordering::Relaxed);
                        info!("Sent AVRCP volume {pct}% ({v127}/127)");
                    } else {
                        warn!("esp_avrc_ct_send_set_absolute_volume_cmd failed: {err}");
                    }
                }
                _ => warn!("Usage: vol <0-100>"),
            }
        }
        "hfp" => {
            let bda = CURRENT_PEER
                .lock()
                .ok()
                .and_then(|c| c.as_ref().map(|d| d.bda))
                .or_else(|| {
                    SAVED_PEER
                        .lock()
                        .ok()
                        .and_then(|s| s.as_ref().map(|d| d.bda))
                });
            if let Some(mut b) = bda {
                info!("Connecting HFP AG SLC to [{}]...", fmt_bda(&b));
                let err = unsafe { sys::esp_hf_ag_slc_connect(b.as_mut_ptr()) };
                if err != sys::ESP_OK {
                    warn!("esp_hf_ag_slc_connect failed: {err}");
                }
            } else {
                warn!("No connected or remembered device.");
            }
        }
        "mic" => {
            let sub = parts.get(1).map(|s| s.as_str()).unwrap_or("status");
            if sub == "status" {
                let batt = BATTERY_PCT.load(Ordering::Relaxed);
                println!(
                    "  HFP: {}",
                    if HFP_CONNECTED.load(Ordering::Relaxed) {
                        "CONNECTED"
                    } else {
                        "DISCONNECTED"
                    }
                );
                println!(
                    "  Mic: {}",
                    if MIC_ACTIVE.load(Ordering::Relaxed) {
                        "ON"
                    } else {
                        "OFF"
                    }
                );
                println!("  Mic RX bytes: {}", MIC_RX_BYTES.load(Ordering::Relaxed));
                if batt >= 0 {
                    println!("  Battery: {batt}%");
                } else {
                    println!("  Battery: (not reported yet)");
                }
            } else {
                let bda = CURRENT_PEER
                    .lock()
                    .ok()
                    .and_then(|c| c.as_ref().map(|d| d.bda))
                    .or_else(|| {
                        SAVED_PEER
                            .lock()
                            .ok()
                            .and_then(|s| s.as_ref().map(|d| d.bda))
                    });
                if let Some(mut b) = bda {
                    if sub == "on" {
                        info!("Opening HFP mono mic link [{}]...", fmt_bda(&b));
                        let err = unsafe { sys::esp_hf_ag_audio_connect(b.as_mut_ptr()) };
                        if err != sys::ESP_OK {
                            warn!("esp_hf_ag_audio_connect failed: {err}");
                        }
                    } else if sub == "off" {
                        info!("Closing HFP mono mic link [{}]...", fmt_bda(&b));
                        let err = unsafe { sys::esp_hf_ag_audio_disconnect(b.as_mut_ptr()) };
                        if err != sys::ESP_OK {
                            warn!("esp_hf_ag_audio_disconnect failed: {err}");
                        }
                    } else {
                        warn!("Usage: mic on|off|status");
                    }
                } else {
                    warn!("No connected or remembered device.");
                }
            }
        }
        "buf" => {
            let fill = pkt_ring_len();
            let ms = (fill * 512 * 1000) / 44_100;
            println!(
                "  Streaming: {}",
                if STREAMING_ACTIVE.load(Ordering::Relaxed) {
                    "YES"
                } else {
                    "NO"
                }
            );
            println!(
                "  Prebuffer: {}",
                if PREBUFFER_READY.load(Ordering::Relaxed) {
                    "READY"
                } else {
                    "FILLING"
                }
            );
            println!(
                "  Ring fill: {fill} / {} pkts (~{ms} ms, {} free)",
                PKT_RING_CAP - 1,
                pkt_ring_free()
            );
            println!(
                "  RX pkts:   {} ({} bytes ADPCM)",
                TOTAL_RX_PKTS.load(Ordering::Relaxed),
                TOTAL_RX_BYTES.load(Ordering::Relaxed)
            );
            println!("  Dropped:   {}", DROPPED_PKTS.load(Ordering::Relaxed));
            println!("  Underruns: {}", UNDERRUNS.load(Ordering::Relaxed));
            println!(
                "  Stray:     {} bytes outside packets",
                STRAY_BYTES.load(Ordering::Relaxed)
            );
            println!(
                "  Max gap:   {} ms between packets",
                MAX_GAP_MS.load(Ordering::Relaxed)
            );
        }
        "status" => {
            let conn = A2DP_CONNECTED.load(Ordering::SeqCst);
            let saved = SAVED_PEER.lock().ok().and_then(|s| s.clone());
            println!("  BT Connected: {}", if conn { "YES" } else { "NO" });
            match saved {
                Some(d) => println!("  Remembered: '{}' [{}]", d.name, fmt_bda(&d.bda)),
                None => println!("  Remembered: (none)"),
            }
            println!(
                "  Transport: WIRED UART0 @ {AUDIO_UART_BAUD} baud (IMA-ADPCM 4:1, Wi-Fi OFF)"
            );
            let batt = BATTERY_PCT.load(Ordering::Relaxed);
            println!(
                "  AVRCP: {} (vol ~{}%)",
                if AVRC_CONNECTED.load(Ordering::Relaxed) {
                    "CONNECTED"
                } else {
                    "DISCONNECTED"
                },
                LAST_VOL_PCT.load(Ordering::Relaxed)
            );
            println!(
                "  HFP: {} (mic: {}, battery: {})",
                if HFP_CONNECTED.load(Ordering::Relaxed) {
                    "CONNECTED"
                } else {
                    "DISCONNECTED"
                },
                if MIC_ACTIVE.load(Ordering::Relaxed) {
                    "ON"
                } else {
                    "OFF"
                },
                if batt >= 0 {
                    format!("{batt}%")
                } else {
                    "unknown".to_string()
                }
            );
            println!(
                "  Streaming: {}",
                if STREAMING_ACTIVE.load(Ordering::Relaxed) {
                    "YES"
                } else {
                    "NO"
                }
            );
        }
        "help" => print_help(),
        other => warn!("Unknown command '{other}'. Type 'help'."),
    }
}

fn main() {
    sys::link_patches();
    println!();
    info!("=== ESP32 Rust Classic BT A2DP Source (Dynamic Pairing) ===");
    info!("Testing FreeRTOS sleep...");
    std::thread::sleep(std::time::Duration::from_millis(500));
    info!("Sleep 500ms OK!");
    print_help();

    unsafe {
        let mut ret = sys::nvs_flash_init();
        if ret == sys::ESP_ERR_NVS_NO_FREE_PAGES || ret == sys::ESP_ERR_NVS_NEW_VERSION_FOUND {
            let _ = sys::nvs_flash_erase();
            ret = sys::nvs_flash_init();
        }
        check(ret, "nvs_flash_init");
        // Confirm this image after an OTA update so the bootloader keeps it.
        let _ = sys::esp_ota_mark_app_valid_cancel_rollback();

        extern "C" {
            fn bt_stack_init_classic_default() -> sys::esp_err_t;
        }
        info!("S1: bt_stack_init_classic_default (official C macro)");
        check(
            bt_stack_init_classic_default(),
            "bt_stack_init_classic_default",
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
        info!("S5: a2d_source_init");

        let dev_name = b"ESP32-BT-TX\0";
        let _ = sys::esp_bt_gap_set_device_name(dev_name.as_ptr() as *const c_char);
        check(
            sys::esp_bt_gap_register_callback(Some(bt_gap_cb)),
            "esp_bt_gap_register_callback",
        );

        check(
            sys::esp_avrc_ct_register_callback(Some(bt_avrc_ct_cb)),
            "esp_avrc_ct_register_callback",
        );
        check(sys::esp_avrc_ct_init(), "esp_avrc_ct_init");
        check(
            sys::esp_avrc_tg_register_callback(Some(bt_avrc_tg_cb)),
            "esp_avrc_tg_register_callback",
        );
        check(sys::esp_avrc_tg_init(), "esp_avrc_tg_init");

        check(
            sys::esp_hf_ag_register_callback(Some(bt_hf_ag_cb)),
            "esp_hf_ag_register_callback",
        );
        check(sys::esp_hf_ag_init(), "esp_hf_ag_init");
        check(
            sys::esp_hf_ag_register_data_callback(
                Some(hf_ag_incoming_data_cb),
                Some(hf_ag_outgoing_data_cb),
            ),
            "esp_hf_ag_register_data_callback",
        );

        check(
            sys::esp_a2d_register_callback(Some(bt_a2d_cb)),
            "esp_a2d_register_callback",
        );
        check(
            sys::esp_a2d_source_register_data_callback(Some(bt_a2d_data_cb)),
            "esp_a2d_source_register_data_callback",
        );
        check(sys::esp_a2d_source_init(), "esp_a2d_source_init");

        let _ = sys::esp_bt_gap_set_scan_mode(
            sys::esp_bt_connection_mode_t_ESP_BT_CONNECTABLE,
            sys::esp_bt_discovery_mode_t_ESP_BT_GENERAL_DISCOVERABLE,
        );
    }

    if let Some(saved) = nvs_load_peer() {
        info!(
            "Remembered device found: '{}' [{}]. Auto-connecting... (type 'unpair' to forget)",
            saved.name,
            fmt_bda(&saved.bda)
        );
        if let Ok(mut s) = SAVED_PEER.lock() {
            *s = Some(saved.clone());
        }
        connect_device(saved);
    } else {
        info!("No remembered device in NVS. Type 'scan' to search.");
        // Skip auto-scan at boot to verify UART CLI + heartbeat stability
    }

    unsafe {
        check(uart0_audio_init(AUDIO_UART_BAUD), "uart0_audio_init");
    }

    info!("Ready! UART0 @ {AUDIO_UART_BAUD} baud (Wi-Fi OFF, 100% radio for BT A2DP).");
    info!("Commands: scan / list / connect <n> / unpair / tone on|off / buf / status / help");

    enum RxState {
        Text,
        GotMagicAA,
        Header(usize),
        Payload {
            frames: usize,
            pred_l: i16,
            idx_l: u8,
            pred_r: i16,
            idx_r: u8,
            pos: usize,
        },
    }

    let mut state = RxState::Text;
    let mut hdr = [0u8; 12];
    let mut payload = [0u8; MAX_PKT_FRAMES];
    let mut line_buf: Vec<u8> = Vec::with_capacity(128);
    let mut chunk = [0u8; 1024];
    let mut idle_ms: u32 = 0;
    let mut hb_ms: u32 = 0;

    loop {
        let n = unsafe { uart0_audio_read(chunk.as_mut_ptr(), chunk.len(), 20) };
        if n > 0 {
            for &b in &chunk[..n as usize] {
                match state {
                    RxState::Text => {
                        if STREAMING_ACTIVE.load(Ordering::Relaxed) && b != b'\r' && b != b'\n' {
                            STRAY_BYTES.fetch_add(1, Ordering::Relaxed);
                        }
                        if b == 0xAA {
                            state = RxState::GotMagicAA;
                        } else if b == b'\r' || b == b'\n' {
                            if !line_buf.is_empty() {
                                if let Ok(cmd) = core::str::from_utf8(&line_buf) {
                                    info!("> {cmd}");
                                    handle_command(cmd);
                                }
                                line_buf.clear();
                            }
                        } else if b == 0x08 || b == 0x7F {
                            line_buf.pop();
                        } else if line_buf.len() < 120 {
                            line_buf.push(b);
                        }
                    }
                    RxState::GotMagicAA => {
                        if b == 0x55 {
                            state = RxState::Header(0);
                        } else if b != 0xAA {
                            // (a second 0xAA may itself be the start of the real header)
                            state = RxState::Text;
                        }
                    }
                    RxState::Header(pos) => {
                        hdr[pos] = b;
                        if pos + 1 == 12 {
                            let frames = u16::from_le_bytes([hdr[2], hdr[3]]) as usize;
                            if hdr[0] == b'A'
                                && hdr[1] == b'D'
                                && frames > 0
                                && frames <= MAX_PKT_FRAMES
                            {
                                state = RxState::Payload {
                                    frames,
                                    pred_l: i16::from_le_bytes([hdr[4], hdr[5]]),
                                    idx_l: hdr[6].min(88),
                                    pred_r: i16::from_le_bytes([hdr[8], hdr[9]]),
                                    idx_r: hdr[10].min(88),
                                    pos: 0,
                                };
                            } else {
                                state = RxState::Text;
                            }
                        } else {
                            state = RxState::Header(pos + 1);
                        }
                    }
                    RxState::Payload {
                        frames,
                        pred_l,
                        idx_l,
                        pred_r,
                        idx_r,
                        pos,
                    } => {
                        payload[pos] = b;
                        if pos + 1 == frames {
                            MAX_GAP_MS.fetch_max(idle_ms as usize, Ordering::Relaxed);
                            idle_ms = 0;
                            if !STREAMING_ACTIVE.swap(true, Ordering::SeqCst) {
                                pkt_ring_clear();
                                PREBUFFER_READY.store(false, Ordering::SeqCst);
                                TOTAL_RX_BYTES.store(0, Ordering::Relaxed);
                                TOTAL_RX_PKTS.store(0, Ordering::Relaxed);
                                DROPPED_PKTS.store(0, Ordering::Relaxed);
                                UNDERRUNS.store(0, Ordering::Relaxed);
                                STRAY_BYTES.store(0, Ordering::Relaxed);
                                MAX_GAP_MS.store(0, Ordering::Relaxed);
                            }
                            TOTAL_RX_BYTES.fetch_add(14 + frames, Ordering::Relaxed);
                            TOTAL_RX_PKTS.fetch_add(1, Ordering::Relaxed);
                            if !pkt_ring_push(
                                frames,
                                pred_l,
                                idx_l,
                                pred_r,
                                idx_r,
                                &payload[..frames],
                            ) {
                                DROPPED_PKTS.fetch_add(1, Ordering::Relaxed);
                            }
                            state = RxState::Text;
                        } else {
                            state = RxState::Payload {
                                frames,
                                pred_l,
                                idx_l,
                                pred_r,
                                idx_r,
                                pos: pos + 1,
                            };
                        }
                    }
                }
            }
        } else {
            idle_ms += 20;
            hb_ms += 20;
            if idle_ms >= 1500 && STREAMING_ACTIVE.swap(false, Ordering::SeqCst) {
                PREBUFFER_READY.store(false, Ordering::SeqCst);
                pkt_ring_clear();
                info!("UART ADPCM stream idle (stopped).");
            }
            if !STREAMING_ACTIVE.load(Ordering::Relaxed) && hb_ms >= 3000 {
                hb_ms = 0;
                info!("HB");
            }
        }
    }
}
