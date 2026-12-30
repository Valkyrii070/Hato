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
sed "s|^Exec=hato|Exec=$HOME/.local/bin/hato|" data/io.github.valkyrii070.Hato.desktop \
  > /tmp/io.github.valkyrii070.Hato.desktop
install -Dm644 /tmp/io.github.valkyrii070.Hato.desktop \
  "$HOME/.local/share/applications/io.github.valkyrii070.Hato.desktop"
rm -f /tmp/io.github.valkyrii070.Hato.desktop
gtk-update-icon-cache -q "$HOME/.local/share/icons/hicolor" 2>/dev/null || true
update-desktop-database -q "$HOME/.local/share/applications" 2>/dev/null || true
echo "Hato is installed. Look for it among your apps."
