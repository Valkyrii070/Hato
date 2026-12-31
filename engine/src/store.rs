//! The local store: one SQLite file holding accounts and their mail.

use crate::error::{Error, Result};
use rusqlite::{params, params_from_iter, types::Value, Connection, OptionalExtension};
use std::path::Path;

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
#[derive(Debug, Clone)]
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
    /// (as Google accounts do) and not with a password.
    pub oauth: bool,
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

/// A message waiting in the outbox to be sent.
#[derive(Debug, Clone)]
pub struct OutboxItem {
    pub id: i64,
    pub account: String,
    pub message: crate::send::Outgoing,
    pub created: i64,
    /// Why the server refused it, if it did.
    pub error: Option<String>,
}

/// A change queued for the server, with the folder it applies to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Pending {
    Act(Action),
    Move { uid: u32, to: String },
}

/// A message being written, kept on this computer until it is sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Draft {
    /// 0 for a draft that has not been saved yet.
    pub id: i64,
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
CREATE TABLE IF NOT EXISTS mailbox (
  id INTEGER PRIMARY KEY,
  account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  uid_validity INTEGER,
  last_sync INTEGER,
  UNIQUE(account_id, name)
);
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
CREATE TABLE IF NOT EXISTS draft_gone (
  account TEXT NOT NULL,
  message_id TEXT NOT NULL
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
                    self.conn.execute_batch("COMMIT")?;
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

    // ----- accounts -----

    /// Adds an account. The password is never stored here.
    pub fn add_account(
        &self,
        name: &str,
        host: &str,
        port: u16,
        username: &str,
        security: Security,
    ) -> Result<Account> {
        if security == Security::PlainLocalOnly && !is_loopback(host) {
            return Err(Error::Other(
                "an unencrypted connection is only allowed to a server on this computer".into(),
            ));
        }
        let sec = match security {
            Security::Tls => "tls",
            Security::StartTls => "starttls",
            Security::PlainLocalOnly => "plain-local",
        };
        self.in_transaction(|| {
            self.conn.execute(
                "INSERT INTO account(name, host, port, username, security) VALUES (?1,?2,?3,?4,?5)",
                params![name, host, port, username, sec],
            )?;
            let account_id = self.conn.last_insert_rowid();
            self.conn.execute(
                "INSERT OR IGNORE INTO mailbox(account_id, name) VALUES (?1, 'INBOX')",
                params![account_id],
            )?;
            Ok(())
        })?;
        self.account(name)?
            .ok_or_else(|| Error::Other("account was not saved".into()))
    }

    pub fn account(&self, name: &str) -> Result<Option<Account>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, name, host, port, username, security, smtp_host, smtp_port, smtp_security, from_addr, from_name, auth, signature, save_sent FROM account WHERE name=?1",
                params![name],
                row_to_account,
            )
            .optional()?)
    }

    /// Sets where and as whom the account sends mail.
    pub fn set_smtp(
        &self,
        account_name: &str,
        host: &str,
        port: u16,
        security: SmtpSecurity,
        from_addr: &str,
        from_name: &str,
    ) -> Result<Account> {
        if security == SmtpSecurity::PlainLocalOnly && !is_loopback(host) {
            return Err(Error::Other(
                "an unencrypted connection is only allowed to a server on this computer".into(),
            ));
        }
        let sec = match security {
            SmtpSecurity::StartTls => "starttls",
            SmtpSecurity::Tls => "tls",
            SmtpSecurity::PlainLocalOnly => "plain-local",
        };
        let changed = self.conn.execute(
            "UPDATE account SET smtp_host=?2, smtp_port=?3, smtp_security=?4, from_addr=?5, from_name=?6
             WHERE name=?1",
            params![account_name, host, port, sec, from_addr, from_name],
        )?;
        if changed == 0 {
            return Err(Error::Other(format!("no account called \"{account_name}\"")));
        }
        self.account(account_name)?
            .ok_or_else(|| Error::Other("account was not saved".into()))
    }

    /// Sets whether the account signs in with an OAuth2 access token.
    pub fn set_oauth(&self, account_name: &str, oauth: bool) -> Result<Account> {
        self.conn.execute(
            "UPDATE account SET auth=?2 WHERE name=?1",
            params![account_name, if oauth { Some("oauth2") } else { None }],
        )?;
        self.account(account_name)?
            .ok_or_else(|| Error::Other(format!("no account called \"{account_name}\"")))
    }

    /// Removes an account and its mail from this computer. Nothing on the
    /// server is touched.
    pub fn remove_account(&self, account_name: &str) -> Result<()> {
        let Some(account) = self.account(account_name)? else {
            return Err(Error::Other(format!("no account called \"{account_name}\"")));
        };
        self.in_transaction(|| {
            self.conn.execute(
                "DELETE FROM message_fts WHERE rowid IN (SELECT rowid FROM message WHERE mailbox_id IN (SELECT id FROM mailbox WHERE account_id=?1))",
                params![account.id],
            )?;
            self.conn.execute(
                "DELETE FROM message_part WHERE mailbox_id IN (SELECT id FROM mailbox WHERE account_id=?1)",
                params![account.id],
            )?;
            self.conn.execute(
                "DELETE FROM message WHERE mailbox_id IN (SELECT id FROM mailbox WHERE account_id=?1)",
                params![account.id],
            )?;
            self.conn.execute(
                "DELETE FROM undo_stash WHERE pending_id IN (SELECT id FROM pending WHERE account_id=?1)",
                params![account.id],
            )?;
            self.conn.execute("DELETE FROM pending WHERE account_id=?1", params![account.id])?;
            self.conn.execute("DELETE FROM mailbox WHERE account_id=?1", params![account.id])?;
            self.conn.execute(
                "DELETE FROM draft_file WHERE draft_id IN (SELECT id FROM draft WHERE account=?1)",
                params![account_name],
            )?;
            self.conn.execute("DELETE FROM draft WHERE account=?1", params![account_name])?;
            self.conn.execute("DELETE FROM draft_gone WHERE account=?1", params![account_name])?;
            self.conn.execute("DELETE FROM outbox WHERE account=?1", params![account_name])?;
            self.conn.execute("DELETE FROM account WHERE id=?1", params![account.id])?;
            Ok(())
        })
    }

    // ----- drafts -----

    /// Saves a draft and returns its id. A draft with id 0 is saved as new.
    pub fn save_draft(&self, d: &Draft, now: i64) -> Result<i64> {
        if d.id == 0 {
            self.conn.execute(
                "INSERT INTO draft(account, recipients, cc, subject, body, in_reply_to, updated, refs, origin_id, dirty, bcc, html)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,1,?10,?11)",
                params![d.account, d.to, d.cc, d.subject, d.body, d.in_reply_to, now, d.references.join("\n"), d.origin_id, d.bcc, d.html],
            )?;
            Ok(self.conn.last_insert_rowid())
        } else {
            self.conn.execute(
                "UPDATE draft SET account=?2, recipients=?3, cc=?4, subject=?5, body=?6, in_reply_to=?7, updated=?8, refs=?9, dirty=1, bcc=?10, html=?11
                 WHERE id=?1",
                params![d.id, d.account, d.to, d.cc, d.subject, d.body, d.in_reply_to, now, d.references.join("\n"), d.bcc, d.html],
            )?;
            Ok(d.id)
        }
    }

    /// Saves a draft together with its attached files atomically.
    pub fn save_draft_with_attachments(
        &self,
        d: &Draft,
        attachments: &[crate::send::Attachment],
        now: i64,
    ) -> Result<i64> {
        self.in_transaction(|| {
            let id = self.save_draft(d, now)?;
            self.conn.execute("DELETE FROM draft_file WHERE draft_id=?1", params![id])?;
            for (i, a) in attachments.iter().enumerate() {
                self.conn.execute(
                    "INSERT INTO draft_file(draft_id, position, name, mime, data) VALUES (?1,?2,?3,?4,?5)",
                    params![id, i as i64, a.name, a.mime, a.data],
                )?;
            }
            Ok(id)
        })
    }

    /// Files attached to a saved draft, in the order they were added.
    pub fn draft_attachments(&self, draft_id: i64) -> Result<Vec<crate::send::Attachment>> {
        let mut st = self
            .conn
            .prepare("SELECT name, mime, data FROM draft_file WHERE draft_id=?1 ORDER BY position")?;
        let rows = st.query_map(params![draft_id], |r| {
            Ok(crate::send::Attachment { name: r.get(0)?, mime: r.get(1)?, data: r.get(2)? })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Saved drafts, most recently changed first.
    pub fn drafts(&self) -> Result<Vec<Draft>> {
        self.drafts_where("")
    }

    /// The account's drafts that have changed since they were last uploaded.
    pub(crate) fn changed_drafts(&self, account_name: &str) -> Result<Vec<Draft>> {
        self.drafts_where(account_name)
    }

    /// Records a newly uploaded draft copy and queues any previous remote copy
    /// for removal atomically, so an interrupted cleanup never leaks orphans.
    pub(crate) fn draft_uploaded_replacing(
        &self,
        id: i64,
        remote_id: &str,
        as_saved_at: i64,
        account_name: &str,
        previous_remote_id: Option<&str>,
    ) -> Result<()> {
        self.in_transaction(|| {
            // Only mark clean if it has not been changed again in the meantime.
            self.conn.execute(
                "UPDATE draft SET remote_id=?2, dirty = CASE WHEN updated=?3 THEN 0 ELSE 1 END WHERE id=?1",
                params![id, remote_id, as_saved_at],
            )?;
            if let Some(old) = previous_remote_id {
                if old != remote_id {
                    self.conn.execute(
                        "INSERT INTO draft_gone(account, message_id) VALUES (?1,?2)",
                        params![account_name, old],
                    )?;
                }
            }
            Ok(())
        })
    }

    /// Message-IDs of draft copies to remove from the account's Drafts folder.
    pub(crate) fn drafts_gone(&self, account_name: &str) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT message_id FROM draft_gone WHERE account=?1")?;
        let rows = st.query_map(params![account_name], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub(crate) fn draft_gone_done(&self, account_name: &str, message_id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM draft_gone WHERE account=?1 AND message_id=?2",
            params![account_name, message_id],
        )?;
        Ok(())
    }

    fn forget_draft(&self, id: i64, with_origin: bool) -> Result<()> {
        self.in_transaction(|| {
            let found: Option<(String, Option<String>, Option<String>)> = self
                .conn
                .query_row("SELECT account, remote_id, origin_id FROM draft WHERE id=?1", params![id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()?;
            if let Some((account, remote, origin)) = found {
                for gone in [remote, if with_origin { origin } else { None }].into_iter().flatten() {
                    self.conn.execute(
                        "INSERT INTO draft_gone(account, message_id) VALUES (?1,?2)",
                        params![account, gone],
                    )?;
                }
            }
            self.conn.execute("DELETE FROM draft_file WHERE draft_id=?1", params![id])?;
            self.conn.execute("DELETE FROM draft WHERE id=?1", params![id])?;
            Ok(())
        })
    }

    /// Removes a draft because its message has been sent. Its copies in the
    /// server's Drafts folder go at the next sync, including the original
    /// if it was started on another device.
    pub fn draft_sent(&self, id: i64) -> Result<()> {
        self.forget_draft(id, true)
    }

    /// Drafts in the account's Drafts folder that were written elsewhere
    /// (on a phone, say) and are not already open as drafts here.
    pub fn server_drafts(&self, account: &Account) -> Result<Vec<MessageSummary>> {
        let Some(folder) = self.folder_with_role(account, Role::Drafts)? else { return Ok(Vec::new()) };
        let mut known: Vec<String> = self.drafts_gone(&account.name)?;
        for d in self.drafts()?.into_iter().filter(|d| d.account == account.name) {
            known.extend(d.remote_id);
            known.extend(d.origin_id);
        }
        Ok(self
            .folder_messages(account, &folder, 500)?
            .into_iter()
            .filter(|m| m.message_id.as_ref().map(|id| !known.contains(id)).unwrap_or(true))
            .collect())
    }

    pub(crate) fn set_folder_counts(&self, account_id: i64, folder: &str, total: u32, unread: u32) -> Result<()> {
        self.conn.execute(
            "UPDATE mailbox SET server_total=?3, server_unread=?4 WHERE account_id=?1 AND name=?2",
            params![account_id, folder, total, unread],
        )?;
        Ok(())
    }

    fn drafts_where(&self, only_changed_of: &str) -> Result<Vec<Draft>> {
        let mut st = self.conn.prepare(
            "SELECT id, account, recipients, cc, subject, body, in_reply_to, updated, COALESCE(refs, ''),
                    remote_id, origin_id, COALESCE(bcc, ''), html
             FROM draft WHERE ?1 = '' OR (account = ?1 AND dirty = 1) ORDER BY updated DESC, id DESC",
        )?;
        let rows = st.query_map(params![only_changed_of], |r| {
            Ok(Draft {
                id: r.get(0)?,
                account: r.get(1)?,
                to: r.get(2)?,
                cc: r.get(3)?,
                subject: r.get(4)?,
                body: r.get(5)?,
                html: r.get(12)?,
                in_reply_to: r.get(6)?,
                updated: r.get(7)?,
                references: r
                    .get::<_, String>(8)?
                    .split('\n')
                    .filter(|p| !p.is_empty())
                    .map(|p| p.to_string())
                    .collect(),
                remote_id: r.get(9)?,
                origin_id: r.get(10)?,
                bcc: r.get(11)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Discards a draft. The copy the engine made on the server goes at the
    /// next sync; an original from another device is left alone.
    pub fn delete_draft(&self, id: i64) -> Result<()> {
        self.forget_draft(id, false)
    }

    pub fn accounts(&self) -> Result<Vec<Account>> {
        let mut st = self
            .conn
            .prepare("SELECT id, name, host, port, username, security, smtp_host, smtp_port, smtp_security, from_addr, from_name, auth, signature, save_sent FROM account ORDER BY name")?;
        let rows = st.query_map([], row_to_account)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    // ----- mailboxes -----

    pub(crate) fn find_mailbox_id(&self, account_id: i64, name: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM mailbox WHERE account_id=?1 AND name=?2",
                params![account_id, name],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub(crate) fn mailbox_id(&self, account_id: i64, name: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT OR IGNORE INTO mailbox(account_id, name) VALUES (?1, ?2)",
            params![account_id, name],
        )?;
        Ok(self.conn.query_row(
            "SELECT id FROM mailbox WHERE account_id=?1 AND name=?2",
            params![account_id, name],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn uid_validity(&self, mailbox_id: i64) -> Result<Option<u32>> {
        Ok(self.conn.query_row(
            "SELECT uid_validity FROM mailbox WHERE id=?1",
            params![mailbox_id],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn set_uid_validity(&self, mailbox_id: i64, v: u32) -> Result<()> {
        self.conn.execute(
            "UPDATE mailbox SET uid_validity=?2 WHERE id=?1",
            params![mailbox_id, v],
        )?;
        Ok(())
    }

    pub(crate) fn mark_synced(&self, mailbox_id: i64, when: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE mailbox SET last_sync=?2 WHERE id=?1",
            params![mailbox_id, when],
        )?;
        Ok(())
    }

    /// When the inbox was last brought in step with the server, if ever.
    pub fn last_sync(&self, account: &Account) -> Result<Option<i64>> {
        let Some(id) = self.find_mailbox_id(account.id, "INBOX")? else {
            return Ok(None);
        };
        Ok(self.conn.query_row(
            "SELECT last_sync FROM mailbox WHERE id=?1",
            params![id],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn clear_mailbox(&self, mailbox_id: i64) -> Result<()> {
        self.in_transaction(|| {
            self.conn.execute(
                "DELETE FROM message_fts WHERE rowid IN (SELECT rowid FROM message WHERE mailbox_id=?1)",
                params![mailbox_id],
            )?;
            self.conn
                .execute("DELETE FROM message_part WHERE mailbox_id=?1", params![mailbox_id])?;
            self.conn
                .execute("DELETE FROM message WHERE mailbox_id=?1", params![mailbox_id])?;
            Ok(())
        })
    }

    // ----- actions waiting for a connection -----

    /// Does an action now in the local copy and queues it for the server.
    /// Needs no connection; the next sync carries it out.
    ///
    /// Returns a ticket that `undo` accepts for as long as the server has
    /// not carried the action out.
    pub fn queue(&self, account: &Account, action: Action) -> Result<i64> {
        self.queue_in(account, "INBOX", action)
    }

    /// A ticket no other queued action has, now or later.
    fn new_ticket() -> i64 {
        static LAST: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros() as i64)
            .unwrap_or(0);
        // Never the same twice, even within one microsecond.
        LAST.fetch_max(now, std::sync::atomic::Ordering::Relaxed);
        LAST.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    }

    /// Like `queue`, for a message in any folder.
    pub fn queue_in(&self, account: &Account, folder: &str, action: Action) -> Result<i64> {
        self.in_transaction(|| {
            let mailbox_id = self.mailbox_id(account.id, folder)?;
            let uid = match action {
                Action::SetSeen { uid, .. }
                | Action::SetFlagged { uid, .. }
                | Action::Archive { uid }
                | Action::Junk { uid }
                | Action::Delete { uid } => uid,
            };
            let Some((_, seen, flagged)) = self.uids(mailbox_id)?.into_iter().find(|k| k.0 == uid) else {
                return Err(Error::Other(format!(
                    "message {uid} is not in {}",
                    if folder == "INBOX" { "the inbox" } else { folder }
                )));
            };
            let (kind, value, remove) = match action {
                Action::SetSeen { seen: v, .. } => ("seen", v, false),
                Action::SetFlagged { flagged: v, .. } => ("flagged", v, false),
                Action::Archive { .. } => ("archive", true, true),
                Action::Junk { .. } => ("junk", true, true),
                Action::Delete { .. } => ("delete", true, true),
            };
            let ticket = Self::new_ticket();
            self.conn.execute(
                "INSERT INTO pending(account_id, kind, uid, value, mailbox, token) VALUES (?1,?2,?3,?4,?5,?6)",
                params![account.id, kind, uid, value, folder, ticket],
            )?;
            let pending_id = self.conn.last_insert_rowid();
            if remove {
                self.stash(pending_id, mailbox_id, uid)?;
                self.remove_message(mailbox_id, uid)?;
            } else if kind == "seen" {
                self.set_flags(mailbox_id, uid, value, flagged)?;
            } else {
                self.set_flags(mailbox_id, uid, seen, value)?;
            }
            Ok(ticket)
        })
    }

    /// Moves a message to another folder: gone from `folder` locally at
    /// once, moved on the server at the next sync.
    pub fn queue_move(&self, account: &Account, folder: &str, uid: u32, to: &str) -> Result<i64> {
        if folder == to {
            return Ok(0);
        }
        self.in_transaction(|| {
            let mailbox_id = self.mailbox_id(account.id, folder)?;
            if !self.uids(mailbox_id)?.iter().any(|k| k.0 == uid) {
                return Err(Error::Other(format!(
                    "message {uid} is not in {}",
                    if folder == "INBOX" { "the inbox" } else { folder }
                )));
            }
            let ticket = Self::new_ticket();
            self.conn.execute(
                "INSERT INTO pending(account_id, kind, uid, value, mailbox, target, token) VALUES (?1,'move',?2,1,?3,?4,?5)",
                params![account.id, uid, folder, to, ticket],
            )?;
            let pending_id = self.conn.last_insert_rowid();
            self.stash(pending_id, mailbox_id, uid)?;
            self.remove_message(mailbox_id, uid)?;
            Ok(ticket)
        })
    }

    // ----- undo -----

    /// Keeps a copy of a message that is about to leave the local store, so
    /// the action can be undone until the server has carried it out.
    fn stash(&self, pending_id: i64, mailbox_id: i64, uid: u32) -> Result<()> {
        self.conn.execute(
            "INSERT INTO undo_stash
             SELECT ?1, mailbox_id, uid, subject, from_name, from_addr, date, seen, flagged, size,
                    message_id, thread_key, recipients, body_text, body_html, raw
             FROM message WHERE mailbox_id=?2 AND uid=?3",
            params![pending_id, mailbox_id, uid],
        )?;
        Ok(())
    }

    /// Takes back queued actions, named by the tickets they were given,
    /// that the server has not carried out yet: archived, deleted and moved
    /// messages return to where they were, and read and flag changes are
    /// reversed. Returns how many were taken back, which is fewer if a sync
    /// got there first.
    pub fn undo(&self, tickets: &[i64]) -> Result<u32> {
        self.in_transaction(|| {
            let mut st = self.conn.prepare(
                "SELECT p.id, p.kind, p.uid, p.value, b.id FROM pending p
                 JOIN mailbox b ON b.account_id=p.account_id AND b.name=p.mailbox
                 WHERE p.token=?1",
            )?;
            let mut rows: Vec<(i64, String, u32, bool, i64)> = Vec::new();
            // Newest first, so a message changed twice ends as it began.
            for ticket in tickets.iter().rev() {
                rows.extend(
                    st.query_map(params![ticket], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
                        .collect::<std::result::Result<Vec<_>, _>>()?,
                );
            }
            drop(st);
            let mut undone = 0;
            for (id, kind, uid, value, mailbox_id) in rows {
                match kind.as_str() {
                    "seen" | "flagged" => {
                        if let Some((_, seen, flagged)) = self.uids(mailbox_id)?.into_iter().find(|k| k.0 == uid) {
                            if kind == "seen" {
                                self.set_flags(mailbox_id, uid, !value, flagged)?;
                            } else {
                                self.set_flags(mailbox_id, uid, seen, !value)?;
                            }
                        }
                    }
                    _ => {
                        let kept = self
                            .conn
                            .query_row(
                                "SELECT subject, from_name, from_addr, date, seen, flagged, size, message_id,
                                        thread_key, recipients, body_text, body_html, raw
                                 FROM undo_stash WHERE pending_id=?1",
                                params![id],
                                |r| {
                                    Ok((
                                        r.get::<_, String>(0)?,
                                        r.get::<_, String>(1)?,
                                        r.get::<_, String>(2)?,
                                        r.get::<_, i64>(3)?,
                                        r.get::<_, bool>(4)?,
                                        r.get::<_, bool>(5)?,
                                        r.get::<_, u32>(6)?,
                                        r.get::<_, Option<String>>(7)?,
                                        r.get::<_, String>(8)?,
                                        r.get::<_, Option<String>>(9)?,
                                        r.get::<_, Option<String>>(10)?,
                                        r.get::<_, Option<String>>(11)?,
                                        r.get::<_, Option<Vec<u8>>>(12)?,
                                    ))
                                },
                            )
                            .optional()?;
                        // Without the kept copy there is nothing to put back.
                        let Some(k) = kept else { continue };
                        self.insert_message(
                            mailbox_id, uid, &k.0, &k.1, &k.2, k.3, k.4, k.5, k.6, k.7.as_deref(), &k.8,
                            k.9.as_deref().unwrap_or(""),
                        )?;
                        if let Some(raw) = &k.12 {
                            self.save_body(mailbox_id, uid, k.10.as_deref().unwrap_or(""), k.11.as_deref(), raw)?;
                        }
                    }
                }
                self.clear_pending(id)?;
                undone += 1;
            }
            Ok(undone)
        })
    }

    /// Total unread across every account's inbox.
    pub fn unread_total(&self) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM message m JOIN mailbox b ON b.id = m.mailbox_id
             WHERE b.name='INBOX' AND m.seen=0",
            [],
            |r| r.get(0),
        )?)
    }

    /// Total flagged across every account's inbox.
    pub fn flagged_total(&self) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM message m JOIN mailbox b ON b.id = m.mailbox_id
             WHERE b.name='INBOX' AND m.flagged=1",
            [],
            |r| r.get(0),
        )?)
    }

    /// Unread inbox message count per account name.
    pub fn account_unread_counts(&self) -> Result<std::collections::HashMap<String, u32>> {
        let mut st = self.conn.prepare(
            "SELECT a.name, COUNT(*) FROM message m
             JOIN mailbox b ON b.id = m.mailbox_id
             JOIN account a ON a.id = b.account_id
             WHERE b.name='INBOX' AND m.seen=0
             GROUP BY a.name",
        )?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))?;
        Ok(rows.collect::<std::result::Result<std::collections::HashMap<_, _>, _>>()?)
    }

    /// How many queued actions are waiting for the next sync.
    pub fn pending_count(&self, account: &Account) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM pending WHERE account_id=?1",
            params![account.id],
            |r| r.get(0),
        )?)
    }

    /// Queued actions, oldest first, each with the id to clear it by.
    pub(crate) fn pending(&self, account_id: i64) -> Result<Vec<(i64, String, Pending)>> {
        let mut st = self.conn.prepare(
            "SELECT id, kind, uid, value, mailbox, target FROM pending WHERE account_id=?1 ORDER BY id",
        )?;
        let rows = st.query_map(params![account_id], |r| {
            let kind: String = r.get(1)?;
            let uid: u32 = r.get(2)?;
            let value: bool = r.get(3)?;
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(4)?,
                match kind.as_str() {
                    "seen" => Pending::Act(Action::SetSeen { uid, seen: value }),
                    "flagged" => Pending::Act(Action::SetFlagged { uid, flagged: value }),
                    "archive" => Pending::Act(Action::Archive { uid }),
                    "junk" => Pending::Act(Action::Junk { uid }),
                    "move" => Pending::Move { uid, to: r.get::<_, Option<String>>(5)?.unwrap_or_default() },
                    _ => Pending::Act(Action::Delete { uid }),
                },
            ))
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub(crate) fn clear_pending(&self, id: i64) -> Result<()> {
        self.in_transaction(|| {
            self.conn.execute("DELETE FROM pending WHERE id=?1", params![id])?;
            self.conn.execute("DELETE FROM undo_stash WHERE pending_id=?1", params![id])?;
            Ok(())
        })
    }

    /// What the server said about a folder when it was last read in full,
    /// to tell cheaply whether anything has changed since.
    pub(crate) fn seen_state(&self, mailbox_id: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT seen_state FROM mailbox WHERE id=?1", params![mailbox_id], |r| r.get(0))?)
    }

    pub(crate) fn set_seen_state(&self, mailbox_id: i64, state: Option<&str>) -> Result<()> {
        self.conn
            .execute("UPDATE mailbox SET seen_state=?2 WHERE id=?1", params![mailbox_id, state])?;
        Ok(())
    }

    /// Messages small enough to keep for offline reading whose text has not
    /// been downloaded yet, newest first.
    pub(crate) fn without_body(&self, mailbox_id: i64, max_size: u32, limit: usize) -> Result<Vec<(u32, u32)>> {
        let mut st = self.conn.prepare(
            "SELECT uid, size FROM message WHERE mailbox_id=?1 AND raw IS NULL AND size<=?2
             ORDER BY uid DESC LIMIT ?3",
        )?;
        let rows = st.query_map(params![mailbox_id, max_size, limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Drops the actions queued for one folder, when its message numbers
    /// have become void.
    pub(crate) fn clear_pending_in(&self, account_id: i64, folder: &str) -> Result<u32> {
        self.in_transaction(|| {
            let n = self.conn.execute(
                "DELETE FROM pending WHERE account_id=?1 AND mailbox=?2",
                params![account_id, folder],
            )? as u32;
            self.conn
                .execute("DELETE FROM undo_stash WHERE pending_id NOT IN (SELECT id FROM pending)", [])?;
            Ok(n)
        })
    }

    // ----- folders -----

    /// The lowest message number the local copy of a folder reaches down
    /// to. 1 means all of it.
    pub(crate) fn floor_uid(&self, mailbox_id: i64) -> Result<u32> {
        Ok(self
            .conn
            .query_row("SELECT floor_uid FROM mailbox WHERE id=?1", params![mailbox_id], |r| {
                r.get::<_, Option<u32>>(0)
            })?
            .unwrap_or(1)
            .max(1))
    }

    pub(crate) fn set_floor_uid(&self, mailbox_id: i64, floor: u32) -> Result<()> {
        self.conn
            .execute("UPDATE mailbox SET floor_uid=?2, seen_state=NULL WHERE id=?1", params![mailbox_id, floor])?;
        Ok(())
    }

    /// The conversation a message with this Message-ID belongs to, if the
    /// account has that message.
    pub(crate) fn thread_of(&self, account_id: i64, message_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT m.thread_key FROM message m JOIN mailbox b ON b.id=m.mailbox_id
                 WHERE b.account_id=?1 AND m.message_id=?2 LIMIT 1",
                params![account_id, message_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Replies that arrived before the message they answer were filed under
    /// that message's own id. Now that it is here, they join its conversation.
    pub(crate) fn adopt_thread(&self, account_id: i64, message_id: &str, thread_key: &str) -> Result<()> {
        if message_id != thread_key {
            self.conn.execute(
                "UPDATE message SET thread_key=?3 WHERE thread_key=?2
                 AND mailbox_id IN (SELECT id FROM mailbox WHERE account_id=?1)",
                params![account_id, message_id, thread_key],
            )?;
        }
        Ok(())
    }

    /// Keeps a folder's local copy under its new name after a rename.
    pub(crate) fn rename_mailbox(&self, account_id: i64, from: &str, to: &str) -> Result<()> {
        self.in_transaction(|| {
            self.conn.execute(
                "UPDATE mailbox SET name=?3 WHERE account_id=?1 AND name=?2",
                params![account_id, from, to],
            )?;
            self.conn.execute(
                "UPDATE pending SET mailbox=?3 WHERE account_id=?1 AND mailbox=?2",
                params![account_id, from, to],
            )?;
            self.conn.execute(
                "UPDATE pending SET target=?3 WHERE account_id=?1 AND target=?2",
                params![account_id, from, to],
            )?;
            Ok(())
        })
    }

    /// Queues the removal of everything in the Trash or Junk folder. From
    /// the Trash that is for good; from Junk it goes to the Trash. Returns
    /// how many messages were queued.
    pub fn queue_empty(&self, account: &Account, folder: &str) -> Result<u32> {
        let role = self.folders(account)?.into_iter().find(|f| f.name == folder).map(|f| f.role);
        if !matches!(role, Some(Role::Trash) | Some(Role::Junk)) {
            return Err(Error::Other("only the Trash and Junk folders can be emptied".into()));
        }
        self.in_transaction(|| {
            let mailbox_id = self.mailbox_id(account.id, folder)?;
            let uids = self.uids(mailbox_id)?;
            for (uid, _, _) in &uids {
                self.queue_in(account, folder, Action::Delete { uid: *uid })?;
            }
            Ok(uids.len() as u32)
        })
    }

    /// Marks everything in a folder read. Returns how many were unread.
    pub fn queue_all_seen(&self, account: &Account, folder: &str) -> Result<u32> {
        self.in_transaction(|| {
            let mailbox_id = self.mailbox_id(account.id, folder)?;
            let mut n = 0;
            for (uid, seen, _) in self.uids(mailbox_id)? {
                if !seen {
                    self.queue_in(account, folder, Action::SetSeen { uid, seen: true })?;
                    n += 1;
                }
            }
            Ok(n)
        })
    }

    /// Records the folders the server has. Folders that are gone from the
    /// server are dropped here with their local copies.
    pub(crate) fn set_folders(&self, account_id: i64, folders: &[(String, Role)]) -> Result<()> {
        self.in_transaction(|| {
            for (name, role) in folders {
                let id = self.mailbox_id(account_id, name)?;
                self.conn.execute(
                    "UPDATE mailbox SET role=?2 WHERE id=?1",
                    params![id, role.as_str()],
                )?;
            }
            let mut st = self.conn.prepare("SELECT id, name FROM mailbox WHERE account_id=?1")?;
            let have: Vec<(i64, String)> = st
                .query_map(params![account_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(st);
            for (id, name) in have {
                if name != "INBOX" && !folders.iter().any(|f| f.0 == name) {
                    self.clear_mailbox(id)?;
                    self.conn.execute("DELETE FROM mailbox WHERE id=?1", params![id])?;
                }
            }
            Ok(())
        })
    }

    /// The account's folders as last seen on the server: the inbox first,
    /// then Drafts, Sent, Archive, Junk and Trash, then the rest by name.
    pub fn folders(&self, account: &Account) -> Result<Vec<Folder>> {
        let mut st = self.conn.prepare(
            "SELECT b.name, b.role, b.last_sync, COALESCE(b.floor_uid, 1), b.server_total, b.server_unread,
                    (SELECT COUNT(*) FROM message m WHERE m.mailbox_id=b.id),
                    (SELECT COUNT(*) FROM message m WHERE m.mailbox_id=b.id AND m.seen=0)
             FROM mailbox b WHERE b.account_id=?1",
        )?;
        let mut out = st
            .query_map(params![account.id], |r| {
                let name: String = r.get(0)?;
                let role = if name == "INBOX" {
                    Role::Inbox
                } else {
                    Role::parse(r.get::<_, Option<String>>(1)?.as_deref())
                };
                Ok(Folder {
                    display: crate::names::decode(&name),
                    name,
                    role,
                    last_sync: r.get(2)?,
                    partial: r.get::<_, u32>(3)? > 1,
                    // A folder never opened has no local copy to count:
                    // show what the server says is in it.
                    total: match (r.get::<_, Option<i64>>(2)?, r.get::<_, Option<u32>>(4)?) {
                        (None, Some(n)) => n,
                        _ => r.get(6)?,
                    },
                    unread: match (r.get::<_, Option<i64>>(2)?, r.get::<_, Option<u32>>(5)?) {
                        (None, Some(n)) => n,
                        _ => r.get(7)?,
                    },
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if !out.iter().any(|f| f.name == "INBOX") {
            out.push(Folder {
                name: "INBOX".into(),
                display: "INBOX".into(),
                role: Role::Inbox,
                total: 0,
                unread: 0,
                last_sync: None,
                partial: false,
            });
        }
        out.sort_by(|a, b| {
            (a.role.rank(), a.name.to_lowercase()).cmp(&(b.role.rank(), b.name.to_lowercase()))
        });
        Ok(out)
    }

    /// The name of the account's folder with this role, if it has one.
    pub fn folder_with_role(&self, account: &Account, role: Role) -> Result<Option<String>> {
        Ok(self.folders(account)?.into_iter().find(|f| f.role == role).map(|f| f.name))
    }

    /// The local copy of one folder, newest first.
    pub fn folder_messages(&self, account: &Account, folder: &str, limit: u32) -> Result<Vec<MessageSummary>> {
        let Some(mailbox_id) = self.find_mailbox_id(account.id, folder)? else {
            return Ok(Vec::new());
        };
        let mut st = self.conn.prepare(&format!(
            "{SUMMARY} WHERE m.mailbox_id=?1 ORDER BY m.date DESC, m.uid DESC LIMIT ?2"
        ))?;
        let rows = st.query_map(params![mailbox_id, limit], row_to_summary)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    // ----- signatures and contacts -----

    /// Chooses whether sent mail is copied to the Sent folder, overriding
    /// what the engine would pick for the mail service.
    pub fn set_save_sent(&self, account_name: &str, save: bool) -> Result<()> {
        self.conn
            .execute("UPDATE account SET save_sent=?2 WHERE name=?1", params![account_name, save])?;
        Ok(())
    }

    /// Sets the text added to the end of the account's new messages.
    pub fn set_signature(&self, account_name: &str, signature: &str) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE account SET signature=?2 WHERE name=?1",
            params![account_name, signature.trim_end()],
        )?;
        if changed == 0 {
            return Err(Error::Other(format!("no account called \"{account_name}\"")));
        }
        Ok(())
    }

    /// People whose name or address starts with what was typed, taken from
    /// mail received and sent. The ones written to come first, then the
    /// ones heard from most.
    pub fn contacts(&self, typed: &str, limit: usize) -> Result<Vec<Contact>> {
        let typed = typed.trim().to_lowercase();
        if typed.is_empty() {
            return Ok(Vec::new());
        }
        let mine: Vec<String> = self
            .accounts()?
            .iter()
            .filter_map(|a| a.smtp.as_ref().map(|s| s.from_addr.to_lowercase()))
            .collect();
        let matches = |name: &str, address: &str| {
            let address = address.to_lowercase();
            let name_lower = name.to_lowercase();
            address.starts_with(&typed)
                || name_lower.split_whitespace().any(|w| w.starts_with(&typed))
                || name_lower.starts_with(&typed)
        };
        // Collect all Sent recipients first (without prematurely filtering by name)
        // so display-name searches still receive the Sent +1000 ranking boost.
        let mut sent_scores: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
        let mut st = self.conn.prepare(
            "SELECT m.recipients FROM message m JOIN mailbox b ON b.id=m.mailbox_id
             WHERE b.role='sent' AND m.recipients IS NOT NULL ORDER BY m.date DESC LIMIT 3000",
        )?;
        let sent: Vec<String> = st
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for list in sent {
            for address in list.split(',').map(|a| a.trim()).filter(|a| !a.is_empty()) {
                *sent_scores.entry(address.to_lowercase()).or_insert(0) += 1000;
            }
        }
        // Address -> (name, score).
        let mut found: std::collections::HashMap<String, (String, i64)> = std::collections::HashMap::new();
        let mut st = self.conn.prepare(
            "SELECT from_name, from_addr, COUNT(*) FROM message WHERE from_addr != ''
             GROUP BY lower(from_addr) ORDER BY MAX(date) DESC LIMIT 5000",
        )?;
        let senders: Vec<(String, String, i64)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (name, address, count) in senders {
            let key = address.to_lowercase();
            let boost = sent_scores.remove(&key).unwrap_or(0);
            if matches(&name, &address) {
                found.insert(key, (name, count + boost));
            }
        }
        for (address, boost) in sent_scores {
            if matches("", &address) {
                found.insert(address, (String::new(), boost));
            }
        }
        let mut out: Vec<(String, String, i64)> = found
            .into_iter()
            .filter(|(address, _)| !mine.contains(address))
            .map(|(address, (name, score))| (name, address, score))
            .collect();
        out.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
        Ok(out
            .into_iter()
            .take(limit)
            .map(|(name, address, _)| Contact { name, address })
            .collect())
    }

    // ----- the outbox -----

    /// Puts a message in the outbox, to be sent when there is a connection.
    pub fn queue_outgoing(&self, account_name: &str, out: &crate::send::Outgoing, now: i64) -> Result<i64> {
        self.in_transaction(|| {
            self.conn.execute(
                "INSERT INTO outbox(account, recipients, cc, subject, body, in_reply_to, created, refs, bcc, html)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![account_name, out.to.join("\n"), out.cc.join("\n"), out.subject, out.body, out.in_reply_to, now, out.references.join("\n"), out.bcc.join("\n"), out.html],
            )?;
            let id = self.conn.last_insert_rowid();
            for (i, a) in out.attachments.iter().enumerate() {
                self.conn.execute(
                    "INSERT INTO outbox_file(outbox_id, position, name, mime, data) VALUES (?1,?2,?3,?4,?5)",
                    params![id, i as i64, a.name, a.mime, a.data],
                )?;
            }
            Ok(id)
        })
    }

    /// Replaces an existing outbox item atomically with updated content and
    /// attachments, clearing any previous refusal error.
    pub fn replace_outgoing(&self, id: i64, account_name: &str, out: &crate::send::Outgoing, now: i64) -> Result<i64> {
        self.in_transaction(|| {
            self.remove_outgoing(id)?;
            self.queue_outgoing(account_name, out, now)
        })
    }

    /// How many messages are waiting in the outbox, without loading attachments.
    pub fn outbox_count(&self) -> Result<u32> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0))?)
    }

    /// Messages waiting to be sent, oldest first.
    pub fn outbox(&self) -> Result<Vec<OutboxItem>> {
        let lines = |s: String| -> Vec<String> {
            s.split('\n').filter(|p| !p.is_empty()).map(|p| p.to_string()).collect()
        };
        let mut st = self.conn.prepare(
            "SELECT id, account, recipients, cc, subject, body, in_reply_to, created, error, COALESCE(refs, ''), COALESCE(bcc, ''), html
             FROM outbox ORDER BY id",
        )?;
        let mut items = st
            .query_map([], |r| {
                Ok(OutboxItem {
                    id: r.get(0)?,
                    account: r.get(1)?,
                    message: crate::send::Outgoing {
                        to: lines(r.get(2)?),
                        cc: lines(r.get(3)?),
                        subject: r.get(4)?,
                        body: r.get(5)?,
                        in_reply_to: r.get(6)?,
                        references: lines(r.get(9)?),
                        bcc: lines(r.get(10)?),
                        html: r.get(11)?,
                        attachments: Vec::new(),
                    },
                    created: r.get(7)?,
                    error: r.get(8)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut files = self
            .conn
            .prepare("SELECT name, mime, data FROM outbox_file WHERE outbox_id=?1 ORDER BY position")?;
        for item in &mut items {
            item.message.attachments = files
                .query_map(params![item.id], |r| {
                    Ok(crate::send::Attachment { name: r.get(0)?, mime: r.get(1)?, data: r.get(2)? })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
        }
        Ok(items)
    }

    /// Takes a message out of the outbox without sending it.
    pub fn remove_outgoing(&self, id: i64) -> Result<()> {
        self.in_transaction(|| {
            self.conn.execute("DELETE FROM outbox_file WHERE outbox_id=?1", params![id])?;
            self.conn.execute("DELETE FROM outbox WHERE id=?1", params![id])?;
            Ok(())
        })
    }

    pub(crate) fn set_outgoing_error(&self, id: i64, error: &str) -> Result<()> {
        self.conn.execute("UPDATE outbox SET error=?2 WHERE id=?1", params![id, error])?;
        Ok(())
    }

    // ----- messages -----

    pub(crate) fn uids(&self, mailbox_id: i64) -> Result<Vec<(u32, bool, bool)>> {
        let mut st = self
            .conn
            .prepare("SELECT uid, seen, flagged FROM message WHERE mailbox_id=?1")?;
        let rows = st.query_map(params![mailbox_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert_message(
        &self,
        mailbox_id: i64,
        uid: u32,
        subject: &str,
        from_name: &str,
        from_addr: &str,
        date: i64,
        seen: bool,
        flagged: bool,
        size: u32,
        message_id: Option<&str>,
        thread_key: &str,
        recipients: &str,
    ) -> Result<()> {
        self.in_transaction(|| {
            self.conn.execute(
                "INSERT INTO message
                 (mailbox_id, uid, subject, from_name, from_addr, date, seen, flagged, size, message_id, thread_key, recipients)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                 ON CONFLICT(mailbox_id, uid) DO UPDATE SET
                   subject=excluded.subject,
                   from_name=excluded.from_name,
                   from_addr=excluded.from_addr,
                   date=excluded.date,
                   seen=excluded.seen,
                   flagged=excluded.flagged,
                   size=excluded.size,
                   message_id=excluded.message_id,
                   thread_key=excluded.thread_key,
                   recipients=excluded.recipients",
                params![mailbox_id, uid, subject, from_name, from_addr, date, seen, flagged, size, message_id, thread_key, recipients],
            )?;
            let (rowid, existing_body): (i64, String) = self.conn.query_row(
                "SELECT rowid, COALESCE(body_text, '') FROM message WHERE mailbox_id=?1 AND uid=?2",
                params![mailbox_id, uid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            self.conn
                .execute("DELETE FROM message_fts WHERE rowid=?1", params![rowid])?;
            self.conn.execute(
                "INSERT INTO message_fts(rowid, subject, sender, body, mailbox_id, uid) VALUES (?1,?2,?3,?4,?5,?6)",
                params![rowid, subject, format!("{from_name} {from_addr}"), existing_body, mailbox_id, uid],
            )?;
            Ok(())
        })
    }

    pub(crate) fn set_flags(&self, mailbox_id: i64, uid: u32, seen: bool, flagged: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE message SET seen=?3, flagged=?4 WHERE mailbox_id=?1 AND uid=?2",
            params![mailbox_id, uid, seen, flagged],
        )?;
        Ok(())
    }

    pub(crate) fn remove_message(&self, mailbox_id: i64, uid: u32) -> Result<()> {
        self.in_transaction(|| {
            let rowid: Option<i64> = self
                .conn
                .query_row(
                    "SELECT rowid FROM message WHERE mailbox_id=?1 AND uid=?2",
                    params![mailbox_id, uid],
                    |r| r.get(0),
                )
                .optional()?;
            self.conn.execute(
                "DELETE FROM message_part WHERE mailbox_id=?1 AND uid=?2",
                params![mailbox_id, uid],
            )?;
            self.conn.execute(
                "DELETE FROM message WHERE mailbox_id=?1 AND uid=?2",
                params![mailbox_id, uid],
            )?;
            if let Some(rowid) = rowid {
                self.conn
                    .execute("DELETE FROM message_fts WHERE rowid=?1", params![rowid])?;
            }
            Ok(())
        })
    }

    pub(crate) fn save_body(
        &self,
        mailbox_id: i64,
        uid: u32,
        text: &str,
        html: Option<&str>,
        raw: &[u8],
    ) -> Result<()> {
        self.in_transaction(|| {
            let has_attachments = !crate::parts::attachments(raw).is_empty();
            let rowid: Option<i64> = self
                .conn
                .query_row(
                    "SELECT rowid FROM message WHERE mailbox_id=?1 AND uid=?2",
                    params![mailbox_id, uid],
                    |r| r.get(0),
                )
                .optional()?;
            self.conn.execute(
                "DELETE FROM message_part WHERE mailbox_id=?1 AND uid=?2",
                params![mailbox_id, uid],
            )?;
            self.conn.execute(
                "UPDATE message SET body_text=?3, body_html=?4, raw=?5, has_attachments=?6 WHERE mailbox_id=?1 AND uid=?2",
                params![mailbox_id, uid, text, html, raw, has_attachments],
            )?;
            if let Some(rowid) = rowid {
                self.conn.execute(
                    "UPDATE message_fts SET body=?2 WHERE rowid=?1",
                    params![rowid, text],
                )?;
            }
            Ok(())
        })
    }

    /// Saves the text/HTML body and RFC 822 headers of a large message fetched
    /// via `BODYSTRUCTURE`, together with metadata for deferred attachments so
    /// each attachment can be downloaded on demand.
    pub(crate) fn save_light_body(
        &self,
        mailbox_id: i64,
        uid: u32,
        text: &str,
        html: Option<&str>,
        headers_raw: &[u8],
        parts: &[RemoteAttachment],
    ) -> Result<()> {
        self.in_transaction(|| {
            let has_attachments = !parts.is_empty();
            let rowid: Option<i64> = self
                .conn
                .query_row(
                    "SELECT rowid FROM message WHERE mailbox_id=?1 AND uid=?2",
                    params![mailbox_id, uid],
                    |r| r.get(0),
                )
                .optional()?;
            self.conn.execute(
                "UPDATE message SET body_text=?3, body_html=?4, raw=?5, has_attachments=?6 WHERE mailbox_id=?1 AND uid=?2",
                params![mailbox_id, uid, text, html, headers_raw, has_attachments],
            )?;
            self.conn.execute(
                "DELETE FROM message_part WHERE mailbox_id=?1 AND uid=?2",
                params![mailbox_id, uid],
            )?;
            for p in parts {
                self.conn.execute(
                    "INSERT INTO message_part(mailbox_id, uid, section, name, mime, size, encoding, data)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,NULL)",
                    params![mailbox_id, uid, p.section, p.name, p.mime, p.size, p.encoding],
                )?;
            }
            if let Some(rowid) = rowid {
                self.conn.execute(
                    "UPDATE message_fts SET body=?2 WHERE rowid=?1",
                    params![rowid, text],
                )?;
            }
            Ok(())
        })
    }

    /// Deferred attachments recorded for a message fetched via `BODYSTRUCTURE`.
    pub fn message_parts(&self, account: &Account, folder: &str, uid: u32) -> Result<Vec<RemoteAttachment>> {
        let Some(mailbox_id) = self.find_mailbox_id(account.id, folder)? else {
            return Ok(Vec::new());
        };
        let mut st = self.conn.prepare(
            "SELECT section, name, mime, COALESCE(length(data), size), encoding
             FROM message_part WHERE mailbox_id=?1 AND uid=?2 ORDER BY rowid",
        )?;
        let rows = st.query_map(params![mailbox_id, uid], |r| {
            Ok(RemoteAttachment {
                section: r.get(0)?,
                name: r.get(1)?,
                mime: r.get(2)?,
                size: r.get(3)?,
                encoding: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Cached bytes for a lazily fetched attachment section, if already downloaded.
    pub fn cached_part_data(
        &self,
        account: &Account,
        folder: &str,
        uid: u32,
        section: &str,
    ) -> Result<Option<Vec<u8>>> {
        let Some(mailbox_id) = self.find_mailbox_id(account.id, folder)? else {
            return Ok(None);
        };
        Ok(self
            .conn
            .query_row(
                "SELECT data FROM message_part WHERE mailbox_id=?1 AND uid=?2 AND section=?3",
                params![mailbox_id, uid, section],
                |r| r.get::<_, Option<Vec<u8>>>(0),
            )
            .optional()?
            .flatten())
    }

    pub(crate) fn part_info(
        &self,
        mailbox_id: i64,
        uid: u32,
        section: &str,
    ) -> Result<Option<(String, Option<Vec<u8>>)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT encoding, data FROM message_part WHERE mailbox_id=?1 AND uid=?2 AND section=?3",
                params![mailbox_id, uid, section],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub(crate) fn save_part_data(&self, mailbox_id: i64, uid: u32, section: &str, data: &[u8]) -> Result<()> {
        self.conn.execute(
            "UPDATE message_part SET data=?4, size=?5 WHERE mailbox_id=?1 AND uid=?2 AND section=?3",
            params![mailbox_id, uid, section, data, data.len() as u32],
        )?;
        Ok(())
    }

    /// One account's inbox, newest first. Works with no connection: it only
    /// reads the store.
    pub fn inbox(&self, account: &Account, limit: u32) -> Result<Vec<MessageSummary>> {
        let Some(mailbox_id) = self.find_mailbox_id(account.id, "INBOX")? else {
            return Ok(Vec::new());
        };
        let mut st = self.conn.prepare(&format!(
            "{SUMMARY} WHERE m.mailbox_id=?1 ORDER BY m.date DESC, m.uid DESC LIMIT ?2"
        ))?;
        let rows = st.query_map(params![mailbox_id, limit], row_to_summary)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Every account's inbox merged into one list, newest first.
    pub fn all_inboxes(&self, limit: u32) -> Result<Vec<MessageSummary>> {
        let mut st = self.conn.prepare(&format!(
            "{SUMMARY} WHERE b.name='INBOX' ORDER BY m.date DESC, m.uid DESC LIMIT ?1"
        ))?;
        let rows = st.query_map(params![limit], row_to_summary)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Unread messages across every account's inbox, newest first.
    pub fn unread_inboxes(&self, limit: u32) -> Result<Vec<MessageSummary>> {
        let mut st = self.conn.prepare(&format!(
            "{SUMMARY} WHERE b.name='INBOX' AND m.seen=0 ORDER BY m.date DESC, m.uid DESC LIMIT ?1"
        ))?;
        let rows = st.query_map(params![limit], row_to_summary)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Flagged messages across every account's inbox, newest first.
    pub fn flagged_inboxes(&self, limit: u32) -> Result<Vec<MessageSummary>> {
        let mut st = self.conn.prepare(&format!(
            "{SUMMARY} WHERE b.name='INBOX' AND m.flagged=1 ORDER BY m.date DESC, m.uid DESC LIMIT ?1"
        ))?;
        let rows = st.query_map(params![limit], row_to_summary)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// One message from the local copy of the inbox.
    pub fn message(&self, account: &Account, uid: u32) -> Result<Option<MessageSummary>> {
        self.message_in(account, "INBOX", uid)
    }

    /// One message from the local copy of any folder.
    pub fn message_in(&self, account: &Account, folder: &str, uid: u32) -> Result<Option<MessageSummary>> {
        let Some(mailbox_id) = self.find_mailbox_id(account.id, folder)? else {
            return Ok(None);
        };
        Ok(self
            .conn
            .query_row(
                &format!("{SUMMARY} WHERE m.mailbox_id=?1 AND m.uid=?2"),
                params![mailbox_id, uid],
                row_to_summary,
            )
            .optional()?)
    }

    /// Inbox mail grouped into conversations, newest activity first.
    /// Pass an account to see only its mail, or `None` for all accounts.
    pub fn conversations(&self, account: Option<&Account>, limit: u32) -> Result<Vec<Conversation>> {
        let mut st = self.conn.prepare(
            "SELECT a.name, m.thread_key, COUNT(*), SUM(m.seen = 0), MAX(m.date), MAX(m.flagged), m.mailbox_id
             FROM message m JOIN mailbox b ON b.id = m.mailbox_id JOIN account a ON a.id = b.account_id
             WHERE b.name='INBOX' AND (?1 IS NULL OR a.id = ?1)
             GROUP BY m.mailbox_id, m.thread_key
             ORDER BY MAX(m.date) DESC LIMIT ?2",
        )?;
        let groups = st
            .query_map(params![account.map(|a| a.id), limit], |r| {
                Ok((
                    Conversation {
                        account: r.get(0)?,
                        thread_key: r.get(1)?,
                        subject: String::new(),
                        participants: Vec::new(),
                        count: r.get(2)?,
                        unread: r.get(3)?,
                        latest_date: r.get(4)?,
                        flagged: r.get(5)?,
                    },
                    r.get::<_, i64>(6)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(groups.len());
        let mut members = self.conn.prepare(
            "SELECT subject, CASE WHEN from_name != '' THEN from_name ELSE from_addr END
             FROM message WHERE mailbox_id=?1 AND thread_key=?2 ORDER BY date, uid",
        )?;
        for (mut c, mailbox_id) in groups {
            let rows = members
                .query_map(params![mailbox_id, c.thread_key], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for (subject, who) in rows {
                c.subject = subject;
                c.participants.retain(|p| p != &who);
                c.participants.push(who);
            }
            out.push(c);
        }
        Ok(out)
    }

    /// The messages of one conversation, oldest first: those in the inbox
    /// together with your own replies from the Sent folder.
    pub fn conversation(&self, account: &Account, thread_key: &str) -> Result<Vec<MessageSummary>> {
        self.conversation_in(account, "INBOX", thread_key)
    }

    /// Like `conversation`, for a conversation seen from another folder.
    pub fn conversation_in(&self, account: &Account, folder: &str, thread_key: &str) -> Result<Vec<MessageSummary>> {
        let Some(mailbox_id) = self.find_mailbox_id(account.id, folder)? else {
            return Ok(Vec::new());
        };
        let mut st = self.conn.prepare(&format!(
            "{SUMMARY} WHERE m.thread_key=?2 AND b.account_id=?3 AND (m.mailbox_id=?1 OR b.role='sent')
             ORDER BY m.date, m.uid"
        ))?;
        let rows = st.query_map(params![mailbox_id, thread_key, account.id], row_to_summary)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Finds mail in all accounts by words in the subject, sender or text,
    /// newest first. Every word must match; the last one may be unfinished,
    /// so results appear while typing. Message text is searched once it has
    /// been downloaded.
    ///
    /// Words can be narrowed with `from:`, `to:`, `subject:`, `in:`, `account:`,
    /// `has:attachment`, `is:unread`, `is:read` and `is:flagged` (or `is:starred`),
    /// for example `from:ingrid is:unread has:attachment cabin`.
    pub fn search(&self, words: &str, limit: u32) -> Result<Vec<MessageSummary>> {
        let mut plain: Vec<&str> = Vec::new();
        let mut filters: Vec<(String, String)> = Vec::new();
        for term in words.split_whitespace() {
            match term.split_once(':') {
                Some((key, value))
                    if !value.is_empty()
                        && matches!(
                            key.to_lowercase().as_str(),
                            "from" | "to" | "subject" | "is" | "has" | "in" | "account"
                        ) =>
                {
                    filters.push((key.to_lowercase(), value.to_lowercase()));
                }
                _ => plain.push(term),
            }
        }
        let tokens: Vec<String> = plain
            .join(" ")
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(|w| w.to_string())
            .collect();
        if filters.is_empty() && tokens.is_empty() {
            return Ok(Vec::new());
        }

        let mut clauses: Vec<String> = Vec::new();
        let mut values: Vec<Value> = Vec::new();
        let mut unicode_filters: Vec<(String, String)> = Vec::new();

        if !tokens.is_empty() {
            let query = tokens
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    if i + 1 == tokens.len() {
                        format!("\"{t}\"*")
                    } else {
                        format!("\"{t}\"")
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            clauses.push("m.rowid IN (SELECT rowid FROM message_fts WHERE message_fts MATCH ?)".into());
            values.push(Value::Text(query));
        }

        for (key, value) in filters {
            match key.as_str() {
                "is" => match value.as_str() {
                    "unread" => clauses.push("m.seen = 0".into()),
                    "read" => clauses.push("m.seen = 1".into()),
                    "flagged" | "starred" => clauses.push("m.flagged = 1".into()),
                    _ => {}
                },
                "has" => match value.as_str() {
                    "attachment" | "attachments" => clauses.push("COALESCE(m.has_attachments, 0) = 1".into()),
                    _ => {}
                },
                "from" | "to" | "subject" | "in" | "account" if value.is_ascii() => {
                    let pat = format!("%{}%", escape_like(&value));
                    match key.as_str() {
                        "from" => {
                            clauses.push(
                                "(LOWER(m.from_name) LIKE ? ESCAPE '\\' OR LOWER(m.from_addr) LIKE ? ESCAPE '\\')"
                                    .into(),
                            );
                            values.push(Value::Text(pat.clone()));
                            values.push(Value::Text(pat));
                        }
                        "to" => {
                            clauses.push("LOWER(COALESCE(m.recipients, '')) LIKE ? ESCAPE '\\'".into());
                            values.push(Value::Text(pat));
                        }
                        "subject" => {
                            clauses.push("LOWER(m.subject) LIKE ? ESCAPE '\\'".into());
                            values.push(Value::Text(pat));
                        }
                        "in" => {
                            clauses.push("LOWER(b.name) LIKE ? ESCAPE '\\'".into());
                            values.push(Value::Text(pat));
                        }
                        "account" => {
                            clauses.push("LOWER(a.name) LIKE ? ESCAPE '\\'".into());
                            values.push(Value::Text(pat));
                        }
                        _ => {}
                    }
                }
                _ => unicode_filters.push((key, value)),
            }
        }

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };
        let sql_limit = if unicode_filters.is_empty() {
            limit as i64
        } else {
            (limit as i64).saturating_mul(20).max(5000)
        };
        values.push(Value::Integer(sql_limit));

        let mut st = self.conn.prepare(&format!(
            "{SUMMARY}{where_sql} ORDER BY m.date DESC, m.uid DESC LIMIT ?"
        ))?;
        let rows = st.query_map(params_from_iter(values), row_to_summary)?;
        let results: Vec<MessageSummary> = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        if unicode_filters.is_empty() {
            return Ok(results);
        }
        Ok(results
            .into_iter()
            .filter(|m| {
                unicode_filters.iter().all(|(key, value)| match key.as_str() {
                    "from" => m.from_name.to_lowercase().contains(value) || m.from_addr.to_lowercase().contains(value),
                    "to" => m.to.to_lowercase().contains(value),
                    "subject" => m.subject.to_lowercase().contains(value),
                    "in" => m.folder.to_lowercase().contains(value) || crate::names::decode(&m.folder).to_lowercase().contains(value),
                    "account" => m.account.to_lowercase().contains(value),
                    _ => true,
                })
            })
            .take(limit as usize)
            .collect())
    }

    pub fn unread_count(&self, account: &Account) -> Result<u32> {
        let Some(mailbox_id) = self.find_mailbox_id(account.id, "INBOX")? else {
            return Ok(0);
        };
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM message WHERE mailbox_id=?1 AND seen=0",
            params![mailbox_id],
            |r| r.get(0),
        )?)
    }

    /// The saved copy of a message body, if it has been downloaded.
    pub fn body(&self, account: &Account, uid: u32) -> Result<Option<MessageBody>> {
        self.body_in(account, "INBOX", uid)
    }

    /// The saved body of the message a summary stands for.
    pub fn body_of(&self, m: &MessageSummary) -> Result<Option<MessageBody>> {
        match self.account(&m.account)? {
            Some(account) => self.body_in(&account, &m.folder, m.uid),
            None => Ok(None),
        }
    }

    /// The saved copy of a message body in any folder.
    pub fn body_in(&self, account: &Account, folder: &str, uid: u32) -> Result<Option<MessageBody>> {
        let Some(mailbox_id) = self.find_mailbox_id(account.id, folder)? else {
            return Ok(None);
        };
        Ok(self
            .conn
            .query_row(
                "SELECT body_text, body_html, raw FROM message
                 WHERE mailbox_id=?1 AND uid=?2 AND raw IS NOT NULL",
                params![mailbox_id, uid],
                |r| {
                    Ok(MessageBody {
                        text: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        html: r.get(1)?,
                        raw: r.get(2)?,
                    })
                },
            )
            .optional()?)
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
        ("draft", "refs", "TEXT"),
        ("draft", "bcc", "TEXT"),
        ("draft", "html", "TEXT"),
        ("outbox", "bcc", "TEXT"),
        ("outbox", "html", "TEXT"),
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
        oauth: r.get::<_, Option<String>>(11)?.as_deref() == Some("oauth2"),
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

/// Sample mail for trying the app without an account or a connection.
#[cfg(feature = "demo")]
impl Store {
    /// Fills an empty store with two made-up accounts and a few messages,
    /// dated so the newest arrived a few minutes before `now` (Unix time).
    pub fn fill_with_demo_mail(&self, now: i64) -> Result<()> {
        if !self.accounts()?.is_empty() {
            return Ok(());
        }
        let day = 86_400;
        let base = now - 10 * 3600 - 20 * 60;
        let icloud = self.add_account("iCloud", "imap.example.test", 993, "you@example.test", Security::Tls)?;
        let gmail = self.add_account("Gmail", "imap.example.test", 993, "you@example.test", Security::Tls)?;
        let a = self.mailbox_id(icloud.id, "INBOX")?;
        let b = self.mailbox_id(gmail.id, "INBOX")?;
        #[allow(clippy::type_complexity)]
        let mail: [(i64, u32, &str, &str, &str, i64, bool, bool, Option<&str>, &str); 8] = [
            (a, 1, "Cabin weekend, final plan", "Ingrid Solheim", "ingrid@example.test", base + 9 * 3600 + 42 * 60, false, true, None,
             "Hi all,\n\nThe cabin is booked from Friday to Sunday. Check-in is at 4, and the host leaves the key in the lockbox by the side door.\n\nMateo is bringing the food for Saturday. Priya, could you bring the board games? If you can bring firewood, that would be great.\n\nSee you Friday,\nIngrid"),
            (a, 2, "Re: Cabin weekend, final plan", "Priya Nair", "priya@example.test", base + 10 * 3600 + 5 * 60, false, false, Some("m1@example.test"),
             "I can bring the board games, and I have room for one more in the car if anyone needs a ride."),
            (a, 3, "Re: Build fails on the new runner", "Mateo Rivera", "mateo@example.test", base + 8 * 3600 + 15 * 60, false, false, None,
             "Found it. The cache key was stale, so the runner kept restoring last week's dependencies. I have pushed a fix; could you re-run the pipeline when you get a moment?"),
            (b, 1, "Your hold is ready for pickup", "City Library", "library@example.test", base + 7 * 3600, true, false, None,
             "The book you asked for is waiting at the front desk. We will keep it for you until next Friday."),
            (a, 4, "Lunch next week?", "Jonas Weber", "jonas@example.test", base - 4 * day + 16 * 3600, true, false, None,
             "Hi,\n\nI am in town Wednesday through Friday. I sent an invite for lunch on Wednesday, but any of those days work for me if another is better.\n\nJonas"),
            (b, 2, "Minutes from Tuesday", "Harbour Cycling Club", "club@example.test", base - 3 * day + 19 * 3600, true, false, None,
             "Thanks to everyone who came. The spring ride calendar is attached, and we still need two volunteers for the March repair day."),
            (b, 3, "Receipt for your order", "Corner Bookshop", "orders@example.test", base - 5 * day + 11 * 3600, true, false, None,
             "Thank you for your order. It will be ready to collect from Thursday."),
            (a, 5, "Photos from the hike", "Priya Nair", "priya@example.test", base - 6 * day + 20 * 3600, true, true, None,
             "Finally sorted through them. The one from the ridge came out better than I expected."),
        ];
        for (mailbox, uid, subject, name, addr, date, seen, flagged, reply_to, body) in mail {
            let id = format!("m{uid}@{}", if mailbox == a { "example.test" } else { "example.org" });
            let thread = reply_to.map(|s| s.to_string()).unwrap_or_else(|| id.clone());
            self.insert_message(mailbox, uid, subject, name, addr, date, seen, flagged, body.len() as u32, Some(&id), &thread, "you@example.test")?;
            if mailbox == a && uid == 4 {
                let raw = format!(
                    "From: {name} <{addr}>\r\n\
                     To: you@example.test\r\n\
                     Subject: {subject}\r\n\
                     Message-ID: <{id}>\r\n\
                     MIME-Version: 1.0\r\n\
                     Content-Type: multipart/mixed; boundary=\"hato-demo-cal\"\r\n\r\n\
                     --hato-demo-cal\r\n\
                     Content-Type: text/plain; charset=utf-8\r\n\r\n\
                     {body}\r\n\
                     --hato-demo-cal\r\n\
                     Content-Type: text/calendar; charset=utf-8; method=REQUEST; name=\"invite.ics\"\r\n\
                     Content-Disposition: attachment; filename=\"invite.ics\"\r\n\r\n\
                     BEGIN:VCALENDAR\r\n\
                     VERSION:2.0\r\n\
                     PRODID:-//Hato//Demo//EN\r\n\
                     METHOD:REQUEST\r\n\
                     BEGIN:VEVENT\r\n\
                     UID:lunch-jonas@example.test\r\n\
                     DTSTART:20261223T123000\r\n\
                     DTEND:20261223T133000\r\n\
                     SUMMARY:Lunch with Jonas\r\n\
                     LOCATION:Café Nord\r\n\
                     ORGANIZER;CN=\"Jonas Weber\":mailto:jonas@example.test\r\n\
                     END:VEVENT\r\n\
                     END:VCALENDAR\r\n\
                     --hato-demo-cal--\r\n"
                );
                self.save_body(mailbox, uid, body, None, raw.as_bytes())?;
            } else {
                self.save_body(mailbox, uid, body, None, body.as_bytes())?;
            }
            self.mark_synced(mailbox, base + 10 * 3600)?;
        }
        Ok(())
    }
}
