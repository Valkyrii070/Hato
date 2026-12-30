#!/usr/bin/env bash
# Builds and tests the Hato engine (Linux or WSL), then tries it against iCloud.
# Run from the repo:   bash engine/try.sh
#
# It writes build and test results to wsl-log.txt next to this script.
# Your password, user name and mail are never written to that file.
set -u
set -o pipefail
SRC="$(cd "$(dirname "$0")" && pwd)"
LOG="$SRC/wsl-log.txt"
WORK="$HOME/hato-build"
: > "$LOG"
say() { echo "$@" | tee -a "$LOG"; }

say "== Hato engine try-out: $(date -u +%Y-%m-%dT%H:%MZ) =="
say "system: $(uname -r)"

if ! command -v cargo >/dev/null 2>&1; then
  [ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
fi
if ! command -v cargo >/dev/null 2>&1; then
  say "MISSING: Rust is not installed."
  echo "Install it with:  curl https://sh.rustup.rs -sSf | sh"
  echo "Then open a new terminal and run this script again."
  exit 1
fi
if ! command -v cc >/dev/null 2>&1; then
  say "MISSING: no C compiler."
  echo "Install it with:  sudo apt install build-essential"
  exit 1
fi
say "rust: $(rustc --version)"

# Build in the home folder; under WSL, building on /mnt/c is very slow.
mkdir -p "$WORK"
cp -r "$SRC/Cargo.toml" "$SRC/Cargo.lock" "$SRC/src" "$SRC/tests" "$WORK/"
cd "$WORK" || exit 1

say "== cargo test =="
cargo test 2>&1 | tee -a "$LOG" | grep -E "^test |^error|FAILED"
if [ "${PIPESTATUS[0]}" -ne 0 ]; then
  say "RESULT: tests did not all pass. Stopping here."
  exit 1
fi
say "RESULT: tests passed"

say "== cargo build --release =="
if ! cargo build --release >>"$LOG" 2>&1; then
  say "RESULT: release build failed"
  exit 1
fi
say "RESULT: build ok"
HATO="$WORK/target/release/hato-cli"

echo
echo "The engine works on this computer. Next: try it with iCloud."
echo "You need an app-specific password from account.apple.com."
read -r -p "Continue with iCloud now? [y/N] " go
case "$go" in y|Y|yes) ;; *) say "iCloud step skipped"; exit 0;; esac

if ! "$HATO" accounts | grep -q "^icloud "; then
  read -r -p "Your full iCloud Mail address: " user
  "$HATO" add icloud imap.mail.me.com "$user" >/dev/null || { say "RESULT: could not add the account"; exit 1; }
fi

say "== sync =="
# The engine asks for the password itself; it is not echoed or logged.
if "$HATO" sync icloud 2> >(tee -a "$LOG" >&2) | tee -a "$LOG"; then
  say "RESULT: sync ok"
  echo
  "$HATO" list icloud --limit 10
  echo
  echo "Open one with:  $HATO show icloud <number>"
  echo "Other commands (read, flag, archive, delete, reply, send): see engine/README.md"
else
  say "RESULT: sync failed (the line above says why)"
  echo "If the sign-in was refused, check the app-specific password, or start over with:"
  echo "  rm ~/.local/share/hato/hato.db && bash $0"
fi
