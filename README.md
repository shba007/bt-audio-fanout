# bt-audio-fanout

> Stream Windows audio to several Bluetooth headsets at once: a GPUI desktop app plus one ESP32 A2DP bridge per headset.
> Scaffolded from [iotemplate](https://github.com/shba007/iotemplate).

## How it works

* **`firmware/`** is an ESP32 Classic-Bluetooth A2DP source. It receives framed IMA-ADPCM audio over UART0 and sends
  SBC to the paired headset. Wi-Fi is off so the whole radio serves Bluetooth.
* **`bt-gui/`** is a [GPUI](https://gpui.rs) desktop app. It captures system audio (WASAPI loopback), resamples to
  44.1 kHz, encodes ADPCM and **fans the same stream out to any number of boards**, each on its own serial port, with a
  per-board delay for latency alignment.
* **One headset per board.** The ESP32 Bluedroid A2DP source supports a single sink, so several listeners means several
  ESP32 boards. Start with two to try it.

## Schematic

An ESP32 Bluetooth A2DP source can serve **one** headset at a time, so to let several people listen to the same stream,
use **one ESP32 board per headset**. The desktop app captures the PC's audio once, compresses it to IMA-ADPCM and sends the
same stream to every board over its own USB serial port; each board is a wired-audio-to-Bluetooth bridge.

![bt-audio-fanout wiring schematic](./assets/schematic.svg)

Source: [`assets/schematic.dot`](./assets/schematic.dot) ([Graphviz](https://graphviz.org), plain text). Edit it, then re-render with
`dot -Tsvg assets/schematic.dot -o assets/schematic.svg`. Blue = logic, red = power, black = ground, orange = motor,
purple dashed = wireless.

![bt-audio-fanout pinout](./assets/pinout.svg)

Pinout overlay on the ESP32-DevKitC board art ([`assets/pinout.svg`](./assets/pinout.svg), editable SVG; open it full size to zoom).

| Pin    | Use                                                      |
| :----- | :------------------------------------------------------- |
| GPIO1  | UART0 TX → USB serial (logs, scan results)               |
| GPIO3  | UART0 RX ← USB serial (ADPCM audio and text commands)    |

No other wiring: each board is powered and fed over its own USB cable.

## Quick start

```bash
scripts/dev.sh setup                 # tooling, git hooks
scripts/dev.sh flash                 # flash each board (port auto-detected; ESPFLASH_PORT=COM5 to pick when several boards are plugged in)
cargo +stable-x86_64-pc-windows-msvc run --release -p bt-gui
```

In the app: boards are **auto-detected** (USB CP210x/CH340/CH9102/FTDI/native; hot-plug is picked up within ~2 s), so there is nothing to type. Use **+ COMx** only for adapters it does not recognise (**Auto-detect: off** disables it). Then press **Scan**, click a headset to connect (it is remembered in the
board's NVS and reconnects on boot), then **Start streaming**. **Source** switches between system audio and a test tone;
play a file in any player and it is captured too. Windows needs the MSVC toolchain and the Windows SDK for GPUI.

The per-board **Sync delay** (10 ms steps) lines up headsets with different Bluetooth latency.

## Layout

```text
├── .cargo-husky/     # git hooks (`pre-commit`, `commit-msg`) installed by cargo-husky
├── .github/          # CI/CD workflows (`integrate`, `release`, `deploy`)
├── bt-gui/           # GPUI desktop app: capture, resample, ADPCM, multi-board fan-out
│   └── src/{main.rs (UI), engine.rs (sources, sinks, serial), codec.rs (ADPCM, resampler)}
├── firmware/         # the ESP32 crate (target `xtensa-esp32-espidf`, toolchain `esp`)
├── hooks/            # host crate whose only job is to install the git hooks
├── scripts/          # setup / build / flash / monitor / check / release helpers
└── cog.toml          # commit types, bump + changelog rules
```

## Scripts

| Script                     | Purpose                                                            |
| :------------------------- | :----------------------------------------------------------------- |
| `scripts/dev.sh setup`     | Install tooling, install git hooks                                 |
| `scripts/dev.sh build`     | Build the firmware (`--release` supported)                         |
| `scripts/dev.sh install [tag]` | Flash a published GitHub release (latest by default) over USB, checksum-verified, no toolchain build |
| `scripts/dev.sh ports`     | List detected serial ports                                         |
| `scripts/dev.sh ota [port]`| Update a board over the serial link                                |
| `scripts/dev.sh flash`     | Build, flash, open the serial monitor                              |
| `scripts/dev.sh monitor`   | Serial monitor only                                                |
| `scripts/dev.sh check`     | What CI runs: fmt, clippy `-D warnings`, release build             |
| `scripts/release.sh`       | Version sync and release notes (used by `cog bump` and CI)         |

Build output stays in the project: `firmware/target` and `firmware/.embuild` (both git-ignored). See the
[template README](https://github.com/shba007/iotemplate#troubleshooting) if a Windows path-length error appears.

## Firmware updates (serial OTA)

This project keeps Wi-Fi off, so updates go over the same USB cable:

```bash
scripts/dev.sh ota          # build --release, then push it to the auto-detected board
scripts/dev.sh ota COM5     # or name the port when several boards are attached
```

The firmware has an `ota <bytes>` command: it streams the image into the inactive slot in 4 KiB blocks (each acknowledged), verifies it, switches the boot partition and reboots. The GUI offers the same through each board's **Firmware…** button (pick the `*.ota.bin` from a release). The first flash must include `partitions.csv` (two 1728 KB slots; `scripts/dev.sh flash` does it). A failed or interrupted transfer leaves the running image untouched.

## Wire protocol

Each packet: `0xAA 0x55` sync, `"AD"`, `u16` frame count (512), per-channel predictor (`i16`) and step index, then 512 bytes
of packed 4-bit L/R nibbles: 526 bytes, ~11.6 ms of audio, ~45 KB/s per board inside 921 600 baud. Text commands share the
same UART: `scan`, `list`, `connect <n>`, `disconnect`, `unpair`, `status`, `buf`, `tone on|off`, `vol <0-100>`.

## Headset capabilities

| Capability                    | Profile                | Status                                                          |
| :---------------------------- | :--------------------- | :-------------------------------------------------------------- |
| Discovery, pairing, remember  | GAP + NVS              | Implemented (`scan`, `connect`, `unpair`)                       |
| Stereo audio                  | A2DP source, SBC       | Implemented, 44.1 kHz 16-bit                                    |
| Volume, media buttons         | AVRCP                  | Implemented (`vol`, `HEADSET BTN:` events)                      |
| Microphone / battery %        | HFP AG                 | Implemented (`mic on`/`mic off`, battery via `+IPHONEACCEV`) |
| AAC / aptX / LDAC             | Vendor A2DP codecs     | Not available in ESP-IDF Bluedroid (SBC only)                   |
| Several headsets per board    | -                      | Not possible: Bluedroid A2DP source = one sink. Use more boards |

Standard DevKits (CH9102 / CP2102) have no native USB, so Windows cannot see the ESP32 as a Bluetooth adapter; audio goes
over the serial link instead.

## Git hooks and CI/CD

* `pre-commit`: gitleaks, then rustfmt on staged files (`HUSKY_CLIPPY=1` adds clippy).
* `commit-msg`: [Conventional Commits](https://www.conventionalcommits.org), checked by `cog verify`.
* GitHub Actions: `integrate.yml` (checks + release PR), `release.yml` (GitHub Release), `deploy.yml` (firmware assets).

## Releasing

Work on `develop` with Conventional Commits. A green push opens a `ci(release): update version` PR (`cog bump`); merge it,
then promote `develop` to `main` with a **merge commit**. `release.yml` publishes the GitHub Release and `deploy.yml`
attaches the firmware (`.elf`, merged `.bin`, checksums). One-time setup: a `GH_PAT` secret and "Allow GitHub Actions to
create pull requests". Details: [iotemplate README](https://github.com/shba007/iotemplate#releasing).

## License

MIT
