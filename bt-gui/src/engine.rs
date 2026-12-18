//! Audio engine: one capture source fanned out to any number of ESP32 bridges.
//!
//! ```text
//!  WASAPI loopback ─┐                  ┌─▶ Sink A (COM5) ─▶ delay ─▶ ADPCM ─▶ UART ─▶ ESP32 ─▶ headset A
//!  or test tone    ─┴─▶ 44.1k stereo ─┼─▶ Sink B (COM7) ─▶ delay ─▶ ADPCM ─▶ UART ─▶ ESP32 ─▶ headset B
//!                                      └─▶ Sink C (COM9) ...
//! ```
//!
//! One ESP32 A2DP source can only serve a single headset, so "several listeners" means
//! several boards. Each board gets the same PCM plus its own delay line so differing
//! Bluetooth latencies can be aligned by ear.

use crate::codec::{PacketEncoder, Resampler, PKT_FRAMES, TARGET_RATE};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_BAUD: u32 = 921_600;
const LOG_LINES: usize = 60;

type Chunk = Arc<Vec<(i16, i16)>>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    Loopback,
    TestTone,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::Loopback => "System audio",
            Source::TestTone => "Test tone",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Found {
    pub index: usize,
    pub name: String,
    pub bda: String,
}

/// Everything the UI shows for one board; updated by that board's reader thread.
#[derive(Default)]
pub struct SinkState {
    pub connected_to: Option<String>,
    pub scanning: bool,
    pub found: Vec<Found>,
    pub log: VecDeque<String>,
    pub error: Option<String>,
    pending_name: Option<String>,
    pub ota: OtaState,
}

/// Progress of a serial firmware update (`ota <size>` on the board, see firmware `serial_ota`).
#[derive(Default, Clone)]
pub struct OtaState {
    pub active: bool,
    pub total: usize,
    pub acked: usize,
    /// Number of `OTA NAK` lines seen (the board lost part of a block and wants it again).
    pub naks: usize,
    pub ready: bool,
    pub done: bool,
    pub failed: Option<String>,
}

pub struct Sink {
    pub port_name: String,
    pub state: Arc<Mutex<SinkState>>,
    pub delay_ms: Arc<AtomicU32>,
    pub packets: Arc<AtomicU64>,
    writer: Arc<Mutex<Box<dyn serialport::SerialPort>>>,
    alive: Arc<AtomicBool>,
    /// While true the audio worker drops audio so it cannot corrupt the firmware upload.
    ota_busy: Arc<AtomicBool>,
    /// Added by auto-detect (and removed again when the board is unplugged).
    pub auto: bool,
}

/// Everything a firmware upload needs, cloneable so it can run on its own thread.
#[derive(Clone)]
pub struct OtaCtx {
    writer: Arc<Mutex<Box<dyn serialport::SerialPort>>>,
    state: Arc<Mutex<SinkState>>,
    busy: Arc<AtomicBool>,
}

impl OtaCtx {
    /// Blocking. Sends `ota <size>`, then 4096-byte blocks, waiting for the board's ACK after each.
    pub fn flash(self, image: &[u8]) -> Result<(), String> {
        let fail = |state: &Arc<Mutex<SinkState>>, busy: &Arc<AtomicBool>, msg: String| {
            if let Ok(mut s) = state.lock() {
                s.ota.active = false;
                s.ota.failed = Some(msg.clone());
            }
            busy.store(false, Ordering::SeqCst);
            Err(msg)
        };
        self.busy.store(true, Ordering::SeqCst);
        if let Ok(mut s) = self.state.lock() {
            s.ota = OtaState {
                active: true,
                total: image.len(),
                ..Default::default()
            };
        }
        thread::sleep(Duration::from_millis(300)); // let queued audio packets drain
        if let Ok(mut w) = self.writer.lock() {
            if let Err(e) = writeln!(w, "ota {}", image.len()).and_then(|_| w.flush()) {
                return fail(&self.state, &self.busy, format!("write failed: {e}"));
            }
        }
        let wait = |cond: &dyn Fn(&OtaState) -> bool, secs: u64| -> Result<(), String> {
            let until = Instant::now() + Duration::from_secs(secs);
            while Instant::now() < until {
                if let Ok(s) = self.state.lock() {
                    if let Some(f) = &s.ota.failed {
                        return Err(f.clone());
                    }
                    if let Some(e) = &s.error {
                        return Err(e.clone());
                    }
                    if cond(&s.ota) {
                        return Ok(());
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err("timed out waiting for the board".into())
        };
        if let Err(e) = wait(&|o| o.ready, 10) {
            return fail(&self.state, &self.busy, e);
        }
        let mut sent = 0usize;
        for block in image.chunks(4096) {
            sent += block.len();
            // A block is resent when the board reports that part of it got lost on the wire.
            let mut attempts = 0;
            loop {
                let naks_before = self.state.lock().map(|s| s.ota.naks).unwrap_or(0);
                if let Ok(mut w) = self.writer.lock() {
                    if let Err(e) = w.write_all(block).and_then(|_| w.flush()) {
                        return fail(&self.state, &self.busy, format!("write failed: {e}"));
                    }
                }
                if let Err(e) = wait(&|o| o.acked >= sent || o.naks > naks_before, 15) {
                    return fail(&self.state, &self.busy, e);
                }
                let acked = self
                    .state
                    .lock()
                    .map(|s| s.ota.acked >= sent)
                    .unwrap_or(false);
                if acked {
                    break;
                }
                attempts += 1;
                if attempts > 20 {
                    return fail(&self.state, &self.busy, "too many resent blocks".into());
                }
            }
        }
        if let Err(e) = wait(&|o| o.done, 15) {
            return fail(&self.state, &self.busy, e);
        }
        if let Ok(mut s) = self.state.lock() {
            s.ota.active = false;
        }
        self.busy.store(false, Ordering::SeqCst);
        Ok(())
    }
}

impl Sink {
    pub fn ota_ctx(&self) -> OtaCtx {
        OtaCtx {
            writer: Arc::clone(&self.writer),
            state: Arc::clone(&self.state),
            busy: Arc::clone(&self.ota_busy),
        }
    }

    pub fn send_command(&self, cmd: &str) {
        if let Ok(mut w) = self.writer.lock() {
            if let Err(e) = writeln!(w, "{cmd}").and_then(|_| w.flush()) {
                if let Ok(mut s) = self.state.lock() {
                    s.error = Some(format!("write failed: {e}"));
                }
            }
        }
    }

    pub fn scan(&self) {
        if let Ok(mut s) = self.state.lock() {
            s.scanning = true;
            s.found.clear();
        }
        self.send_command("scan");
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
    }
}

/// USB-UART bridges found on ESP32 dev boards: CP210x, CH340 / CH9102, FTDI, PL2303, native Espressif USB.
fn is_esp_bridge(vid: u16, pid: u16) -> bool {
    vid == 0x303A
        || matches!(
            (vid, pid),
            (0x10C4, 0xEA60)
                | (0x1A86, 0x7523)
                | (0x1A86, 0x55D4)
                | (0x1A86, 0x55D3)
                | (0x0403, 0x6001)
                | (0x0403, 0x6010)
                | (0x0403, 0x6014)
                | (0x067B, 0x2303)
        )
}

/// Serial ports that look like ESP32 boards (no hard-coded COM numbers).
pub fn detect_esp_ports() -> Vec<String> {
    let mut ports: Vec<String> = serialport::available_ports()
        .map(|list| {
            list.into_iter()
                .filter(|p| matches!(&p.port_type, serialport::SerialPortType::UsbPort(u) if is_esp_bridge(u.vid, u.pid)))
                .map(|p| p.port_name)
                .collect()
        })
        .unwrap_or_default();
    ports.sort();
    ports
}

pub struct Engine {
    pub auto: bool,
    failed: HashMap<String, Instant>,
    pub sinks: Vec<Sink>,
    bus: Arc<Mutex<Vec<SyncSender<Chunk>>>>,
    stop: Option<Arc<AtomicBool>>,
    pub source: Option<Source>,
}

impl Engine {
    pub fn new() -> Self {
        Self {
            auto: true,
            failed: HashMap::new(),
            sinks: Vec::new(),
            bus: Arc::new(Mutex::new(Vec::new())),
            stop: None,
            source: None,
        }
    }

    pub fn available_ports() -> Vec<String> {
        serialport::available_ports()
            .map(|p| p.into_iter().map(|i| i.port_name).collect())
            .unwrap_or_default()
    }

    pub fn has_port(&self, name: &str) -> bool {
        self.sinks.iter().any(|s| s.port_name == name)
    }

    /// Hot-plug handling: open every newly detected ESP32 port, drop auto-added boards that were
    /// unplugged. A port that fails to open (e.g. espflash holds it) is retried after 5 s.
    pub fn auto_sync(&mut self) {
        if !self.auto {
            return;
        }
        let present: Vec<String> = serialport::available_ports()
            .map(|p| p.into_iter().map(|i| i.port_name).collect())
            .unwrap_or_default();
        let mut i = 0;
        while i < self.sinks.len() {
            if self.sinks[i].auto && !present.contains(&self.sinks[i].port_name) {
                self.sinks.remove(i);
            } else {
                i += 1;
            }
        }
        for port in detect_esp_ports() {
            if self.has_port(&port)
                || self
                    .failed
                    .get(&port)
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
            {
                continue;
            }
            match self.add_sink(&port) {
                Ok(()) => {
                    if let Some(s) = self.sinks.last_mut() {
                        s.auto = true;
                    }
                }
                Err(_) => {
                    self.failed.insert(port, Instant::now());
                }
            }
        }
    }

    pub fn add_sink(&mut self, port_name: &str) -> Result<(), String> {
        if self.has_port(port_name) {
            return Ok(());
        }
        let mut port = serialport::new(port_name, DEFAULT_BAUD)
            .timeout(Duration::from_millis(100))
            .open()
            .map_err(|e| format!("{port_name}: {e}"))?;
        // Keep CH9102 / CP2102 bridges from resetting the ESP32 on open.
        let _ = port.write_data_terminal_ready(false);
        let _ = port.write_request_to_send(false);
        let reader = port.try_clone().map_err(|e| e.to_string())?;

        let state = Arc::new(Mutex::new(SinkState::default()));
        let writer = Arc::new(Mutex::new(port));
        let alive = Arc::new(AtomicBool::new(true));
        let delay_ms = Arc::new(AtomicU32::new(0));
        let packets = Arc::new(AtomicU64::new(0));
        let ota_busy = Arc::new(AtomicBool::new(false));

        spawn_reader(reader, Arc::clone(&state), Arc::clone(&alive));

        let (tx, rx) = mpsc::sync_channel::<Chunk>(64);
        self.bus.lock().unwrap().push(tx);
        spawn_audio_worker(
            rx,
            Arc::clone(&writer),
            Arc::clone(&delay_ms),
            Arc::clone(&packets),
            Arc::clone(&state),
            Arc::clone(&alive),
            Arc::clone(&ota_busy),
        );

        self.sinks.push(Sink {
            port_name: port_name.to_string(),
            state,
            delay_ms,
            packets,
            writer,
            alive,
            ota_busy,
            auto: false,
        });
        Ok(())
    }

    pub fn remove_sink(&mut self, idx: usize) {
        if idx < self.sinks.len() {
            self.sinks.remove(idx); // Drop stops its threads; the bus sender is pruned lazily.
        }
    }

    pub fn start(&mut self, source: Source) {
        self.stop();
        let stop = Arc::new(AtomicBool::new(false));
        let bus = Arc::clone(&self.bus);
        let flag = Arc::clone(&stop);
        thread::spawn(move || match source {
            Source::Loopback => run_loopback(bus, flag),
            Source::TestTone => run_tone(bus, flag),
        });
        self.stop = Some(stop);
        self.source = Some(source);
    }

    pub fn stop(&mut self) {
        if let Some(s) = self.stop.take() {
            s.store(true, Ordering::SeqCst);
        }
        self.source = None;
    }
}

fn broadcast(bus: &Arc<Mutex<Vec<SyncSender<Chunk>>>>, chunk: Vec<(i16, i16)>) {
    let chunk: Chunk = Arc::new(chunk);
    if let Ok(mut senders) = bus.lock() {
        // try_send: a stalled board must never block the others; dead boards are pruned.
        senders.retain(|tx| {
            !matches!(
                tx.try_send(Arc::clone(&chunk)),
                Err(mpsc::TrySendError::Disconnected(_))
            )
        });
    }
}

fn run_tone(bus: Arc<Mutex<Vec<SyncSender<Chunk>>>>, stop: Arc<AtomicBool>) {
    let notes = [261.63f64, 329.63, 392.00, 523.25, 392.00, 329.63];
    let mut t_global = 0usize;
    let start = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        let note = ((t_global as f64 / TARGET_RATE as f64) / 0.5) as usize % notes.len();
        let f = notes[note];
        let mut chunk = Vec::with_capacity(PKT_FRAMES);
        for i in 0..PKT_FRAMES {
            let t = (t_global + i) as f64 / TARGET_RATE as f64;
            let l = (0.25 * (std::f64::consts::TAU * f * t).sin() * 32767.0) as i16;
            let r = (0.25 * (std::f64::consts::TAU * f * 1.002 * t).sin() * 32767.0) as i16;
            chunk.push((l, r));
        }
        t_global += PKT_FRAMES;
        broadcast(&bus, chunk);
        let target =
            Duration::from_secs_f64((t_global as f64 / TARGET_RATE as f64 - 0.04).max(0.0));
        if let Some(wait) = target.checked_sub(start.elapsed()) {
            thread::sleep(wait);
        }
    }
}

fn run_loopback(bus: Arc<Mutex<Vec<SyncSender<Chunk>>>>, stop: Arc<AtomicBool>) {
    let host = cpal::default_host();
    let Some(device) = host.default_output_device() else {
        return;
    };
    let Ok(supported) = device.default_output_config() else {
        return;
    };
    let src_rate = supported.sample_rate().0;
    let src_ch = supported.channels() as usize;
    let fmt = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();

    let (tx, rx) = mpsc::sync_channel::<Vec<(i16, i16)>>(64);
    let err_fn = |e| eprintln!("[WARN] audio stream error: {e}");
    let mut resampler = Resampler::new(src_rate, TARGET_RATE);

    let stream = match fmt {
        SampleFormat::F32 => device.build_input_stream(
            &config,
            move |data: &[f32], _| {
                let mut out = Vec::new();
                resampler.process(data, src_ch, &mut out);
                let _ = tx.try_send(out);
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            &config,
            move |data: &[i16], _| {
                let f: Vec<f32> = data.iter().map(|&s| s as f32 / 32768.0).collect();
                let mut out = Vec::new();
                resampler.process(&f, src_ch, &mut out);
                let _ = tx.try_send(out);
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            &config,
            move |data: &[u16], _| {
                let f: Vec<f32> = data
                    .iter()
                    .map(|&s| (s as f32 - 32768.0) / 32768.0)
                    .collect();
                let mut out = Vec::new();
                resampler.process(&f, src_ch, &mut out);
                let _ = tx.try_send(out);
            },
            err_fn,
            None,
        ),
        _ => return,
    };
    let Ok(stream) = stream else { return };
    if stream.play().is_err() {
        return;
    }
    while !stop.load(Ordering::SeqCst) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(chunk) => broadcast(&bus, chunk),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => break,
        }
    }
}

fn spawn_audio_worker(
    rx: Receiver<Chunk>,
    writer: Arc<Mutex<Box<dyn serialport::SerialPort>>>,
    delay_ms: Arc<AtomicU32>,
    packets: Arc<AtomicU64>,
    state: Arc<Mutex<SinkState>>,
    alive: Arc<AtomicBool>,
    ota_busy: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let mut enc = PacketEncoder::new();
        // Delay line: hold back `delay` frames so slow and fast headsets line up.
        let mut line: VecDeque<(i16, i16)> = VecDeque::new();
        let mut primed = 0usize;
        while alive.load(Ordering::SeqCst) {
            let Ok(chunk) = rx.recv_timeout(Duration::from_millis(200)) else {
                continue;
            };
            if ota_busy.load(Ordering::SeqCst) {
                continue; // firmware upload owns the serial line
            }
            let want = (delay_ms.load(Ordering::Relaxed) as usize * TARGET_RATE as usize) / 1000;
            if want > primed {
                line.extend(std::iter::repeat_n((0, 0), want - primed));
            } else if want < primed {
                let drop = (primed - want).min(line.len());
                line.drain(0..drop);
            }
            primed = want;
            line.extend(chunk.iter().copied());
            let ready = line.len().saturating_sub(want);
            let out: Vec<(i16, i16)> = line.drain(0..ready).collect();
            let mut failed = None;
            enc.push(&out, |pkt| {
                if failed.is_some() {
                    return;
                }
                match writer.lock() {
                    Ok(mut w) => match w.write_all(pkt) {
                        Ok(()) => {
                            packets.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => failed = Some(e.to_string()),
                    },
                    Err(_) => failed = Some("serial lock poisoned".into()),
                }
            });
            if let Some(e) = failed {
                if let Ok(mut s) = state.lock() {
                    s.error = Some(format!("audio write failed: {e}"));
                }
                break;
            }
        }
    });
}

fn spawn_reader(
    mut port: Box<dyn serialport::SerialPort>,
    state: Arc<Mutex<SinkState>>,
    alive: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let mut buf = [0u8; 512];
        let mut line = Vec::<u8>::new();
        while alive.load(Ordering::SeqCst) {
            // Never sit in a blocking read: on Windows the reader and the audio writer share one
            // synchronous handle, so a pending read would stall every packet write for its whole
            // timeout. Read only what is already waiting.
            let waiting = match port.bytes_to_read() {
                Ok(n) => n as usize,
                Err(e) => {
                    if let Ok(mut s) = state.lock() {
                        s.error = Some(format!("serial read failed: {e}"));
                    }
                    break;
                }
            };
            if waiting == 0 {
                thread::sleep(Duration::from_millis(3));
                continue;
            }
            let take = waiting.min(buf.len());
            match port.read(&mut buf[..take]) {
                Ok(n) if n > 0 => {
                    for &b in &buf[..n] {
                        if b == b'\n' {
                            let text = String::from_utf8_lossy(&line).trim().to_string();
                            line.clear();
                            if !text.is_empty() {
                                apply_line(&state, text);
                            }
                        } else if b != b'\r' && line.len() < 512 {
                            line.push(b);
                        }
                    }
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => {
                    if let Ok(mut s) = state.lock() {
                        s.error = Some(format!("serial read failed: {e}"));
                    }
                    break;
                }
            }
        }
    });
}

fn apply_line(state: &Arc<Mutex<SinkState>>, text: String) {
    // Firmware prints "[i] 'name' [AA:BB:CC:DD:EE:FF]" for each discovered device.
    let parsed = parse_found(&text);
    let Ok(mut s) = state.lock() else { return };
    if let Some(f) = parsed {
        if let Some(existing) = s.found.iter_mut().find(|x| x.index == f.index) {
            *existing = f;
        } else {
            s.found.push(f);
        }
    }
    if text.contains("OTA READY") {
        s.ota.ready = true;
    }
    if let Some(n) = text
        .split("OTA ACK ")
        .nth(1)
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        s.ota.acked = n;
    }
    if text.contains("OTA NAK ") {
        s.ota.naks += 1;
    }
    if text.contains("OTA OK") {
        s.ota.done = true;
    }
    if s.ota.active && text.contains("OTA:") && text.contains("[WARN]") {
        s.ota.failed = Some(text.clone());
    }
    if text.contains("Scan finished") {
        s.scanning = false;
    }
    if let Some(rest) = text.split("Connecting to '").nth(1) {
        s.pending_name = rest.split('\'').next().map(str::to_string);
    }
    if text.contains("A2DP CONNECTED") {
        s.connected_to = Some(s.pending_name.take().unwrap_or_else(|| "headset".into()));
    }
    if text.contains("A2DP DISCONNECTED") {
        s.connected_to = None;
    }
    s.log.push_back(text);
    while s.log.len() > LOG_LINES {
        s.log.pop_front();
    }
}

pub fn parse_found(text: &str) -> Option<Found> {
    // Skip the "[INFO]" style prefix: take the first "[<number>]".
    let (index, rest) = text.match_indices('[').find_map(|(i, _)| {
        let rest = &text[i + 1..];
        let close = rest.find(']')?;
        let n: usize = rest[..close].trim().parse().ok()?;
        Some((n, &rest[close..]))
    })?;
    let close = 0;
    let after = &rest[close + 1..];
    let q1 = after.find('\'')?;
    let q2 = after.rfind('\'')?;
    if q2 <= q1 {
        return None;
    }
    let name = after[q1 + 1..q2].to_string();
    let tail = &after[q2 + 1..];
    let b1 = tail.find('[')?;
    let b2 = tail.find(']')?;
    if b2 <= b1 {
        return None;
    }
    let bda = tail[b1 + 1..b2].to_string();
    if bda.len() != 17 {
        return None;
    }
    Some(Found { index, name, bda })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_scan_line() {
        let f = parse_found("[INFO]   [2] 'WH-1000XM4' [AA:BB:CC:DD:EE:FF]").unwrap();
        assert_eq!(
            (f.index, f.name.as_str(), f.bda.as_str()),
            (2, "WH-1000XM4", "AA:BB:CC:DD:EE:FF")
        );
    }

    #[test]
    fn ignores_other_lines() {
        assert!(parse_found("[INFO] Scan finished (3 device(s) found).").is_none());
    }

    #[test]
    fn packets_are_526_bytes() {
        let mut e = PacketEncoder::new();
        let mut sizes = Vec::new();
        e.push(&vec![(100, -100); PKT_FRAMES * 2], |p| sizes.push(p.len()));
        assert_eq!(sizes, vec![526, 526]);
    }
}
