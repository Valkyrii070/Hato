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

- Check for Mail (the round arrow above the list) sends queued changes and
  fetches new mail, in the background, for the accounts in view.
- New Message and Reply open a compose window. Replies are addressed,
  titled and quoted for you, and are threaded with the original.
- The first time an account needs its password, Hato asks for it. It is kept
  in memory until Hato closes and is never written to disk. A refused
  password is forgotten so you are asked again.

![Reply window](screenshots/reply.png)

## What is not built yet

- Adding an account from inside the app: for now use `hato-cli add` and
  `hato-cli smtp` once (see `../engine/README.md`).
- Saving the password in the GNOME keyring, and Google accounts through
  GNOME Settings.
- Drafts, attachments, Reply All and Forward.
- HTML mail: messages are shown as plain text.
- Conversations as one row, notifications, preferences, the Hato icon.

## What has and has not been tested

- Tested: the window was run on a virtual display and driven with real
  clicks and typing. With the sample mail: open, flag, archive, delete,
  filter, search, light and dark, wide and narrow. Against the test mail
  servers built into the engine, on the same computer: sign in, a refused
  password, Check for Mail, a reply and its delivery to the test server.
- Not tested: on a real GNOME desktop, with a real mail server (so no
  encrypted connection yet), with a touchpad or touchscreen, or with a
  screen reader.

## Run it

Needs GTK 4.14 or newer and libadwaita 1.5 or newer (Ubuntu 24.04 and later).

    sudo apt install build-essential libgtk-4-dev libadwaita-1-dev
    cd app
    cargo run -- --demo        # made-up sample mail, no account needed
    cargo run                  # your mail, from the store the engine keeps

To try signing in, syncing and sending without a real account, start the
test servers in another terminal and follow what it prints:

    cd engine && cargo run --example test_server

| Dark | Narrow |
|---|---|
| ![Dark](screenshots/main-dark.png) | ![Narrow list](screenshots/narrow-list.png) ![Narrow message](screenshots/narrow-message.png) |
