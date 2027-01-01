//! Message headers, bodies, lazy attachment parts, conversations, and FTS5 search.

use super::{
    escape_like, row_to_summary, Account, Conversation, MessageBody, MessageSummary, RemoteAttachment, Store, SUMMARY,
};
use crate::error::Result;
use rusqlite::{params, params_from_iter, types::Value, OptionalExtension};

impl Store {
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
            self.conn.execute(
                "DELETE FROM reminder WHERE uid=?2 AND (account, folder) = (
                     SELECT a.name, b.name FROM mailbox b JOIN account a ON a.id=b.account_id WHERE b.id=?1
                 )",
                params![mailbox_id, uid],
            )?;
            self.hide_message(mailbox_id, uid)
        })
    }

    /// A queued move hides the message but keeps its reminder until the
    /// server confirms the move. Undo or a refusal can still restore it.
    pub(super) fn hide_message(&self, mailbox_id: i64, uid: u32) -> Result<()> {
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

    /// Read only the part belonging to the displayed message. The user may
    /// have opened a save dialog just before the server replaced this UID.
    pub fn cached_part_of(&self, m: &MessageSummary, section: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.conn.query_row(
            "SELECT p.data FROM message_part p
             JOIN message m ON m.mailbox_id=p.mailbox_id AND m.uid=p.uid
             JOIN mailbox b ON m.mailbox_id=b.id JOIN account a ON b.account_id=a.id
             WHERE a.name=?1 AND b.name=?2 AND m.uid=?3
               AND m.message_id IS ?4 AND m.from_addr=?5 AND m.date=?6
               AND m.subject=?7 AND m.size=?8 AND p.section=?9 AND p.data IS NOT NULL",
            params![m.account, m.folder, m.uid, m.message_id, m.from_addr, m.date, m.subject, m.size, section],
            |r| r.get(0),
        ).optional()?)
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

    /// Inbox messages from pinned VIP senders across every account, newest first.
    pub fn vip_inboxes(&self, limit: u32) -> Result<Vec<MessageSummary>> {
        let mut st = self.conn.prepare(&format!(
            "{SUMMARY} WHERE b.name='INBOX' AND lower(m.from_addr) IN (SELECT address FROM vip)
             ORDER BY m.date DESC, m.uid DESC LIMIT ?1"
        ))?;
        let rows = st.query_map(params![limit], row_to_summary)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Inbox messages dated on or after `since_unix` across every account, newest first.
    pub fn today_inboxes(&self, since_unix: i64, limit: u32) -> Result<Vec<MessageSummary>> {
        let mut st = self.conn.prepare(&format!(
            "{SUMMARY} WHERE b.name='INBOX' AND m.date >= ?1 ORDER BY m.date DESC, m.uid DESC LIMIT ?2"
        ))?;
        let rows = st.query_map(params![since_unix, limit], row_to_summary)?;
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

    /// True while this selection still identifies the same message. Flags
    /// and cached body state may change without invalidating the selection.
    pub fn is_current_message(&self, m: &MessageSummary) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM message m
             JOIN mailbox b ON m.mailbox_id=b.id JOIN account a ON b.account_id=a.id
             WHERE a.name=?1 AND b.name=?2 AND m.uid=?3
               AND m.message_id IS ?4 AND m.from_addr=?5 AND m.date=?6
               AND m.subject=?7 AND m.size=?8)",
            params![m.account, m.folder, m.uid, m.message_id, m.from_addr, m.date, m.subject, m.size],
            |r| r.get(0),
        )?)
    }

    /// The saved body of the message a summary stands for.
    pub fn body_of(&self, m: &MessageSummary) -> Result<Option<MessageBody>> {
        // The reader may still hold an older summary after a mailbox
        // reset. Check its identity and load the body in the same statement.
        Ok(self.conn.query_row(
            "SELECT m.body_text, m.body_html, m.raw FROM message m
             JOIN mailbox b ON m.mailbox_id=b.id JOIN account a ON b.account_id=a.id
             WHERE a.name=?1 AND b.name=?2 AND m.uid=?3 AND m.raw IS NOT NULL
               AND m.message_id IS ?4 AND m.from_addr=?5 AND m.date=?6
               AND m.subject=?7 AND m.size=?8",
            params![m.account, m.folder, m.uid, m.message_id, m.from_addr, m.date, m.subject, m.size],
            stored_body,
        ).optional()?)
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
                stored_body,
            )
            .optional()?)
    }
}

fn stored_body(r: &rusqlite::Row<'_>) -> rusqlite::Result<MessageBody> {
    Ok(MessageBody {
        text: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
        html: r.get(1)?,
        raw: r.get(2)?,
    })
}
