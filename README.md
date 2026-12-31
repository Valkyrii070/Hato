# Hato

Fast, native mail for GNOME, built with GTK4, libadwaita, and a dedicated Rust IMAP/SMTP engine.

![Hato main window](app/screenshots/main-light.png)

## Highlights

- **GNOME Online Accounts–first sign-in:** Connect Google/Gmail, Microsoft/Outlook, iCloud, Fastmail, Yahoo, or any IMAP/SMTP account configured in **GNOME Settings → Online Accounts** (`OAuth2Based` and `PasswordBased`) without storing passwords inside Hato. Direct sign-in presets (iCloud, Fastmail, Yahoo Mail, Proton Mail Bridge, Other IMAP) use the GNOME Keyring.
- **Modern Rust IMAP/SMTP engine (`engine/`):** IMAP IDLE instant delivery, `CONDSTORE`, `QRESYNC`/`VANISHED`, `LIST-STATUS`, `COMPRESS=DEFLATE`, `STARTTLS`, session pooling, lazy `BODYSTRUCTURE` attachment downloads, Gmail `X-GM-RAW` server search, SQLite + FTS5 offline search, and an offline Outbox with Undo Send and Send Later.
- **Apple Mail clarity on GNOME (`app/`):**
  - Unified **All Inboxes**, **VIPs**, **Flagged**, **Remind Me**, **Today**, and **Unread** smart mailboxes
  - Stacked collapsible conversation cards with inline Quick-Reply
  - Per-account **From Aliases & Reply-To** (iCloud aliases / Hide My Email, Gmail "Send mail as")
  - Rich Compose with Bold/Italic/Underline, hyperlinks (`Ctrl+K`), bulleted lists (`Ctrl+Shift+L`), drag-and-drop files, clipboard image paste (`Ctrl+V`), and **Send later**
  - Inline **Calendar Invitation** cards (RFC 5545 / RFC 6047 RSVP)
  - Privacy-first reading pane with per-sender **Always for Sender** remote-image trust, one-click **List-Unsubscribe** (RFC 2369 / RFC 8058), **Save All Attachments**, **View Message Source**, printing, and power shortcuts (`J`/`K`, `S`, `A`, `Delete`, `R`, `F`)
  - OS `mailto:` URI handler (`hato "mailto:..."`)

## Running Locally

Try the built-in sample mailbox with no account required:

```bash
cd app && cargo run -- --demo
```

Run with your real accounts:

```bash
cd app && cargo run --release
```

Run the test suites:

```bash
cd engine && cargo test --all-targets
cd app && cargo test --all-targets
```

## Flatpak Build

A GNOME 48 Flatpak manifest is included at [`io.github.valkyrii070.Hato.json`](io.github.valkyrii070.Hato.json) along with desktop and AppStream metadata in `app/data/`:

```bash
flatpak-builder --user --install --force-clean build-dir io.github.valkyrii070.Hato.json
flatpak run io.github.valkyrii070.Hato
```

See [`docs/LIVE_TESTING_CHECKLIST.md`](docs/LIVE_TESTING_CHECKLIST.md) for a live iCloud & Gmail verification checklist.

## License

GPL-3.0-or-later. See [`LICENSE`](LICENSE).
