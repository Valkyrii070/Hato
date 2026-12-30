# Hato app

The Hato window, built with GTK4 and libadwaita on top of the engine in
`../engine`.

![Main window](screenshots/main-light.png)

## What works

- Three panes: mailboxes, message list, reading pane, in the tinted
  card-and-pill look from the design. Colours follow the system accent and
  light or dark style.
- All Inboxes, Unread, Flagged, and one entry per account, with unread counts.
- Opening a message marks it read. Archive, Move to Trash and Flag work from
  the toolbar; after archive or delete the next message opens.
- Search as you type, across all accounts.
- Narrow windows: the mailboxes slide over, then the list and the message
  take turns with a back button.

These actions change the local store at once and are queued for the server.
The next `hato-cli sync` carries them out.

## What is not built yet

- Syncing and signing in from inside the app. For now the app shows what
  `hato-cli sync` has put in the store.
- Writing and replying (the buttons are there but disabled).
- HTML mail: messages are shown as plain text.
- Conversations as one row, attachments, notifications, preferences, the
  Hato icon.

## What has and has not been tested

- Tested: the window was run on a virtual display with the sample mail and
  driven with real clicks and typing: open, flag, archive, delete, filter,
  search, light and dark, wide and narrow. The screenshots in `screenshots/`
  are from those runs.
- Not tested: on a real GNOME desktop, with real mail, with a touchpad or
  touchscreen, or with a screen reader.

## Run it

Needs GTK 4.14 or newer and libadwaita 1.5 or newer (Ubuntu 24.04 and later).

    sudo apt install build-essential libgtk-4-dev libadwaita-1-dev
    cd app
    cargo run -- --demo        # made-up sample mail, no account needed
    cargo run                  # your mail, from the store the engine keeps

| Dark | Narrow |
|---|---|
| ![Dark](screenshots/main-dark.png) | ![Narrow list](screenshots/narrow-list.png) ![Narrow message](screenshots/narrow-message.png) |
