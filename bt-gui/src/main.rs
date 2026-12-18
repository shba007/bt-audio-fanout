//! bt-audio-fanout desktop app (GPUI).
//!
//! Captures Windows system audio and fans it out to several ESP32 A2DP bridges,
//! one board per Bluetooth headset.

mod codec;
mod engine;

use engine::{detect_esp_ports, Engine, Source};
use gpui::{
    div, prelude::*, px, rgb, size, App, Bounds, Context, IntoElement, Render, SharedString,
    TaskExt, Window, WindowBounds, WindowOptions,
};
use gpui_platform::application;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const BG: u32 = 0x11131a;
const CARD: u32 = 0x1b1e29;
const BTN: u32 = 0x2b3042;
const BTN_HOT: u32 = 0x3b4260;
const ACCENT: u32 = 0x5b8cff;
const GOOD: u32 = 0x4cc38a;
const BAD: u32 = 0xe5646e;
const TEXT: u32 = 0xe6e8ef;
const MUTED: u32 = 0x8a90a6;

struct App_ {
    engine: Engine,
    source: Source,
    message: Option<String>,
    /// Set when the user pressed Stop, so streaming is not restarted automatically.
    user_stopped: bool,
    show_advanced: bool,
    /// When each board was first seen (a headset scan starts a few seconds later on its own).
    first_seen: HashMap<String, Instant>,
    auto_scanned: HashSet<String>,
}

fn button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    color: u32,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id.into())
        .px_3()
        .py_1()
        .rounded_md()
        .bg(rgb(color))
        .hover(|s| s.bg(rgb(BTN_HOT)))
        .cursor_pointer()
        .text_sm()
        .text_color(rgb(TEXT))
        .child(label.into())
}

fn dot(color: u32) -> gpui::Div {
    div().w(px(10.0)).h(px(10.0)).rounded_full().bg(rgb(color))
}

impl App_ {
    /// Background chores, run from the repaint timer: start the first headset scan once a board has
    /// settled, and begin streaming as soon as any headset is connected.
    fn housekeeping(&mut self) {
        let mut any_connected = false;
        for sink in &self.engine.sinks {
            let (connected, scanning, found) = {
                let s = sink.state.lock().unwrap();
                (s.connected_to.is_some(), s.scanning, !s.found.is_empty())
            };
            any_connected |= connected;
            let seen = *self
                .first_seen
                .entry(sink.port_name.clone())
                .or_insert_with(Instant::now);
            // Give a remembered headset time to reconnect by itself before scanning.
            if !connected
                && !scanning
                && !found
                && seen.elapsed() > Duration::from_secs(8)
                && self.auto_scanned.insert(sink.port_name.clone())
            {
                sink.scan();
            }
        }
        if any_connected && self.engine.source.is_none() && !self.user_stopped {
            self.engine.start(self.source);
        }
    }

    fn board_card(&self, i: usize, cx: &mut Context<Self>) -> gpui::Div {
        let sink = &self.engine.sinks[i];
        let (connected, scanning, found, log, error, ota) = {
            let s = sink.state.lock().unwrap();
            (
                s.connected_to.clone(),
                s.scanning,
                s.found.clone(),
                s.log.iter().rev().take(4).cloned().collect::<Vec<_>>(),
                s.error.clone(),
                s.ota.clone(),
            )
        };
        let delay = sink.delay_ms.load(Ordering::Relaxed);

        let (color, status): (u32, String) = if ota.active {
            (
                ACCENT,
                format!("Updating firmware {}%", ota.acked * 100 / ota.total.max(1)),
            )
        } else if let Some(f) = &ota.failed {
            (BAD, format!("Update failed: {f}"))
        } else if ota.done {
            (GOOD, "Firmware updated, board restarting".into())
        } else if let Some(e) = &error {
            (BAD, e.clone())
        } else if let Some(n) = &connected {
            (GOOD, format!("Connected to {n}"))
        } else if scanning {
            (ACCENT, "Looking for headsets…".into())
        } else {
            (MUTED, "No headset connected".into())
        };

        let mut card = div()
            .p_4()
            .rounded_lg()
            .bg(rgb(CARD))
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(dot(color))
                    .child(div().text_color(rgb(TEXT)).child(status))
                    .child(div().flex_1())
                    .child(div().text_xs().text_color(rgb(MUTED)).child(format!(
                        "Board {} · {}",
                        i + 1,
                        sink.port_name
                    ))),
            );

        if connected.is_some() {
            // Connected: sync delay and a way to let go.
            card = card.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_sm().text_color(rgb(MUTED)).child("Delay"))
                    .child(button(format!("dm-{i}"), "−", BTN).on_click(cx.listener(
                        move |this, _, _, cx| {
                            if let Some(s) = this.engine.sinks.get(i) {
                                let d = s.delay_ms.load(Ordering::Relaxed).saturating_sub(10);
                                s.delay_ms.store(d, Ordering::Relaxed);
                            }
                            cx.notify();
                        },
                    )))
                    .child(div().w(px(64.0)).text_center().child(format!("{delay} ms")))
                    .child(button(format!("dp-{i}"), "+", BTN).on_click(cx.listener(
                        move |this, _, _, cx| {
                            if let Some(s) = this.engine.sinks.get(i) {
                                let d = (s.delay_ms.load(Ordering::Relaxed) + 10).min(1000);
                                s.delay_ms.store(d, Ordering::Relaxed);
                            }
                            cx.notify();
                        },
                    )))
                    .child(div().flex_1())
                    .child(
                        button(format!("dc-{i}"), "Disconnect", BTN).on_click(cx.listener(
                            move |this, _, _, cx| {
                                if let Some(s) = this.engine.sinks.get(i) {
                                    s.send_command("disconnect");
                                }
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        button(format!("fg-{i}"), "Forget", BTN).on_click(cx.listener(
                            move |this, _, _, cx| {
                                if let Some(s) = this.engine.sinks.get(i) {
                                    s.send_command("unpair");
                                }
                                cx.notify();
                            },
                        )),
                    ),
            );
        } else {
            // Not connected: the headsets found by the scan, one tap to connect.
            let mut list = div().flex().flex_col().gap_2();
            for f in found {
                let idx = f.index;
                list = list.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(div().child(f.name.clone()))
                        .child(div().text_xs().text_color(rgb(MUTED)).child(f.bda.clone()))
                        .child(div().flex_1())
                        .child(button(format!("c-{i}-{idx}"), "Connect", ACCENT).on_click(
                            cx.listener(move |this, _, _, cx| {
                                if let Some(s) = this.engine.sinks.get(i) {
                                    s.send_command(&format!("connect {idx}"));
                                }
                                cx.notify();
                            }),
                        )),
                );
            }
            card = card.child(list).child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        button(
                            format!("scan-{i}"),
                            if scanning {
                                "Scanning…"
                            } else {
                                "Find headsets"
                            },
                            if scanning { BTN } else { ACCENT },
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(s) = this.engine.sinks.get(i) {
                                s.scan();
                            }
                            cx.notify();
                        })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child("Put the headset in pairing mode first."),
                    ),
            );
        }

        if self.show_advanced {
            let mut adv =
                div().flex().flex_col().gap_1().child(
                    div()
                        .flex()
                        .gap_2()
                        .child(button(format!("fw-{i}"), "Update firmware…", BTN).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.engine.stop();
                                this.user_stopped = true;
                                if let Some(s) = this.engine.sinks.get(i) {
                                    let ctx = s.ota_ctx();
                                    std::thread::spawn(move || {
                                        let Some(path) = rfd::FileDialog::new()
                                            .add_filter("app image (*.ota.bin)", &["bin"])
                                            .set_title(
                                                "Pick the app image built by `scripts/dev.sh ota`",
                                            )
                                            .pick_file()
                                        else {
                                            return;
                                        };
                                        match std::fs::read(&path) {
                                            Ok(image) => {
                                                let _ = ctx.flash(&image);
                                            }
                                            Err(e) => {
                                                eprintln!("cannot read {}: {e}", path.display())
                                            }
                                        }
                                    });
                                }
                                cx.notify();
                            }),
                        ))
                        .child(button(format!("rm-{i}"), "Remove board", BTN).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.engine.remove_sink(i);
                                cx.notify();
                            }),
                        )),
                );
            for l in log.into_iter().rev() {
                adv = adv.child(div().text_xs().text_color(rgb(MUTED)).child(l));
            }
            card = card.child(adv);
        }
        card
    }
}

impl Render for App_ {
    fn render(&mut self, _w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let streaming = self.engine.source.is_some();
        let connected_boards = self
            .engine
            .sinks
            .iter()
            .filter(|s| {
                s.state
                    .lock()
                    .map(|x| x.connected_to.is_some())
                    .unwrap_or(false)
            })
            .count();

        let mut source_row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().text_sm().text_color(rgb(MUTED)).child("Play"));
        for (src, id) in [
            (Source::Loopback, "src-sys"),
            (Source::TestTone, "src-tone"),
        ] {
            let active = self.source == src;
            source_row = source_row.child(
                button(id, src.label(), if active { ACCENT } else { BTN }).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.source = src;
                        if this.engine.source.is_some() {
                            this.engine.start(src);
                        }
                        cx.notify();
                    },
                )),
            );
        }

        let mut root = div()
            .size_full()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .p_5()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(div().text_xl().child("BT Audio Fan-out"))
                            .child(div().text_sm().text_color(rgb(MUTED)).child(
                                if self.engine.sinks.is_empty() {
                                    "Plug in an ESP32 board".to_string()
                                } else if streaming {
                                    format!("Streaming to {connected_boards} headset(s)")
                                } else if connected_boards > 0 {
                                    "Paused".to_string()
                                } else {
                                    "Connect a headset to start".to_string()
                                },
                            )),
                    )
                    .child(div().flex_1())
                    .child(
                        button(
                            "go",
                            if streaming { "Stop" } else { "Start" },
                            if streaming { BAD } else { ACCENT },
                        )
                        .px_6()
                        .py_2()
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.engine.source.is_some() {
                                this.engine.stop();
                                this.user_stopped = true;
                            } else {
                                this.engine.start(this.source);
                                this.user_stopped = false;
                            }
                            cx.notify();
                        })),
                    ),
            )
            .child(source_row);

        if let Some(m) = &self.message {
            root = root.child(div().text_sm().text_color(rgb(BAD)).child(m.clone()));
        }

        let mut list = div()
            .id("boards")
            .flex()
            .flex_col()
            .gap_3()
            .flex_1()
            .overflow_y_scroll();
        if self.engine.sinks.is_empty() {
            list = list.child(
                div()
                    .p_4()
                    .rounded_lg()
                    .bg(rgb(CARD))
                    .text_color(rgb(MUTED))
                    .child("No board found. Connect an ESP32 with a USB cable; it shows up here by itself."),
            );
        }
        for i in 0..self.engine.sinks.len() {
            list = list.child(self.board_card(i, cx));
        }
        root = root.child(list);

        let mut footer = div().flex().items_center().gap_2().child(
            button(
                "adv",
                if self.show_advanced {
                    "Hide advanced"
                } else {
                    "Advanced"
                },
                BG,
            )
            .text_color(rgb(MUTED))
            .on_click(cx.listener(|this, _, _, cx| {
                this.show_advanced = !this.show_advanced;
                cx.notify();
            })),
        );
        if self.show_advanced {
            // Boards the auto-detection does not recognise can still be added by hand.
            for p in Engine::available_ports()
                .into_iter()
                .filter(|p| !self.engine.has_port(p))
            {
                let name = p.clone();
                footer = footer.child(button(format!("add-{p}"), format!("+ {p}"), BTN).on_click(
                    cx.listener(move |this, _, _, cx| {
                        this.message = this.engine.add_sink(&name).err();
                        cx.notify();
                    }),
                ));
            }
        }
        root.child(footer)
    }
}

/// Headless firmware update: `bt-gui --ota <COMx|auto> <app image.bin>` (used by `scripts/dev.sh ota`).
fn ota_cli(port: &str, file: &str) -> i32 {
    let port = if port == "auto" {
        let found = detect_esp_ports();
        match found.as_slice() {
            [one] => one.clone(),
            [] => {
                eprintln!(
                    "no ESP32 serial port detected: plug the board in or pass the port (e.g. COM5)"
                );
                return 1;
            }
            many => {
                eprintln!(
                    "several ESP32 ports found ({}): pass one explicitly",
                    many.join(", ")
                );
                return 1;
            }
        }
    } else {
        port.to_string()
    };
    let image = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("cannot read {file}: {e}");
            return 1;
        }
    };
    let mut engine = Engine::new();
    if let Err(e) = engine.add_sink(&port) {
        eprintln!("cannot open {port}: {e}");
        return 1;
    }
    std::thread::sleep(Duration::from_millis(800));
    println!("Updating {port} with {} ({} bytes)…", file, image.len());
    let ctx = engine.sinks[0].ota_ctx();
    let state = std::sync::Arc::clone(&engine.sinks[0].state);
    let worker = std::thread::spawn(move || ctx.flash(&image));
    while !worker.is_finished() {
        std::thread::sleep(Duration::from_millis(300));
        if let Ok(s) = state.lock() {
            print!("\r  {}%   ", s.ota.acked * 100 / s.ota.total.max(1));
            let _ = std::io::Write::flush(&mut std::io::stdout());
        }
    }
    match worker.join() {
        Ok(Ok(())) => {
            println!("\ndone: the board is rebooting into the new firmware");
            0
        }
        Ok(Err(e)) => {
            eprintln!("\nupdate failed: {e}");
            1
        }
        Err(_) => 1,
    }
}

/// Headless stream test: `bt-gui --test <COMx> <seconds> [tone|system]`. Streams to an already
/// connected board and prints its packet, drop and underrun counters afterwards.
fn stream_test(port: &str, secs: u64, source: Source) -> i32 {
    let mut engine = Engine::new();
    if let Err(e) = engine.add_sink(port) {
        eprintln!("cannot open {port}: {e}");
        return 1;
    }
    std::thread::sleep(Duration::from_millis(800));
    engine.sinks[0].send_command("status");
    std::thread::sleep(Duration::from_millis(1500));
    if let Ok(s) = engine.sinks[0].state.lock() {
        for l in s.log.iter() {
            println!("pre: {l}");
        }
    }
    engine.start(source);
    println!("Streaming {} to {port} for {secs} s…", source.label());
    for sec in 1..=secs {
        std::thread::sleep(Duration::from_secs(1));
        println!(
            "t={sec:>2}s host packets sent: {}",
            engine.sinks[0].packets.load(Ordering::Relaxed)
        );
    }
    engine.sinks[0].send_command("buf");
    std::thread::sleep(Duration::from_millis(1500));
    if let Ok(s) = engine.sinks[0].state.lock() {
        if let Some(e) = &s.error {
            println!("error: {e}");
        }
        for l in s.log.iter().rev().take(18).rev() {
            println!("{l}");
        }
    }
    engine.stop();
    0
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--ota") {
        match (args.get(1), args.get(2)) {
            (Some(port), Some(file)) => std::process::exit(ota_cli(port, file)),
            _ => {
                eprintln!("usage: bt-gui --ota <COMx|auto> <app image.bin>");
                std::process::exit(2);
            }
        }
    }
    if args.first().map(String::as_str) == Some("--test") {
        let port = args.get(1).map(String::as_str).unwrap_or("auto");
        let secs = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(20);
        let source = match args.get(3).map(String::as_str) {
            Some("tone") => Source::TestTone,
            _ => Source::Loopback,
        };
        std::process::exit(stream_test(port, secs, source));
    }
    application().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(560.0), px(680.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| {
                cx.new(|cx| {
                    // Repaint ~7×/s so scan results, connection state and counters stay live.
                    cx.spawn(async move |this, cx| {
                        let mut tick = 0u32;
                        loop {
                            cx.background_executor()
                                .timer(Duration::from_millis(150))
                                .await;
                            tick += 1;
                            // Look for newly plugged-in boards about every 2 s.
                            if this
                                .update(cx, |app: &mut App_, cx| {
                                    if tick % 14 == 1 {
                                        app.engine.auto_sync();
                                    }
                                    app.housekeeping();
                                    cx.notify()
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    })
                    .detach();
                    App_ {
                        engine: Engine::new(),
                        source: Source::Loopback,
                        message: None,
                        user_stopped: false,
                        show_advanced: false,
                        first_seen: HashMap::new(),
                        auto_scanned: HashSet::new(),
                    }
                })
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
