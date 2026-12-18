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
use std::sync::atomic::Ordering;
use std::time::Duration;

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

impl Render for App_ {
    fn render(&mut self, _w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let streaming = self.engine.source.is_some();
        let ports: Vec<String> = Engine::available_ports()
            .into_iter()
            .filter(|p| !self.engine.has_port(p))
            .collect();

        let mut root = div()
            .size_full()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(div().text_xl().child("BT Audio Fan-out"))
                    .child(div().text_sm().text_color(rgb(MUTED)).child(format!(
                        "{} board(s) · one ESP32 per headset",
                        self.engine.sinks.len()
                    )))
                    .child(div().flex_1())
                    .child(
                        button(
                            "auto",
                            format!(
                                "Auto-detect: {}",
                                if self.engine.auto { "on" } else { "off" }
                            ),
                            BTN,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.engine.auto = !this.engine.auto;
                            if this.engine.auto {
                                this.engine.auto_sync();
                            }
                            cx.notify();
                        })),
                    )
                    .child(
                        button("src", format!("Source: {}", self.source.label()), BTN).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.source = match this.source {
                                    Source::Loopback => Source::TestTone,
                                    Source::TestTone => Source::Loopback,
                                };
                                if this.engine.source.is_some() {
                                    this.engine.start(this.source);
                                }
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        button(
                            "go",
                            if streaming {
                                "Stop streaming"
                            } else {
                                "Start streaming"
                            },
                            if streaming { BAD } else { ACCENT },
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.engine.source.is_some() {
                                this.engine.stop();
                            } else {
                                this.engine.start(this.source);
                            }
                            cx.notify();
                        })),
                    ),
            );

        if let Some(m) = &self.message {
            root = root.child(div().text_sm().text_color(rgb(BAD)).child(m.clone()));
        }

        // Port picker: one button per free serial port.
        let mut picker = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(div().text_sm().text_color(rgb(MUTED)).child("Add board:"));
        if ports.is_empty() {
            picker = picker.child(
                div()
                    .text_sm()
                    .text_color(rgb(MUTED))
                    .child("no free serial ports"),
            );
        }
        for p in ports {
            let name = p.clone();
            picker = picker.child(button(format!("add-{p}"), format!("+ {p}"), BTN).on_click(
                cx.listener(move |this, _, _, cx| {
                    this.message = this.engine.add_sink(&name).err();
                    cx.notify();
                }),
            ));
        }
        root = root.child(picker);

        let mut list = div()
            .id("sinks")
            .flex()
            .flex_col()
            .gap_3()
            .flex_1()
            .overflow_y_scroll();
        for (i, sink) in self.engine.sinks.iter().enumerate() {
            let (connected, scanning, found, log, error, ota) = {
                let s = sink.state.lock().unwrap();
                (
                    s.connected_to.clone(),
                    s.scanning,
                    s.found.clone(),
                    s.log.iter().rev().take(3).cloned().collect::<Vec<_>>(),
                    s.error.clone(),
                    s.ota.clone(),
                )
            };
            let delay = sink.delay_ms.load(Ordering::Relaxed);
            let pkts = sink.packets.load(Ordering::Relaxed);

            let status = match (&error, &connected) {
                _ if ota.active => div().text_color(rgb(ACCENT)).child(format!(
                    "updating firmware {}%",
                    ota.acked * 100 / ota.total.max(1)
                )),
                _ if ota.failed.is_some() => div().text_color(rgb(BAD)).child(format!(
                    "update failed: {}",
                    ota.failed.clone().unwrap_or_default()
                )),
                _ if ota.done => div()
                    .text_color(rgb(GOOD))
                    .child("firmware updated, board rebooting"),
                (Some(e), _) => div().text_color(rgb(BAD)).child(e.clone()),
                (None, Some(n)) => div().text_color(rgb(GOOD)).child(format!("● {n}")),
                (None, None) if scanning => div().text_color(rgb(ACCENT)).child("scanning…"),
                _ => div().text_color(rgb(MUTED)).child("○ no headset"),
            };

            let mut card =
                div()
                    .p_3()
                    .rounded_lg()
                    .bg(rgb(CARD))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(div().text_lg().child(sink.port_name.clone()))
                            .child(status)
                            .child(div().flex_1())
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .child(format!("{pkts} pkts")),
                            )
                            .child(
                                button(format!("scan-{i}"), "Scan", BTN).on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        if let Some(s) = this.engine.sinks.get(i) {
                                            s.scan();
                                        }
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(button(format!("unpair-{i}"), "Unpair", BTN).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    if let Some(s) = this.engine.sinks.get(i) {
                                        s.send_command("unpair");
                                    }
                                    cx.notify();
                                }),
                            ))
                            .child(button(format!("fw-{i}"), "Firmware…", BTN).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.engine.stop();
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
                            .child(
                                button(format!("rm-{i}"), "Remove", BTN).on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.engine.remove_sink(i);
                                        cx.notify();
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_sm().text_color(rgb(MUTED)).child("Sync delay"))
                            .child(button(format!("dm-{i}"), "−10", BTN).on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if let Some(s) = this.engine.sinks.get(i) {
                                        let d =
                                            s.delay_ms.load(Ordering::Relaxed).saturating_sub(10);
                                        s.delay_ms.store(d, Ordering::Relaxed);
                                    }
                                    cx.notify();
                                },
                            )))
                            .child(div().w(px(64.0)).text_center().child(format!("{delay} ms")))
                            .child(button(format!("dp-{i}"), "+10", BTN).on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if let Some(s) = this.engine.sinks.get(i) {
                                        let d = (s.delay_ms.load(Ordering::Relaxed) + 10).min(1000);
                                        s.delay_ms.store(d, Ordering::Relaxed);
                                    }
                                    cx.notify();
                                },
                            ))),
                    );

            if !found.is_empty() {
                let mut devs = div().flex().flex_wrap().gap_2();
                for f in found {
                    let idx = f.index;
                    devs = devs.child(
                        button(
                            format!("c-{i}-{idx}"),
                            format!("{} · {}", f.name, f.bda),
                            BTN,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(s) = this.engine.sinks.get(i) {
                                s.send_command(&format!("connect {idx}"));
                            }
                            cx.notify();
                        })),
                    );
                }
                card = card.child(devs);
            }
            for l in log.into_iter().rev() {
                card = card.child(div().text_xs().text_color(rgb(MUTED)).child(l));
            }
            list = list.child(card);
        }
        root.child(list)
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
    application().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(820.0), px(640.0)), cx);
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
                    }
                })
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
