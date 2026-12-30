# Hato
Mail Client for Gnome

Hato is a mail client for the GNOME desktop, built with GTK4 and libadwaita on
its own Rust mail engine.

## Status

- `engine/`: the mail engine. It syncs inboxes to a local store, reads and
  searches offline, groups mail into conversations, and can mark read, flag,
  archive, delete and send. All of it is tested against built-in test servers,
  not yet against a real mail server. See `engine/README.md`.
- `app/`: the GTK4 and libadwaita window. It browses, searches and triages
  mail, checks for new mail, and writes and replies. Adding an account from
  inside the app and saving passwords in the keyring are not built yet. Try
  it with `cargo run -- --demo`. See `app/README.md`.

![Hato main window](app/screenshots/main-light.png)

## Licence

GPL-3.0-or-later. See `LICENSE`.
