# Hato
Mail Client for Gnome

Hato is a mail client for the GNOME desktop, built with GTK4 and libadwaita on
its own Rust mail engine.

## Status

- `engine/`: the mail engine. It syncs inboxes to a local store, reads and
  searches offline, groups mail into conversations, and can mark read, flag,
  archive, delete and send. All of it is tested against built-in test servers,
  not yet against a real mail server. See `engine/README.md`.
- `app/`: the GTK4 and libadwaita app. It reads mail as conversations, shows
  formatted mail safely, saves and sends attachments, writes, replies,
  forwards and keeps drafts, adds iCloud and other accounts, uses Google
  accounts from GNOME Settings, keeps passwords in the keyring, checks for
  mail by itself, gets new mail the moment it arrives, browses every folder,
  moves mail, sends from an outbox when offline, suggests addresses, adds
  signatures and notifies. Tested against the built-in test servers, not
  yet on a real GNOME desktop or with a real account. Try it with
  `cargo run -- --demo`. See `app/README.md`.

![Hato main window](app/screenshots/main-light.png)

## Licence

GPL-3.0-or-later. See `LICENSE`.
