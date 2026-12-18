#!/usr/bin/env bash
# Everyday tasks in one place.   Usage: scripts/dev.sh <command> [args]
#
#   setup               install tooling, create .env, install git hooks
#   build [cargo args]  build the web app (if any) and the firmware, e.g. build --release
#   flash [--release]   build, flash and open the serial monitor (port is auto-detected;
#                       ESPFLASH_PORT=COM3 pins one)
#   monitor             serial monitor only
#   ports               list the serial ports espflash recognises as ESP32 boards
#   ota [port] [--release[=tag]]   update a board over the serial link: local build, or a published release
#   install [tag]       flash a published GitHub release (latest by default) over USB, no build needed
#   check               what CI runs: fmt, clippy -D warnings, release build
#   init <name> [owner/repo]   rename the template for your project
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FIRMWARE_DIR="$ROOT/firmware"
WEB_DIR="$ROOT/web"
PROJECT="$(sed -n 's/^name = "\(.*\)"/\1/p' "$FIRMWARE_DIR/Cargo.toml" | head -n1)"
TARGET_TRIPLE="xtensa-esp32-espidf"

# ── environment ─────────────────────────────────────────────────────────────────────────────
# Everything builds inside the project: firmware/target (Rust output) and firmware/.embuild
# (ESP-IDF + toolchains, see firmware/.cargo/config.toml). Both are git-ignored. Override with
# CARGO_TARGET_DIR / ESP_IDF_TOOLS_INSTALL_DIR if you want them elsewhere.
TARGET_DIR="${CARGO_TARGET_DIR:-$FIRMWARE_DIR/target}"

need() {
  command -v "$1" >/dev/null 2>&1 || { echo "❌ '$1' not found. $2" >&2; exit 1; }
}

# ── commands ────────────────────────────────────────────────────────────────────────────────
# Build the Svelte app that the firmware embeds (feature `web`). Skipped when web/ is absent.
build_web() {
  [ -f "$WEB_DIR/package.json" ] || return 0
  need bun "Install Bun: https://bun.sh (or delete web/ and the \`web\` feature)"
  echo "🌐 Building web app"
  (cd "$WEB_DIR" && bun install --frozen-lockfile && bun run build)
}

# ── release assets ──────────────────────────────────────────────────────────────────────────
# Download the firmware attached to a GitHub Release into a temp dir and verify its SHA-256.
# Sets RELEASE_DIR and RELEASE_TAG. Usage: fetch_release [tag]   (default: latest release)
# Uses `gh` when installed (works for private repos), otherwise plain curl.
fetch_release() {
  local tag="${1:-}" repo
  repo="$(git -C "$ROOT" remote get-url origin 2>/dev/null | sed -E 's#^(https://github.com/|git@github.com:)##; s#\.git$##')"
  [ -n "$repo" ] || { echo "❌ No GitHub 'origin' remote to read releases from." >&2; exit 1; }
  RELEASE_DIR="$(mktemp -d)"
  if command -v gh >/dev/null 2>&1; then
    echo "⬇️  Downloading ${tag:-latest} release of $repo"
    gh release download ${tag:+"$tag"} --repo "$repo" --dir "$RELEASE_DIR" --pattern "$PROJECT-*" --pattern SHA256SUMS.txt
  else
    need curl "Install curl (or the GitHub CLI: https://cli.github.com)"
    local api="https://api.github.com/repos/$repo/releases/${tag:+tags/$tag}${tag:-latest}"
    local json; json="$(curl -fsS "$api")" || { echo "❌ No release found at $api" >&2; exit 1; }
    tag="$(printf '%s' "$json" | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n1)"
    echo "⬇️  Downloading $tag release of $repo"
    local f
    for f in "$PROJECT-$tag.bin" "$PROJECT-$tag.ota.bin" SHA256SUMS.txt; do
      curl -fsSL -o "$RELEASE_DIR/$f" "https://github.com/$repo/releases/download/$tag/$f"
    done
  fi
  RELEASE_TAG="$(ls "$RELEASE_DIR" | sed -n "s/^$PROJECT-\(.*\)\.bin\$/\1/p" | grep -v '\.ota$' | head -n1)"
  [ -n "$RELEASE_TAG" ] || { echo "❌ The release has no $PROJECT-<tag>.bin asset." >&2; exit 1; }
  # Check only the files that were downloaded (the .elf is not needed to flash).
  (cd "$RELEASE_DIR" && for f in "$PROJECT"-*; do grep -F " $f" SHA256SUMS.txt; done | sha256sum -c - >/dev/null) \
    || { echo "❌ SHA-256 mismatch: refusing to flash." >&2; exit 1; }
  echo "✅ Verified $PROJECT $RELEASE_TAG"
}

cmd_setup() {
  need rustup "Install Rust from https://rustup.rs"
  need cargo  "Install Rust from https://rustup.rs"
  local pair bin pkg token
  for pair in espup:espup ldproxy:ldproxy espflash:espflash cog:cocogitto; do
    bin="${pair%%:*}"; pkg="${pair##*:}"
    command -v "$bin" >/dev/null 2>&1 || { echo "📦 Installing $bin..."; cargo install "$pkg" --locked; }
  done
  if ! rustup toolchain list | grep -q '^esp'; then
    echo "📦 Installing the esp Rust toolchain (espup)..."
    espup install
    echo "ℹ️  On Linux/macOS run: source ~/export-esp.sh (add it to your shell profile)"
  fi
  command -v gitleaks >/dev/null 2>&1 || echo "⚠️  gitleaks not found (optional, used by pre-commit): winget install gitleaks | brew install gitleaks"
  if [ -d "$WEB_DIR" ] && ! command -v bun >/dev/null 2>&1; then echo "⚠️  bun not found (needed for web/): https://bun.sh"; fi
  if [ ! -f "$ROOT/.env" ]; then
    cp "$ROOT/.env.example" "$ROOT/.env"
    # Random per-project OTA secret instead of the public placeholder.
    token="$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
    sed -i "s/^OTA_TOKEN=change-me$/OTA_TOKEN=$token/" "$ROOT/.env"
    echo "📝 Created .env from .env.example (with a random OTA_TOKEN), edit the rest."
  fi
  echo "🪝 Installing git hooks (cargo-husky)..."
  (cd "$ROOT" && cargo test --quiet)
  echo "✅ Setup complete. Next: scripts/dev.sh flash"
}

cmd_build() {
  build_web
  cd "$FIRMWARE_DIR"
  echo "🔨 Building $PROJECT (target dir: $TARGET_DIR)"
  cargo build "$@"
}

cmd_flash() {
  need espflash "Run scripts/dev.sh setup"
  local profile=debug arg
  for arg in "$@"; do [ "$arg" = "--release" ] && profile=release; done
  cmd_build "$@"
  echo "⚡ Flashing to hardware..."
  # No --port: espflash picks the board by USB id (CP210x, CH340/CH9102, FTDI, native USB) and asks
  # if several are connected.
  espflash flash --monitor --partition-table "$FIRMWARE_DIR/partitions.csv" "$TARGET_DIR/$TARGET_TRIPLE/$profile/$PROJECT"
}

cmd_monitor() {
  need espflash "Run scripts/dev.sh setup"
  echo "🔍 Connecting to serial monitor (Ctrl+C to quit)..."
  espflash monitor
}

cmd_ports() {
  need espflash "Run scripts/dev.sh setup"
  espflash list-ports
}

# Update over the USB serial link (this project has no Wi-Fi: the radio is all Bluetooth).
# Usage: scripts/dev.sh ota [COMx] [--release[=TAG]]   (--release: use the published release image)   (no port: the bt-gui helper auto-detects the board)
# Flash the merged image (bootloader + partitions + app) of a published release over USB.
cmd_install() {
  need espflash "Run scripts/dev.sh setup"
  fetch_release "${1:-}"
  echo "⚡ Flashing $PROJECT $RELEASE_TAG..."
  espflash write-bin 0x0 "$RELEASE_DIR/$PROJECT-$RELEASE_TAG.bin"
  espflash monitor
}

cmd_ota() {
  need espflash "Run scripts/dev.sh setup"
  local port="auto" image="" from_release=0 tag="" arg
  for arg in "$@"; do
    case "$arg" in
      --release) from_release=1 ;;
      --release=*) from_release=1; tag="${arg#--release=}" ;;
      *) port="$arg" ;;
    esac
  done
  if [ "$from_release" = 1 ]; then
    fetch_release "$tag"
    image="$RELEASE_DIR/$PROJECT-$RELEASE_TAG.ota.bin"
  else
    cmd_build --release
    image="$TARGET_DIR/$TARGET_TRIPLE/release/$PROJECT.ota.bin"
    espflash save-image --chip "${CHIP:-esp32}" --partition-table "$FIRMWARE_DIR/partitions.csv" \
      "$TARGET_DIR/$TARGET_TRIPLE/release/$PROJECT" "$image"
  fi
  (cd "$ROOT" && cargo run --release -p bt-gui -- --ota "$port" "$image")
}

cmd_check() {
  if [ -f "$WEB_DIR/package.json" ]; then
    need bun "Install Bun: https://bun.sh"
    echo "🌐 Type-checking web app"
    (cd "$WEB_DIR" && bun install --frozen-lockfile && bun run check)
  fi
  build_web
  cd "$FIRMWARE_DIR"
  echo "🧼 cargo fmt --check"
  cargo fmt --all -- --check
  echo "🧹 cargo clippy"
  cargo clippy --all-targets -- -D warnings
  echo "🔨 cargo build --release"
  cargo build --release
  echo "✅ All checks passed"
}

cmd_init() {
  local name="${1:?usage: scripts/dev.sh init <project-name> [owner/repo]}" repo="${2:-}"
  local old="iotemplate" old_repo="shba007/iotemplate" files f
  [[ "$name" =~ ^[a-z][a-z0-9-]*$ ]] || { echo "❌ name must be lowercase letters, digits or - (it becomes the mDNS hostname)" >&2; exit 1; }

  files=$(cd "$ROOT" && git ls-files 2>/dev/null | grep -vE '\.(png|webp|jpg|ico)$|(^|/)Cargo\.lock$' || true)
  [ -n "$files" ] || files=$(cd "$ROOT" && find . -type f -not -path './.git/*' -not -path '*/target/*' -not -path '*/node_modules/*' -not -path '*/dist/*' | sed 's|^\./||' | grep -vE '\.(png|webp|jpg|ico)$|(^|/)Cargo\.lock$')
  while IFS= read -r f; do
    [ -f "$ROOT/$f" ] || continue
    [ -n "$repo" ] && sed -i.bak "s|$old_repo|$repo|g" "$ROOT/$f"
    sed -i.bak "s|$old|$name|g" "$ROOT/$f"
    rm -f "$ROOT/$f.bak"
  done <<< "$files"
  # Lockfiles hold our own crate names too.
  for f in Cargo.lock firmware/Cargo.lock; do
    [ -f "$ROOT/$f" ] && sed -i.bak "s|\"$old|\"$name|g" "$ROOT/$f" && rm -f "$ROOT/$f.bak"
  done
  if [ -n "$repo" ]; then
    sed -i.bak "s|^owner = .*|owner = \"${repo%%/*}\"|; s|^repository = .*|repository = \"${repo##*/}\"|" "$ROOT/cog.toml"
    rm -f "$ROOT/cog.toml.bak"
  fi
  echo "✅ Renamed '$old' -> '$name'${repo:+ (repo: $repo)}"
  echo "   Next: scripts/dev.sh setup"
}

command="${1:-}"
[ $# -gt 0 ] && shift
case "$command" in
  setup|build|flash|monitor|ports|ota|install|check|init) "cmd_$command" "$@" ;;
  *) sed -n '2,13p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; [ -z "$command" ] || exit 1 ;;
esac
