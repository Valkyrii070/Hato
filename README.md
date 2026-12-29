# Hato
Mail Client for Gnome

Hato is a mail client for the GNOME desktop, built with GTK4 and libadwaita on
its own Rust mail engine.

## Status

- `engine/`: the mail engine. It syncs inboxes to a local store, reads and
  searches offline, groups mail into conversations, and can mark read, flag,
  archive, delete and send. All of it is tested against built-in test servers,
  not yet against a real mail server. See `engine/README.md`.
- The GTK app is not started yet.

## Licence

GPL-3.0-or-later. See `LICENSE`.
