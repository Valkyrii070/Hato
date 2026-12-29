# Hato engine

The mail engine for Hato, written in Rust. This is stage 1: a read-only inbox.

It signs in over IMAP, copies the inbox into a local SQLite file, and keeps
that copy in step with the server. Reading always uses the local copy, so mail
stays readable offline.

## What works

- First sync copies the inbox (sender, subject, date, read and flagged state).
- Later syncs pick up new mail, deletions and read/flag changes made elsewhere.
- A message body is downloaded on first open, then kept for offline reading.
- Opening a message does not mark it read on the server.
- If the server resets the mailbox, the local copy is rebuilt.
- Passwords are asked for in the terminal and never written to disk.

## What has and has not been tested

- Tested: all of the above, against a small IMAP server built into the tests
  (`cargo test`). It runs on this computer only and uses a made-up password.
- Not tested yet: the encrypted (TLS) connection to a real server such as
  iCloud. The code is there; the first real sign-in is the test.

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
2. Add the account. Apple's pages disagree on the user name: try the part
   before the @ first, and the full address if that is refused.

       ./target/release/hato add icloud imap.mail.me.com yourname

3. Sync. Type the app-specific password when asked; nothing is shown as you type.

       ./target/release/hato sync icloud
       ./target/release/hato list icloud
       ./target/release/hato show icloud <number from the list>
       ./target/release/hato show icloud <number> --offline

The local store is `~/.local/share/hato/hato.db`. Delete that file to start over.

## Layout

- `src/store.rs`: the local SQLite store.
- `src/imap.rs`: sign-in, sync and body download.
- `src/bin/hato.rs`: the command-line test tool.
- `tests/sync.rs`: end-to-end tests with a built-in test server.

## Next

Stage 2: mark read, flag, archive, delete, and sending mail.
