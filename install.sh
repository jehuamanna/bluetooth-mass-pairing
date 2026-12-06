#!/usr/bin/env bash
# Install BT Audio Hub for the current user (no root needed).
#
#   ./install.sh              build and install
#   ./install.sh --uninstall  remove everything this script installed
#
# Installs:
#   ~/.local/bin/bt-audio-hub
#   ~/.local/share/applications/bt-audio-hub.desktop
#   ~/.local/share/icons/hicolor/scalable/apps/bt-audio-hub.svg
set -euo pipefail

APP=bt-audio-hub
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="${XDG_BIN_HOME:-$HOME/.local/bin}"
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}"
APPS_DIR="$DATA_DIR/applications"
ICON_DIR="$DATA_DIR/icons/hicolor/scalable/apps"

info() { printf '\033[1;32m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33mwarning:\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }

refresh_caches() {
    command -v update-desktop-database >/dev/null && update-desktop-database -q "$APPS_DIR" || true
    command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -q -t "$DATA_DIR/icons/hicolor" || true
}

uninstall() {
    info "Removing $APP"
    # Stop the combined output if it is running: per-headset loopbacks, then the virtual sink.
    pkill -f "^pipewire -c .*/$APP/" 2>/dev/null || true
    if command -v pactl >/dev/null; then
        pactl list short modules 2>/dev/null \
            | awk -F'\t' '$2=="module-null-sink" && $3 ~ /sink_name=bt_audio_hub_combined/ {print $1}' \
            | xargs -r -n1 pactl unload-module || true
    fi
    rm -f "$BIN_DIR/$APP" "$APPS_DIR/$APP.desktop" "$ICON_DIR/$APP.svg"
    refresh_caches
    info "Done. Your settings in ~/.config/$APP were kept (delete that folder to remove them)."
}

if [[ "${1:-}" == "--uninstall" ]]; then
    uninstall
    exit 0
fi

info "Checking requirements"
command -v cargo >/dev/null || die "cargo not found. Install Rust: https://rustup.rs (or: sudo pacman -S rust)"
missing=()
for tool in pactl bluetoothctl pipewire setsid; do
    command -v "$tool" >/dev/null || missing+=("$tool")
done
if ((${#missing[@]})); then
    warn "missing at runtime: ${missing[*]}"
    warn "on Arch: sudo pacman -S pipewire pipewire-pulse libpulse bluez bluez-utils util-linux"
fi

info "Building release binary (first build takes a minute)"
cargo build --release --manifest-path "$ROOT/Cargo.toml"

info "Installing to $BIN_DIR"
install -Dm755 "$ROOT/target/release/$APP" "$BIN_DIR/$APP"
install -Dm644 "$ROOT/assets/$APP.svg" "$ICON_DIR/$APP.svg"
# Point Exec= at the absolute path so the launcher works even if ~/.local/bin isn't on its PATH.
install -d "$APPS_DIR"
sed "s|^Exec=$APP|Exec=$BIN_DIR/$APP|" "$ROOT/assets/$APP.desktop" > "$APPS_DIR/$APP.desktop"
chmod 644 "$APPS_DIR/$APP.desktop"
refresh_caches

case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *) warn "$BIN_DIR is not on your PATH; add it to run '$APP' from a terminal" ;;
esac

info "Installed. Launch \"BT Audio Hub\" from your app launcher, or run: $APP"
info "Tip: bind '$APP --play-all' to a key to start playing on every connected headset."
