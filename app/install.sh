#!/usr/bin/env bash
# Builds Hato and installs it for this user only (no sudo), so it shows up
# among your apps with its icon. Run it again to update. To remove:
#   rm ~/.local/bin/hato ~/.local/share/applications/io.github.valkyrii070.Hato.desktop \
#      ~/.local/share/icons/hicolor/scalable/apps/io.github.valkyrii070.Hato.svg
set -euo pipefail
cd "$(dirname "$0")"
cargo build --release
install -Dm755 target/release/hato "$HOME/.local/bin/hato"
install -Dm644 data/io.github.valkyrii070.Hato.svg \
  "$HOME/.local/share/icons/hicolor/scalable/apps/io.github.valkyrii070.Hato.svg"

tmp_desktop="$(mktemp "${TMPDIR:-/tmp}/io.github.valkyrii070.Hato.desktop.XXXXXX")"
trap 'rm -f "$tmp_desktop"' EXIT

# Escape backslashes and quotes for the desktop entry Exec= line.
exec_path="$HOME/.local/bin/hato"
escaped_exec="${exec_path//\\/\\\\}"
escaped_exec="${escaped_exec//\"/\\\"}"
awk -v exec_val="\"$escaped_exec\"" '
  /^Exec=hato([[:space:]]|$)/ {
    sub(/^Exec=hato/, "Exec=" exec_val)
  }
  { print }
' data/io.github.valkyrii070.Hato.desktop > "$tmp_desktop"

install -Dm644 "$tmp_desktop" \
  "$HOME/.local/share/applications/io.github.valkyrii070.Hato.desktop"
gtk-update-icon-cache -q "$HOME/.local/share/icons/hicolor" 2>/dev/null || true
update-desktop-database -q "$HOME/.local/share/applications" 2>/dev/null || true
echo "Hato is installed. Look for it among your apps."
