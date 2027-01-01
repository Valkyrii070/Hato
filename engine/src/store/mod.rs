//! The local store: one SQLite file holding accounts and their mail.

use crate::error::Result;
use rusqlite::{params, Connection};
use std::path::Path;

mod accounts;
mod actions;
mod compose;
#[cfg(feature = "demo")]
mod demo;
mod drafts_outbox;
mod messages;

/// How the connection to the server is protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security {
    /// TLS from the first byte (usually port 993).
    Tls,
    /// Starts unencrypted and upgrades to TLS before signing in (usually port 143).
    StartTls,
    /// No encryption. Accepted only for a server on this computer, for tests.
    PlainLocalOnly,
}

/// How the connection to the outgoing (SMTP) server is protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmtpSecurity {
    /// Starts unencrypted and upgrades before signing in (usually port 587).
    StartTls,
    /// TLS from the first byte (usually port 465).
    Tls,
    /// No encryption. Accepted only for a server on this computer, for tests.
    PlainLocalOnly,
}

/// Where and as whom this account sends mail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Smtp {
    pub host: String,
    pub port: u16,
    pub security: SmtpSecurity,
    pub from_addr: String,
    pub from_name: String,
}

#[derive(Debug, Clone)]
pub struct Account {
    pub id: i64,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub security: Security,
    /// Sending settings, once they have been set.
    pub smtp: Option<Smtp>,
    /// True when the account signs in with a short-lived OAuth2 access token
    /// (as Google and Microsoft accounts do) and not with a password.
    pub oauth: bool,
    /// True when credentials are supplied by GNOME Online Accounts (either
    /// OAuth2 tokens or GOA-managed IMAP/SMTP passwords), so Hato never stores
    /// or prompts for a password itself.
    pub goa: bool,
    /// Text added to the end of new messages. Empty for none.
    pub signature: String,
    /// Whether a copy of sent mail is put in the Sent folder. Off for
    /// Gmail, which files its own copy, so there would be two.
    pub save_sent: bool,
}

/// What a folder is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Inbox,
    Drafts,
    Sent,
    Archive,
    Junk,
    Trash,
    Other,
}

impl Role {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Role::Inbox => "inbox",
            Role::Drafts => "drafts",
            Role::Sent => "sent",
            Role::Archive => "archive",
            Role::Junk => "junk",
            Role::Trash => "trash",
            Role::Other => "other",
        }
    }
    fn parse(s: Option<&str>) -> Role {
        match s {
            Some("inbox") => Role::Inbox,
            Some("drafts") => Role::Drafts,
            Some("sent") => Role::Sent,
            Some("archive") => Role::Archive,
            Some("junk") => Role::Junk,
            Some("trash") => Role::Trash,
            _ => Role::Other,
        }
    }
    fn rank(self) -> u8 {
        match self {
            Role::Inbox => 0,
            Role::Drafts => 1,
            Role::Sent => 2,
            Role::Archive => 3,
            Role::Junk => 4,
            Role::Trash => 5,
            Role::Other => 6,
        }
    }
}

/// A folder on the server, as last seen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// The folder's name as the server spells it, for example "Sent Messages".
    /// This is the name to pass back to the engine.
    pub name: String,
    /// The name made readable, for showing: "Entwürfe" for "Entw&APw-rfe".
    pub display: String,
    pub role: Role,
    /// Messages in the local copy. 0 until the folder has been synced.
    pub total: u32,
    pub unread: u32,
    /// When it was last brought in step with the server, if ever.
    pub last_sync: Option<i64>,
    /// True when only the newer part of the folder has been brought in and
    /// `load_older` can fetch more.
    pub partial: bool,
}

/// Someone mail has been exchanged with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contact {
    pub name: String,
    pub address: String,
}

/// A pinned VIP sender whose mail is highlighted and surfaced in the VIPs mailbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vip {
    pub address: String,
    pub name: String,
}

/// An alternate From identity (e.g. iCloud alias / Hide My Email, or Gmail "Send mail as").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alias {
    pub account: String,
    pub address: String,
    pub name: String,
    pub reply_to: String,
}

/// A message waiting in the outbox to be sent.
#[derive(Debug, Clone)]
pub struct OutboxItem {
    pub id: i64,
    pub account: String,
    pub message: crate::send::Outgoing,
    pub created: i64,
    /// Optional scheduled Unix time for Send Later (`None` = send immediately).
    pub send_at: Option<i64>,
    /// A delivery hold, refusal, or request to verify an interrupted send.
    pub error: Option<String>,
}

/// A blocked sender needs review, unlike an item waiting for its schedule.
pub(crate) enum OutboxClaim {
    Ready(Box<OutboxItem>),
    Waiting,
    SenderChanged,
}

/// A change queued for the server, with the folder it applies to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pending {
    Act(Action),
    Move { uid: u32, to: String },
}

/// A message being written, kept on this computer until it is sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Draft {
    /// Explicit sender to restore when reopening, including aliases.
    pub from_addr: Option<String>,
    /// 0 for a draft that has not been saved yet.
    pub id: i64,
    /// Local edit generation, including attachment-only changes. Starts at
    /// zero on insert and advances by one on each successful update.
    pub revision: i64,
    pub account: String,
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub body: String,
    /// Optional HTML version when the draft carries formatting (bold, italic, underline).
    pub html: Option<String>,
    pub in_reply_to: Option<String>,
    /// The Message-IDs of the conversation being replied in, oldest first.
    pub references: Vec<String>,
    pub updated: i64,
    /// The Message-ID of the copy the engine keeps in the server's Drafts
    /// folder. Managed by the engine.
    pub remote_id: Option<String>,
    /// For a draft that was started on another device: the Message-ID of
    /// that original, which is removed from the server once this is sent.
    pub origin_id: Option<String>,
}

#[derive(PartialEq, Eq, Debug, Clone)]
pub struct MessageSummary {
    pub uid: u32,
    pub subject: String,
    pub from_name: String,
    pub from_addr: String,
    /// Seconds since 1970, from the Date header (or the server's arrival time).
    pub date: i64,
    pub seen: bool,
    pub flagged: bool,
    pub size: u32,
    pub has_body: bool,
    pub message_id: Option<String>,
    /// The name of the account this message belongs to.
    pub account: String,
    /// Messages that share this key belong to one conversation.
    pub thread_key: String,
    /// The first words of the message text, once it has been downloaded.
    pub preview: String,
    /// The folder this copy is in, for example "INBOX".
    pub folder: String,
    /// The addresses it was sent to, separated by commas.
    pub to: String,
    /// True once the downloaded message is known to carry file attachments.
    pub has_attachments: bool,
}

/// A group of messages that reply to one another, as one row in the list.
#[derive(Debug, Clone)]
pub struct Conversation {
    pub account: String,
    pub thread_key: String,
    /// The subject of the newest message.
    pub subject: String,
    /// Everyone who wrote in it, newest writer last.
    pub participants: Vec<String>,
    pub count: u32,
    pub unread: u32,
    pub latest_date: i64,
    pub flagged: bool,
}

#[derive(Debug, Clone)]
pub struct MessageBody {
    pub text: String,
    pub html: Option<String>,
    pub raw: Vec<u8>,
}

/// Metadata for an attachment discovered via IMAP BODYSTRUCTURE without
/// downloading the full message body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAttachment {
    /// IMAP MIME section number, e.g. `"2"` or `"1.2"`.
    pub section: String,
    pub name: String,
    pub mime: String,
    /// Approximate encoded byte size reported by the server, or decoded byte
    /// size once cached locally.
    pub size: u32,
    /// MIME transfer encoding (`"base64"`, `"quoted-printable"`, `"7bit"`, etc.).
    pub encoding: String,
}

/// Something to do to a message. It can be queued while offline and is
/// carried out on the server at the next sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    SetSeen { uid: u32, seen: bool },
    SetFlagged { uid: u32, flagged: bool },
    /// Move to the account's Archive folder.
    Archive { uid: u32 },
    /// Move to the account's Junk / Spam folder.
    Junk { uid: u32 },
    /// Move to the account's Trash folder.
    Delete { uid: u32 },
}

pub struct Store {
    conn: Connection,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS account (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  host TEXT NOT NULL,
  port INTEGER NOT NULL,
  username TEXT NOT NULL,
  security TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS account_sequence (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  last_id INTEGER NOT NULL
);
INSERT OR IGNORE INTO account_sequence(singleton,last_id) SELECT 1,COALESCE(MAX(id),0) FROM account;
CREATE TABLE IF NOT EXISTS mailbox (
  id INTEGER PRIMARY KEY,
  account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  uid_validity INTEGER,
  last_sync INTEGER,
  UNIQUE(account_id, name)
);
CREATE TABLE IF NOT EXISTS mailbox_sequence (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  last_id INTEGER NOT NULL
);
INSERT OR IGNORE INTO mailbox_sequence(singleton,last_id) SELECT 1,COALESCE(MAX(id),0) FROM mailbox;
CREATE TABLE IF NOT EXISTS message (
  mailbox_id INTEGER NOT NULL REFERENCES mailbox(id) ON DELETE CASCADE,
  uid INTEGER NOT NULL,
  subject TEXT NOT NULL,
  from_name TEXT NOT NULL,
  from_addr TEXT NOT NULL,
  date INTEGER NOT NULL,
  seen INTEGER NOT NULL,
  flagged INTEGER NOT NULL,
  size INTEGER NOT NULL,
  message_id TEXT,
  thread_key TEXT,
  body_text TEXT,
  body_html TEXT,
  raw BLOB,
  PRIMARY KEY (mailbox_id, uid)
);
CREATE INDEX IF NOT EXISTS message_by_date ON message(mailbox_id, date DESC);
CREATE TABLE IF NOT EXISTS message_part (
  mailbox_id INTEGER NOT NULL REFERENCES mailbox(id) ON DELETE CASCADE,
  uid INTEGER NOT NULL,
  section TEXT NOT NULL,
  name TEXT NOT NULL,
  mime TEXT NOT NULL,
  size INTEGER NOT NULL,
  encoding TEXT NOT NULL,
  data BLOB,
  PRIMARY KEY (mailbox_id, uid, section)
);
CREATE TABLE IF NOT EXISTS pending (
  id INTEGER PRIMARY KEY,
  account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  uid INTEGER NOT NULL,
  value INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS draft (
  id INTEGER PRIMARY KEY,
  account TEXT NOT NULL,
  recipients TEXT NOT NULL,
  cc TEXT NOT NULL,
  subject TEXT NOT NULL,
  body TEXT NOT NULL,
  in_reply_to TEXT,
  updated INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS draft_sequence (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  last_id INTEGER NOT NULL
);
INSERT OR IGNORE INTO draft_sequence(singleton,last_id) SELECT 1,COALESCE(MAX(id),0) FROM draft;
CREATE TABLE IF NOT EXISTS draft_file (
  draft_id INTEGER NOT NULL REFERENCES draft(id) ON DELETE CASCADE,
  position INTEGER NOT NULL,
  name TEXT NOT NULL,
  mime TEXT NOT NULL,
  data BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS outbox (
  id INTEGER PRIMARY KEY,
  account TEXT NOT NULL,
  recipients TEXT NOT NULL,
  cc TEXT NOT NULL,
  subject TEXT NOT NULL,
  body TEXT NOT NULL,
  in_reply_to TEXT,
  created INTEGER NOT NULL,
  error TEXT
);
CREATE TABLE IF NOT EXISTS outbox_sequence (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  last_id INTEGER NOT NULL
);
INSERT OR IGNORE INTO outbox_sequence(singleton,last_id) SELECT 1,COALESCE(MAX(id),0) FROM outbox;
CREATE TABLE IF NOT EXISTS outbox_file (
  outbox_id INTEGER NOT NULL REFERENCES outbox(id) ON DELETE CASCADE,
  position INTEGER NOT NULL,
  name TEXT NOT NULL,
  mime TEXT NOT NULL,
  data BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS undo_stash (
  pending_id INTEGER NOT NULL,
  mailbox_id INTEGER NOT NULL,
  uid INTEGER NOT NULL,
  subject TEXT, from_name TEXT, from_addr TEXT, date INTEGER,
  seen INTEGER, flagged INTEGER, size INTEGER,
  message_id TEXT, thread_key TEXT, recipients TEXT,
  body_text TEXT, body_html TEXT, raw BLOB
);
CREATE TABLE IF NOT EXISTS undo_part (
  pending_id INTEGER NOT NULL REFERENCES pending(id) ON DELETE CASCADE,
  section TEXT NOT NULL,
  name TEXT NOT NULL,
  mime TEXT NOT NULL,
  size INTEGER NOT NULL,
  encoding TEXT NOT NULL,
  data BLOB,
  PRIMARY KEY (pending_id, section)
);
CREATE TABLE IF NOT EXISTS draft_gone (
  account TEXT NOT NULL,
  message_id TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS vip (
  address TEXT PRIMARY KEY,
  name TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS reminder (
  account TEXT NOT NULL,
  folder TEXT NOT NULL,
  uid INTEGER NOT NULL,
  remind_at INTEGER NOT NULL,
  notified INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (account, folder, uid)
);
CREATE TABLE IF NOT EXISTS alias (
  account TEXT NOT NULL,
  address TEXT NOT NULL,
  name TEXT NOT NULL DEFAULT '',
  reply_to TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (account, address)
);
CREATE TABLE IF NOT EXISTS trusted_sender (
  address TEXT PRIMARY KEY
);
CREATE INDEX IF NOT EXISTS message_by_id ON message(message_id);
CREATE VIRTUAL TABLE IF NOT EXISTS message_fts USING fts5(
  subject, sender, body, mailbox_id UNINDEXED, uid UNINDEXED,
  tokenize = 'unicode61 remove_diacritics 2'
);
";

const SUMMARY: &str = "SELECT m.uid, m.subject, m.from_name, m.from_addr, m.date, m.seen, m.flagged,
  m.size, m.raw IS NOT NULL, m.message_id, a.name, m.thread_key, substr(COALESCE(m.body_text, ''), 1, 240),
  b.name, COALESCE(m.recipients, ''), COALESCE(m.has_attachments, 0)
  FROM message m JOIN mailbox b ON b.id = m.mailbox_id JOIN account a ON a.id = b.account_id";

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent() {
            let existed = dir.exists();
            std::fs::create_dir_all(dir)?;
            #[cfg(unix)]
            if !existed || dir.file_name().and_then(|n| n.to_str()) == Some("hato") {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
        }
        let conn = Connection::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        Ok(Store { conn })
    }

    pub fn open_in_memory() -> Result<Store> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA foreign_keys=ON;")?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        Ok(Store { conn })
    }

    /// Runs `f` inside a SQLite transaction (`BEGIN IMMEDIATE` at top level,
    /// or a `SAVEPOINT` if already inside a transaction), rolling back on error.
    pub(crate) fn in_transaction<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let top = self.conn.is_autocommit();
        if top {
            self.conn.execute_batch("BEGIN IMMEDIATE")?;
        } else {
            self.conn.execute_batch("SAVEPOINT hato_nested")?;
        }
        match f() {
            Ok(v) => {
                if top {
                    if let Err(e) = self.conn.execute_batch("COMMIT") {
                        // A failed COMMIT (disk full or a deferred constraint)
                        // can leave SQLite inside the failed transaction.
                        let _ = self.conn.execute_batch("ROLLBACK");
                        return Err(e.into());
                    }
                } else {
                    self.conn.execute_batch("RELEASE SAVEPOINT hato_nested")?;
                }
                Ok(v)
            }
            Err(e) => {
                if top {
                    let _ = self.conn.execute_batch("ROLLBACK");
                } else {
                    let _ = self.conn.execute_batch("ROLLBACK TO SAVEPOINT hato_nested; RELEASE SAVEPOINT hato_nested");
                }
                Err(e)
            }
        }
    }

}

fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn migrate(conn: &Connection) -> Result<()> {
    // Sending settings were added after the first version of the store.
    let mut st = conn.prepare("PRAGMA table_info(account)")?;
    let cols: Vec<String> = st
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (name, kind) in [
        ("smtp_host", "TEXT"),
        ("smtp_port", "INTEGER"),
        ("smtp_security", "TEXT"),
        ("from_addr", "TEXT"),
        ("from_name", "TEXT"),
        ("auth", "TEXT"),
        ("signature", "TEXT"),
        ("save_sent", "INTEGER"),
    ] {
        if !cols.iter().any(|c| c == name) {
            conn.execute_batch(&format!("ALTER TABLE account ADD COLUMN {name} {kind};"))?;
        }
    }
    // Folders beyond the inbox came later.
    for (table, name, kind) in [
        ("mailbox", "role", "TEXT"),
        ("mailbox", "floor_uid", "INTEGER"),
        ("outbox", "refs", "TEXT"),
        ("outbox", "retry_at", "INTEGER"),
        ("outbox", "retry_count", "INTEGER NOT NULL DEFAULT 0"),
        ("outbox", "claim_until", "INTEGER"),
        ("draft", "from_addr", "TEXT"),
        ("draft", "revision", "INTEGER NOT NULL DEFAULT 0"),
        ("draft", "refs", "TEXT"),
        ("draft", "bcc", "TEXT"),
        ("draft", "html", "TEXT"),
        ("outbox", "bcc", "TEXT"),
        ("outbox", "html", "TEXT"),
        ("outbox", "send_at", "INTEGER"),
        ("outbox", "from_addr", "TEXT"),
        ("outbox", "from_name", "TEXT"),
        ("outbox", "reply_to", "TEXT"),
        ("draft", "remote_id", "TEXT"),
        ("draft", "origin_id", "TEXT"),
        ("draft", "dirty", "INTEGER NOT NULL DEFAULT 1"),
        ("mailbox", "server_total", "INTEGER"),
        ("mailbox", "seen_state", "TEXT"),
        ("mailbox", "server_unread", "INTEGER"),
        ("message", "recipients", "TEXT"),
        ("message", "has_attachments", "INTEGER NOT NULL DEFAULT 0"),
        ("pending", "mailbox", "TEXT NOT NULL DEFAULT 'INBOX'"),
        ("pending", "target", "TEXT"),
        ("pending", "token", "INTEGER"),
        ("pending", "previous_value", "INTEGER"),
    ] {
        let mut st = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let cols: Vec<String> = st
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if !cols.iter().any(|c| c == name) {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {name} {kind};"))?;
        }
    }

    // Conversations and search were added later still.
    let mut st = conn.prepare("PRAGMA table_info(message)")?;
    let cols: Vec<String> = st
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !cols.iter().any(|c| c == "thread_key") {
        conn.execute_batch("ALTER TABLE message ADD COLUMN thread_key TEXT;")?;
    }
    // Older rows have no conversation yet: each starts as its own.
    conn.execute_batch(
        "UPDATE message SET thread_key = COALESCE(message_id, 'uid:' || mailbox_id || ':' || uid)
         WHERE thread_key IS NULL;
         CREATE INDEX IF NOT EXISTS pending_by_token ON pending(token);
         CREATE INDEX IF NOT EXISTS pending_by_message ON pending(account_id, mailbox, uid, kind);
         CREATE INDEX IF NOT EXISTS stash_by_message ON undo_stash(mailbox_id, uid);
         CREATE INDEX IF NOT EXISTS stash_by_pending ON undo_stash(pending_id);
         CREATE INDEX IF NOT EXISTS message_by_thread ON message(mailbox_id, thread_key);",
    )?;
    // Version 2 keys message_fts.rowid to message.rowid for O(log N) updates/deletes.
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 2 {
        conn.execute_batch(
            "BEGIN IMMEDIATE;
             DELETE FROM message_fts;
             INSERT INTO message_fts(rowid, subject, sender, body, mailbox_id, uid)
               SELECT rowid, subject, from_name || ' ' || from_addr, COALESCE(body_text, ''), mailbox_id, uid
               FROM message;
             PRAGMA user_version = 2;
             COMMIT;",
        )?;
    }
    // Version 3 backfills has_attachments for already-downloaded messages.
    if version < 3 {
        let mut st = conn.prepare("SELECT rowid, raw FROM message WHERE raw IS NOT NULL")?;
        let rows: Vec<(i64, Vec<u8>)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(st);
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        for (rowid, raw) in rows {
            if !crate::parts::attachments(&raw).is_empty() {
                conn.execute("UPDATE message SET has_attachments=1 WHERE rowid=?1", params![rowid])?;
            }
        }
        conn.execute_batch("PRAGMA user_version = 3; COMMIT;")?;
    }
    Ok(())
}

fn row_to_summary(r: &rusqlite::Row<'_>) -> rusqlite::Result<MessageSummary> {
    Ok(MessageSummary {
        uid: r.get(0)?,
        subject: r.get(1)?,
        from_name: r.get(2)?,
        from_addr: r.get(3)?,
        date: r.get(4)?,
        seen: r.get(5)?,
        flagged: r.get(6)?,
        size: r.get(7)?,
        has_body: r.get(8)?,
        message_id: r.get(9)?,
        account: r.get(10)?,
        thread_key: r.get::<_, Option<String>>(11)?.unwrap_or_default(),
        preview: r
            .get::<_, String>(12)?
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        folder: r.get(13)?,
        to: r.get(14)?,
        has_attachments: r.get(15)?,
    })
}

fn row_to_account(r: &rusqlite::Row<'_>) -> rusqlite::Result<Account> {
    let sec: String = r.get(5)?;
    let smtp_host: Option<String> = r.get(6)?;
    let smtp = match smtp_host {
        Some(host) => {
            let s: Option<String> = r.get(8)?;
            Some(Smtp {
                host,
                port: r.get::<_, Option<u16>>(7)?.unwrap_or(587),
                security: match s.as_deref() {
                    Some("tls") => SmtpSecurity::Tls,
                    Some("plain-local") => SmtpSecurity::PlainLocalOnly,
                    _ => SmtpSecurity::StartTls,
                },
                from_addr: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                from_name: r.get::<_, Option<String>>(10)?.unwrap_or_default(),
            })
        }
        None => None,
    };
    let auth = r.get::<_, Option<String>>(11)?;
    let oauth = auth.as_deref() == Some("oauth2");
    let goa = oauth || auth.as_deref() == Some("goa");
    Ok(Account {
        id: r.get(0)?,
        name: r.get(1)?,
        host: r.get(2)?,
        port: r.get(3)?,
        username: r.get(4)?,
        security: match sec.as_str() {
            "plain-local" => Security::PlainLocalOnly,
            "starttls" => Security::StartTls,
            _ => Security::Tls,
        },
        smtp,
        oauth,
        goa,
        signature: r.get::<_, Option<String>>(12)?.unwrap_or_default(),
        save_sent: match r.get::<_, Option<bool>>(13)? {
            Some(chosen) => chosen,
            None => {
                let host = r.get::<_, String>(2)?.to_lowercase();
                !(host == "gmail.com"
                    || host.ends_with(".gmail.com")
                    || host == "googlemail.com"
                    || host.ends_with(".googlemail.com"))
            }
        },
    })
}

pub(crate) fn is_loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

