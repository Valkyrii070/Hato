//! The local store: one SQLite file holding accounts and their mail.

use crate::error::{Error, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

/// How the connection to the server is protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security {
    /// TLS from the first byte (port 993). The only choice for real servers.
    Tls,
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
}

#[derive(Debug, Clone)]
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
}

#[derive(Debug, Clone)]
pub struct MessageBody {
    pub text: String,
    pub html: Option<String>,
    pub raw: Vec<u8>,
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
  body_text TEXT,
  body_html TEXT,
  raw BLOB,
  PRIMARY KEY (mailbox_id, uid)
);
CREATE INDEX IF NOT EXISTS message_by_date ON message(mailbox_id, date DESC);
";

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        Ok(Store { conn })
    }

    pub fn open_in_memory() -> Result<Store> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        Ok(Store { conn })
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
            Security::PlainLocalOnly => "plain-local",
        };
        self.conn.execute(
            "INSERT INTO account(name, host, port, username, security) VALUES (?1,?2,?3,?4,?5)",
            params![name, host, port, username, sec],
        )?;
        self.account(name)?
            .ok_or_else(|| Error::Other("account was not saved".into()))
    }

    pub fn account(&self, name: &str) -> Result<Option<Account>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, name, host, port, username, security, smtp_host, smtp_port, smtp_security, from_addr, from_name FROM account WHERE name=?1",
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

    pub fn accounts(&self) -> Result<Vec<Account>> {
        let mut st = self
            .conn
            .prepare("SELECT id, name, host, port, username, security, smtp_host, smtp_port, smtp_security, from_addr, from_name FROM account ORDER BY name")?;
        let rows = st.query_map([], row_to_account)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    // ----- mailboxes -----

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
        let id = self.mailbox_id(account.id, "INBOX")?;
        Ok(self.conn.query_row(
            "SELECT last_sync FROM mailbox WHERE id=?1",
            params![id],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn clear_mailbox(&self, mailbox_id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM message WHERE mailbox_id=?1", params![mailbox_id])?;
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
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO message
             (mailbox_id, uid, subject, from_name, from_addr, date, seen, flagged, size, message_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![mailbox_id, uid, subject, from_name, from_addr, date, seen, flagged, size, message_id],
        )?;
        Ok(())
    }

    pub(crate) fn set_flags(&self, mailbox_id: i64, uid: u32, seen: bool, flagged: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE message SET seen=?3, flagged=?4 WHERE mailbox_id=?1 AND uid=?2",
            params![mailbox_id, uid, seen, flagged],
        )?;
        Ok(())
    }

    pub(crate) fn remove_message(&self, mailbox_id: i64, uid: u32) -> Result<()> {
        self.conn.execute(
            "DELETE FROM message WHERE mailbox_id=?1 AND uid=?2",
            params![mailbox_id, uid],
        )?;
        Ok(())
    }

    pub(crate) fn save_body(
        &self,
        mailbox_id: i64,
        uid: u32,
        text: &str,
        html: Option<&str>,
        raw: &[u8],
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE message SET body_text=?3, body_html=?4, raw=?5 WHERE mailbox_id=?1 AND uid=?2",
            params![mailbox_id, uid, text, html, raw],
        )?;
        Ok(())
    }

    /// Newest first. Works with no connection: it only reads the store.
    pub fn inbox(&self, account: &Account, limit: u32) -> Result<Vec<MessageSummary>> {
        let mailbox_id = self.mailbox_id(account.id, "INBOX")?;
        let mut st = self.conn.prepare(
            "SELECT uid, subject, from_name, from_addr, date, seen, flagged, size, raw IS NOT NULL, message_id
             FROM message WHERE mailbox_id=?1 ORDER BY date DESC, uid DESC LIMIT ?2",
        )?;
        let rows = st.query_map(params![mailbox_id, limit], row_to_summary)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// One message from the local copy of the inbox.
    pub fn message(&self, account: &Account, uid: u32) -> Result<Option<MessageSummary>> {
        let mailbox_id = self.mailbox_id(account.id, "INBOX")?;
        Ok(self
            .conn
            .query_row(
                "SELECT uid, subject, from_name, from_addr, date, seen, flagged, size, raw IS NOT NULL, message_id
                 FROM message WHERE mailbox_id=?1 AND uid=?2",
                params![mailbox_id, uid],
                row_to_summary,
            )
            .optional()?)
    }

    pub fn unread_count(&self, account: &Account) -> Result<u32> {
        let mailbox_id = self.mailbox_id(account.id, "INBOX")?;
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM message WHERE mailbox_id=?1 AND seen=0",
            params![mailbox_id],
            |r| r.get(0),
        )?)
    }

    /// The saved copy of a message body, if it has been downloaded.
    pub fn body(&self, account: &Account, uid: u32) -> Result<Option<MessageBody>> {
        let mailbox_id = self.mailbox_id(account.id, "INBOX")?;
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
    ] {
        if !cols.iter().any(|c| c == name) {
            conn.execute_batch(&format!("ALTER TABLE account ADD COLUMN {name} {kind};"))?;
        }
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
        security: if sec == "plain-local" {
            Security::PlainLocalOnly
        } else {
            Security::Tls
        },
        smtp,
    })
}

pub(crate) fn is_loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}
