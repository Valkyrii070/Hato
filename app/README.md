# Hato app

The Hato window, built with GTK4 and libadwaita on top of the engine in
`../engine`.

![Main window](screenshots/main-light.png)

## What works

**Reading**

- Three panes: mailboxes, message list, reading pane, in the tinted
  card-and-pill look from the design. Colours follow the system accent and
  light or dark style.
- All Inboxes, Unread, Flagged, Drafts, and one entry per account, with counts.
  Under each account are its other folders: Sent, Archive, Trash and any of
  your own. A folder is brought up to date when you open it.
- Move to Folder in the toolbar moves the open conversation to any folder.
- A large mailbox comes in newest first: the first thousand messages, with a
  Load Older Mail button under the list for the rest.
- Move to Trash on something already in the Trash deletes it for good, after
  asking.
- Conversations: a message and its replies are one row with a count. In the
  reading pane each message of the conversation has a pill to switch to it,
  your own replies included (from the Sent folder).
  Archive and Move to Trash act on the whole conversation. This can be
  switched off in Preferences.
- Formatted (HTML) mail is shown as the sender laid it out. Scripts never
  run. Pictures from the internet stay hidden until you press Show Pictures,
  so senders cannot tell that you opened a message. A link never opens
  inside Hato: you are shown its real address first, then it opens in your
  browser.
- Attachments are listed under the sender and can be saved.
- A large message that sync left for later is downloaded when you open it.
- Search as you type, across all accounts. Narrow it with `from:`, `to:`,
  `subject:`, `is:unread` or `is:flagged`.
- The three-dot menu above the list has Mark All as Read, New, Rename and
  Delete Folder, and Empty Trash or Junk.
- Pictures that are part of a message show without loading anything from
  the internet. The line under the sender shows who it was sent to.
- Narrow windows: the mailboxes slide over, then the list and the message
  take turns with a back button.

![A conversation with your own reply](screenshots/conversation.png)

![A formatted message](screenshots/html-mail.png)

**Writing**

- New Message, Reply, Reply to All and Forward. Replies are addressed, titled
  and quoted for you; a forward takes the original's attachments along.
- Attach files with the paperclip (up to 25 MB in total).
- Addresses are suggested as you type in To and Cc, from people you have
  written to or heard from. Tab or Enter takes the first suggestion.
- A signature per account, set under Preferences, is added to new messages,
  replies and forwards.
- With no connection, Send puts the message in the Outbox, and it goes out
  at the next check. The Outbox appears in the sidebar while something is
  waiting; opening a waiting message takes it back out to change it.
- Closing a message you have changed asks whether to save it as a draft.
  Drafts reopen from the Drafts mailbox, and are copied to the account's
  Drafts folder at the next check, so they show on your phone too.
- Drafts started on another device appear in the Drafts mailbox and open in
  the compose window with their attached files.
- Bcc. Replies go to the Reply-To address when the sender set one.
- Bold, italic and underline for selected text, with the buttons or Ctrl+B,
  I and U. A formatted message is sent with a plain-text version alongside.
- Archive, Move to Trash and Move to Folder show an Undo button for a few
  seconds. Undo works until the next check has carried the change out.

![Reply window](screenshots/reply.png)

**Accounts and signing in**

- Add Account (main menu, or the welcome page): iCloud with an app-specific
  password, or any other IMAP and SMTP provider. The sign-in is checked
  before the account is kept. Connections are always encrypted.
- Google accounts are not signed in to inside Hato. As in Geary, you add the
  account under Online Accounts in GNOME Settings, and Hato lists it under
  "From GNOME Settings". GNOME hands Hato a short-lived token each time it
  connects; Hato never sees the Google password.
- Passwords are kept in the GNOME keyring (Secret Service), never in a file
  of Hato's own. With the keyring switched off in Preferences, Hato asks once
  each time it is opened. A refused password is asked for again.
- Accounts are removed under Preferences. That removes the mail from this
  computer and the password from the keyring, and nothing from the server.

**Checking for mail**

- Check for Mail (the round arrow) sends queued changes and fetches new mail
  in the background.
- New mail arrives the moment the server has it: once an account has signed
  in, Hato keeps a connection waiting on its inbox.
- As a fallback Hato also checks every 10 minutes (changeable, or off),
  using only accounts it can sign in to without asking.
- A desktop notification is sent for new mail when Hato is not the window in
  front.

Marking read, flagging, archiving and deleting change the local store at once
and are queued for the server, so they work offline.

**Added in the audit batches**

- Search Server looks on the mail server for mail older than what has been
  brought in.
- Hato can be the system's handler for `mailto:` links, opening a new
  message filled in from the link.
- Files attached to a draft are kept with it.
- Large messages open immediately by downloading only the text/HTML parts
  first; individual attachments download on demand when clicked.
- Mark as Junk / Not Junk and Mark as Unread / Read toolbar actions with
  Undo support.
- Multi-select conversation mode with Select All and bulk Mark Read/Unread,
  Archive, Junk, and Delete actions backed by a single Undo toast.
- Draft and Outbox bold/italic/underline formatting is preserved locally,
  synced as `multipart/alternative` to the server's Drafts folder, and
  restored when reopened.
- Compose automatically saves edited drafts every 30 seconds, swaps
  account signatures cleanly when changing the From account, and holds
  outgoing mail briefly for Undo Send (configurable in Preferences;
  cancelling reopens the message in Compose).
- Print Message (`Ctrl+P` or the reading pane's More menu) renders a
  headered, CSP-sandboxed copy of either HTML or plain-text mail via the
  system print dialog.
- Stacked collapsible conversation cards in the reading pane with subject
  metadata subtitle, floating pill toolbar clusters, pinned inline
  Quick-Reply bar, and softly padded rounded paper framing for dark-mode
  HTML mail.
- Message list sender avatars, accent-blue selected rows, quick filter
  pills (`All`, `Unread`, `Flagged`, `Files`), per-account color dots, and
  clean HTML preview spacing.
- Borderless Compose header (`To`, collapsible `Cc / Bcc`, `From` with
  account dot, `Subject`), dimmed reply quotes and signatures, and a bottom
  `Attach` / `Format` / `Draft saved` bar.
- Keyboard shortcuts dialog (`Ctrl+?` or Main Menu → Keyboard Shortcuts)
  covering Compose (`Ctrl+N`), Reply (`Ctrl+R`), Reply All
  (`Ctrl+Shift+R`), Forward (`Ctrl+Shift+F`), Archive (`Ctrl+E`), Junk
  (`Ctrl+Shift+J`), Mark Unread (`Ctrl+Shift+U`), Print (`Ctrl+P`), Search
  (`Ctrl+F`), Escape to exit selection mode or clear search, and stepping
  through messages in a conversation (`Alt+Up` / `Alt+Down`).
- After the network comes back or the computer wakes, connections are
  re-made by themselves.
- Accounts can use port 143 with STARTTLS.

## What is not built yet

- More formatting when writing: lists, links, colours, pictures.

## What has and has not been tested

Tested, by running the window on a virtual display and driving it with real
clicks and typing:

- With the sample mail: open, flag, archive, delete, filter, search, light and
  dark, wide and narrow.
- Against the test mail servers built into the engine, on the same computer:
  adding an account through the Add Account screen, a refused password,
  Check for Mail, conversations, a formatted message (script blocked,
  pictures hidden then shown, link asked about), saving an attachment,
  attaching a file, Reply to All, Forward with its attachment, saving and
  reopening and sending a draft, Preferences, and removing an account.
- Also against those servers: the folder list, the Sent folder, a
  conversation with your own reply in it, Move to Folder, opening a large
  message, address suggestions, a signature, sending with the outgoing
  server unreachable and the message going out once it was back, and a new
  message appearing by itself seconds after the server received it.
- A draft placed on the test server as if written on a phone: it was listed,
  opened with its attachment, and sent. Mark All as Read and New Folder were
  run from the menu.
- Archive then Undo brought the message back, and a bold message arrived
  at the test server with both its formatted and plain versions.
- With 1200 extra messages on the test server: the newest thousand came in,
  Load Older Mail brought in the rest, and deleting from the Trash asked
  first.
- With a real GNOME Keyring service running headless: the password was saved,
  used again after closing and reopening Hato without asking, and removed
  with the account.
- With a stand-in for GNOME Online Accounts (`examples/mock_goa.rs`): the
  account was listed, added, synced and sent from with a token, and nothing
  was put in the keyring.

Not tested:

- On a real GNOME desktop, with a touchpad or touchscreen, or with a screen
  reader.
- With a real mail server, so encrypted connections are unproven, and so are
  iCloud's folder names.
- With the real GNOME Online Accounts and a real Google account. The stand-in
  follows GNOME's published interface, but Google's side has not been seen.
- The timed check for mail: it was not left running long enough to see
  one fire. The same goes for instant delivery over hours: reconnecting
  after the server drops the waiting connection is written but unwatched.
- Notifications appearing: there is no notification area on the virtual
  display. The code path runs without error.

## Run it

Needs GTK 4.14, libadwaita 1.5 and WebKitGTK 6 or newer (Ubuntu 24.04 and
later).

    sudo apt install build-essential libgtk-4-dev libadwaita-1-dev libwebkitgtk-6.0-dev
    cd app
    cargo run -- --demo        # made-up sample mail, no account needed
    cargo run                  # your mail

To install it for your user, with its icon among your apps:

    ./install.sh

To try adding an account, syncing and sending without a real account, start
the test servers in another terminal and follow what it prints:

    cd engine && HATO_TEST_IMAP_PORT=14143 HATO_TEST_SMTP_PORT=14025 cargo run --example test_server

Then in Hato choose Add Account, Other, and enter user name `you`, both
servers `127.0.0.1`, and the two ports. Everything stays on your computer.

| Dark | Narrow |
|---|---|
| ![Dark](screenshots/main-dark.png) | ![Narrow list](screenshots/narrow-list.png) ![Narrow message](screenshots/narrow-message.png) |
