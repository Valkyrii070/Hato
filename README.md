# Hato
Mail Client for Gnome

Hato is a mail client for the GNOME desktop, built with GTK4 and libadwaita on
its own Rust mail engine.

## Status

- `engine/`: the mail engine. Stage 1 (an inbox that syncs to a local store
  and reads offline) and stage 2 (mark read, flag, archive, delete, send) are
  written and tested against built-in test servers, not yet against a real
  mail server. See `engine/README.md`.
- The GTK app is not started yet.

## Licence

GPL-3.0-or-later. See `LICENSE`.
