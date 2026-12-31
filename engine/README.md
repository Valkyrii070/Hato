# Hato engine

The mail engine for Hato, written in Rust.

It signs in over IMAP, copies the inbox into a local SQLite file, and keeps
that copy in step with the server. Reading always uses the local copy, so mail
stays readable offline.

## What works

Stage 1, reading:

- First sync copies the inbox (sender, subject, date, read and flagged state).
- Later syncs pick up new mail, deletions and read/flag changes made elsewhere.
- Message text is downloaded during sync, so mail can be read and searched
  offline. Messages over 512 KB are downloaded when first opened instead.
- Opening a message does not mark it read on the server.
- If the server resets the mailbox, the local copy is rebuilt.

Stage 2, acting on mail:

- Mark read or unread, flag or unflag.
- Archive: moves the message to the account's Archive folder.
- Delete: moves the message to Trash. Nothing is erased for good.
- Archive and delete also work on older servers that cannot move messages
  in one step.
- Send a new plain-text message or a reply. Replies are linked to the
  original so mail apps show them in the same thread.
- A copy of each sent message is saved in the Sent folder, marked read.

Stage 3 so far, browsing:

- All Inboxes: every account's inbox merged into one list by date.
- Conversations: replies are grouped with the message they answer.
- Search: by words in the subject, sender or message text, across all
  accounts. Results appear for an unfinished last word, for search-as-you-type.
- A store created by an earlier version is upgraded in place when opened.

Working offline:

- Mark read, flag, archive and delete can be done with no connection. The
  local copy changes at once and the server catches up at the next sync.
- If the server refuses one of those actions, it is undone locally and the
  rest still go through.
- If the connection fails, the queue is kept for the next sync.
- If the server has reset the mailbox in the meantime, queued actions are
  dropped, so they can never land on the wrong message.

Stage 4, writing mail and accounts:

- Files can be attached to outgoing mail, and the attachments of received
  mail can be listed and read. File names from mail are cleaned so they can
  never point outside the folder they are saved in.
- Reply to All (everyone once, without yourself) and Forward.
- Drafts are kept in the local store and synced with the server's Drafts
  folder (see Stage 7 below). Attached files are kept with a draft.
- Accounts can sign in with a short-lived OAuth2 access token (XOAUTH2)
  for IMAP and SMTP, which is how Google accounts work. The engine is handed
  the token; it does not fetch one itself.
- An account and its mail can be removed from this computer without touching
  the server.

Stage 5, beyond the inbox:

- Every folder on the server is listed with what it is for (Sent, Archive,
  Trash, Junk, Drafts), by the role the server reports or the usual names.
  Any folder can be synced, read, flagged and searched like the inbox.
- The Sent folder is kept in step along with the inbox, so your own replies
  appear in conversations.
- Mail can be moved between any two folders, offline too. A refused move is
  undone.
- Outbox: a message written with no connection is kept, attachments
  included, and sent at the next chance. A message the server refuses stays
  in the outbox with the reason.
- Instant delivery: `wait_for_change` waits on the server (IMAP IDLE) and
  returns the moment the inbox changes.
- A signature per account, and address suggestions drawn from mail received
  and sent, with people you have written to first.

Stage 6, hardening for real servers:

- Time limits: connecting and signing in get a minute, a whole operation ten
  (changeable with `set_time_limit`). A server that stops answering gives a
  connection error and leaves the local copy as it was, and no longer hangs.
- Large folders: the first sync of a folder brings in its newest 1000
  messages; `load_older` fetches more on request. Ordinary syncs keep to the
  loaded part, so a 30,000-message inbox costs the same as a small one.
- Conversations hold together better. A reply written here names the whole
  history (`Outgoing::in_conversation`), a reply whose history was cut short
  is followed through its parent, and a reply that arrives before the
  message it answers joins it when that message turns up.
- Deleting a message that is already in the Trash removes it for good, and
  `queue_empty` empties the Trash or Junk folder. `queue_all_seen` marks a
  whole folder read.
- Folders can be created, renamed and deleted. The folders a mail service
  needs (Inbox, Sent, Trash and so on) are protected.
- Folder names outside plain ASCII are read and written in the server's
  spelling (modified UTF-7), and shown readable (`Folder::display`).

Stage 7, closing the gap with established mail programs:

- Drafts on the server. Drafts are saved locally first; each sync uploads
  the changed ones to the account's Drafts folder as one copy each, and
  removes copies of drafts that were sent or discarded. Drafts started on
  another device are listed (`server_drafts`) and can be opened and
  finished here (`draft_from_message`). An original from another device is
  only removed once the message is sent, because the copy made here does
  not carry attached files.
- Unread and total counts for folders that have never been opened, asked
  of the server at each sync without downloading the folder.
- Bcc. Replies honour Reply-To. Gmail accounts do not get a second copy of
  sent mail (Gmail files its own); this can be set per account.
- Pictures that travel inside a message are put in place for display
  (`html_with_inline_images`), with nothing fetched.
- Search can be narrowed with `from:`, `to:`, `subject:`, `is:unread`,
  `is:read` and `is:flagged`.

Stage 8:

- Undo. Every queued action returns a ticket; `undo` takes the named
  actions back until the server has carried them out. Archived, deleted and
  moved messages come back whole, text and search included.
- A sync that finds nothing changed reads nothing. Where the server keeps a
  change counter (CONDSTORE, as iCloud and Gmail do), an unchanged counter
  skips the whole comparison. Servers without one are compared in full.
- Message text an earlier sync had no room for is caught up on by the next
  ones, 200 at a time, newest first.
- Formatted mail: set `Outgoing::html` and the message is sent with both
  the formatted and the plain text.

Stage 9, the audit batches:

- Signed-in connections are reused. A small pool keeps up to two per
  account for two minutes, checks one is alive before using it, and signs
  out of those it lets go. Pooled connections are dropped on a refused
  sign-in, when an account is removed, and after a network change.
- IMAP on port 143 with STARTTLS. The connection is refused if the server
  will not switch to encryption, and anything received before the switch
  is discarded.
- Only what changed is asked for where the server can say: CONDSTORE
  (`CHANGEDSINCE`) for flag changes, QRESYNC (`VANISHED`) for removals,
  and `LIST-STATUS` to fetch all unopened folder counts in one round-trip.
- `COMPRESS=DEFLATE` stream compression is negotiated when advertised,
  falling back cleanly to an uncompressed connection if the server refuses
  the compression handshake.
- Server search (`search_server`) finds mail older than what has been
  brought in. A server that refuses non-English search text is reported
  plainly instead of looking like "nothing found", and draft clean-up
  verifies search acceptance before forgetting a remote draft copy.
- Attached files and rich-text HTML bodies (`Draft::html`) are kept with
  drafts locally and uploaded to the server's Drafts folder as
  `multipart/alternative` (or `multipart/mixed` when files are attached).
  Large messages are fetched in parts on demand via `BODYSTRUCTURE` and
  `fetch_attachment_in`.
- `Action::Junk` / `imap::junk` moves mail to the account's Junk folder
  with offline queueing and Undo support.
- Waiting for new mail can be cancelled at once.

The engine never writes a password or token to disk.

## What has and has not been tested

- Tested: all of the above, against small IMAP and SMTP servers built into
  the tests (`cargo test`). They run on this computer only and use a
  made-up password.
- Not tested yet: anything against a real server such as iCloud. That covers
  the encrypted (TLS) connections for both reading and sending, and how a real
  server names its Archive, Trash and Sent folders. The first real sign-in is
  the test.
- Conversations follow the reply headers mail apps add. A reply written by
  an app that leaves those headers out shows as its own conversation.

## Try it

On Ubuntu, Debian or WSL:

    sudo apt install build-essential        # once, for the C compiler
    curl https://sh.rustup.rs -sSf | sh      # once, if Rust is not installed
    git clone https://github.com/Valkyrii070/Hato.git
    cd Hato/engine
    cargo test
    cargo build --release

Or run `bash engine/try.sh` from the repo, which does all of this and then
offers the iCloud step.

## Try it with iCloud

1. Create an app-specific password at account.apple.com (Sign-In and Security).
2. Add the account, with your full iCloud Mail address as the user name.
   Sending needs the full address, so use it from the start.

       ./target/release/hato-cli add icloud imap.mail.me.com you@icloud.com

3. Sync. Type the app-specific password when asked; nothing is shown as you type.

       ./target/release/hato-cli sync icloud
       ./target/release/hato-cli list icloud
       ./target/release/hato-cli show icloud <number from the list>
       ./target/release/hato-cli show icloud <number> --offline

The local store is `~/.local/share/hato/hato.db`. Delete that file to start over.

To browse:

    ./target/release/hato-cli inbox                 # all accounts in one list
    ./target/release/hato-cli threads               # grouped into conversations
    ./target/release/hato-cli search cabin weekend

To act on mail and send:

    ./target/release/hato-cli read icloud <number>
    ./target/release/hato-cli flag icloud <number>
    ./target/release/hato-cli archive icloud <number>
    ./target/release/hato-cli delete icloud <number>
    ./target/release/hato-cli archive icloud <number> --later   # offline; sent at next sync

    ./target/release/hato-cli smtp icloud smtp.mail.me.com you@icloud.com --display "Your Name"
    echo "Thanks, see you then." | ./target/release/hato-cli reply icloud <number>
    echo "Hello" | ./target/release/hato-cli send icloud someone@example.com --subject "Hi"

Each of these asks for the app-specific password again; storing it in the
GNOME keyring comes with the app.

## Layout

- `src/store.rs`: the local SQLite store.
- `src/imap.rs`: sign-in, sync, body download, flags, archive and delete.
- `src/send.rs`: sending over SMTP and saving the copy in Sent.
- `src/parts.rs`: the recipients and attachments of a downloaded message.
- `examples/test_server.rs`: runs the test servers by hand, with sample mail
  that includes a conversation, a formatted message and an attachment. Set
  `HATO_TEST_IMAP_PORT` and `HATO_TEST_SMTP_PORT` for fixed ports.
- `src/bin/hato.rs`: the command-line test tool, built as `hato-cli`.
- `tests/common/`: the built-in IMAP and SMTP test servers.
- `tests/sync.rs`, `tests/actions.rs`, `tests/library.rs`, `tests/offline.rs`,
  `tests/folders.rs`, `tests/hardening.rs`, `tests/stall.rs`, `tests/drafts.rs`, `tests/parity.rs`, `tests/undo.rs`, `tests/audit_regressions.rs`,
  `tests/compose.rs`: end-to-end tests.

## Next

A first run against a real mail server: everything above has only met the
built-in test servers.
