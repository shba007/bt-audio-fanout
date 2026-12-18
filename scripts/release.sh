#!/usr/bin/env bash
# Release helpers.   Usage: scripts/release.sh <command> <version>
#
#   version <x.y.z>   write the version into Cargo.toml/Cargo.lock/package.json
#                     (cocogitto's pre_bump_hook in cog.toml calls this)
#   notes <x.y.z>     print that version's section from CHANGELOG.md (used by release.yml)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
command="${1:-}"
VERSION="${2:-}"
[ -n "$command" ] && [ -n "$VERSION" ] || { sed -n '2,7p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 1; }

case "$command" in
  version)
    set_manifest_version() { # only the [package] table's version
      awk -v v="$VERSION" '
        /^\[/ { in_pkg = ($0 == "[package]") }
        in_pkg && /^version = / && !done { print "version = \"" v "\""; done = 1; next }
        { print }' "$1" > "$1.tmp" && mv "$1.tmp" "$1"
    }
    set_lock_version() { # <Cargo.lock> <crate>
      [ -f "$1" ] || return 0
      awk -v v="$VERSION" -v c="$2" '
        $0 == "name = \"" c "\"" { print; getline; sub(/version = ".*"/, "version = \"" v "\""); print; next }
        { print }' "$1" > "$1.tmp" && mv "$1.tmp" "$1"
    }
    for manifest in "$ROOT/Cargo.toml" "$ROOT/firmware/Cargo.toml"; do
      crate="$(sed -n 's/^name = "\(.*\)"/\1/p' "$manifest" | head -n1)"
      set_manifest_version "$manifest"
      set_lock_version "$(dirname "$manifest")/Cargo.lock" "$crate"
    done
    if [ -f "$ROOT/web/package.json" ]; then
      sed -i.bak "0,/\"version\": \".*\"/s//\"version\": \"$VERSION\"/" "$ROOT/web/package.json" && rm -f "$ROOT/web/package.json.bak"
    fi
    echo "version -> $VERSION"
    ;;
  notes)
    # A cocogitto section starts at "## [v<version>](compare-url) - <date>" (link and v-prefix optional)
    # and runs until the next "## " heading or the closing "- - -" rule.
    awk -v v="$VERSION" '
      BEGIN { gsub(/\./, "\\.", v) }
      /^## / {
        if (found) exit
        if ($0 ~ ("^## \\[?v?" v "[] (]")) { found = 1; next }
      }
      found && /^- - -$/ { exit }
      found { print }' "$ROOT/CHANGELOG.md"
    ;;
  *) echo "unknown command: $command" >&2; exit 1 ;;
esac
