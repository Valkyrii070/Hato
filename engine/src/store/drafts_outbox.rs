//! Local drafts, draft attachments, server-draft cleanup queue, and the offline Outbox.

use super::{Account, Draft, MessageSummary, OutboxItem, Role, Store};
use crate::error::Result;
use rusqlite::{params, OptionalExtension};

impl Store {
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


    // ----- the outbox -----

    /// Puts a message in the outbox, to be sent when there is a connection.
    pub fn queue_outgoing(&self, account_name: &str, out: &crate::send::Outgoing, now: i64) -> Result<i64> {
        self.queue_outgoing_at(account_name, out, now, None)
    }

    /// Puts a message in the outbox, optionally scheduled for a future Unix timestamp (`send_at`).
    pub fn queue_outgoing_at(
        &self,
        account_name: &str,
        out: &crate::send::Outgoing,
        now: i64,
        send_at: Option<i64>,
    ) -> Result<i64> {
        self.in_transaction(|| {
            self.conn.execute(
                "INSERT INTO outbox(account, recipients, cc, subject, body, in_reply_to, created, refs, bcc, html, send_at, from_addr, from_name, reply_to)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
                params![
                    account_name,
                    out.to.join("\n"),
                    out.cc.join("\n"),
                    out.subject,
                    out.body,
                    out.in_reply_to,
                    now,
                    out.references.join("\n"),
                    out.bcc.join("\n"),
                    out.html,
                    send_at,
                    out.from_addr,
                    out.from_name,
                    out.reply_to,
                ],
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
            let prev_send_at: Option<i64> = self
                .conn
                .query_row("SELECT send_at FROM outbox WHERE id=?1", params![id], |r| r.get(0))
                .optional()?
                .flatten();
            self.remove_outgoing(id)?;
            self.queue_outgoing_at(account_name, out, now, prev_send_at)
        })
    }

    /// How many messages are waiting in the outbox, without loading attachments.
    pub fn outbox_count(&self) -> Result<u32> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0))?)
    }

    /// How many outbox messages are ready to send right now (`send_at IS NULL OR send_at <= now`).
    pub fn due_outbox_count(&self, now: i64) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM outbox WHERE send_at IS NULL OR send_at <= ?1",
            params![now],
            |r| r.get(0),
        )?)
    }

    /// Messages waiting to be sent, oldest first.
    pub fn outbox(&self) -> Result<Vec<OutboxItem>> {
        let lines = |s: String| -> Vec<String> {
            s.split('\n').filter(|p| !p.is_empty()).map(|p| p.to_string()).collect()
        };
        let mut st = self.conn.prepare(
            "SELECT id, account, recipients, cc, subject, body, in_reply_to, created, error,
                    COALESCE(refs, ''), COALESCE(bcc, ''), html, send_at, from_addr, from_name, reply_to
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
                        from_addr: r.get(13)?,
                        from_name: r.get(14)?,
                        reply_to: r.get(15)?,
                    },
                    created: r.get(7)?,
                    send_at: r.get(12)?,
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

    // ----- Remind Me follow-up reminders -----

    /// Sets or updates a follow-up reminder for a message at `remind_at` (Unix time).
    pub fn set_reminder(&self, account: &str, folder: &str, uid: u32, remind_at: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO reminder (account, folder, uid, remind_at, notified) VALUES (?1, ?2, ?3, ?4, 0)
             ON CONFLICT(account, folder, uid) DO UPDATE SET remind_at=excluded.remind_at, notified=0",
            params![account, folder, uid, remind_at],
        )?;
        Ok(())
    }

    /// Clears any reminder set on a message.
    pub fn clear_reminder(&self, account: &str, folder: &str, uid: u32) -> Result<()> {
        self.conn.execute(
            "DELETE FROM reminder WHERE account=?1 AND folder=?2 AND uid=?3",
            params![account, folder, uid],
        )?;
        Ok(())
    }

    /// Returns the scheduled `remind_at` Unix timestamp for a message, if any.
    pub fn reminder_for(&self, account: &str, folder: &str, uid: u32) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT remind_at FROM reminder WHERE account=?1 AND folder=?2 AND uid=?3",
                params![account, folder, uid],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Number of active reminders whose message is still in the store.
    pub fn reminder_total(&self) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM reminder r
             JOIN account a ON a.name = r.account
             JOIN mailbox b ON b.account_id = a.id AND b.name = r.folder
             JOIN message m ON m.mailbox_id = b.id AND m.uid = r.uid",
            [],
            |r| r.get(0),
        )?)
    }

    /// Messages with an active reminder, soonest (or most overdue) first.
    pub fn reminded_messages(&self, limit: u32) -> Result<Vec<(MessageSummary, i64)>> {
        let mut st = self.conn.prepare(&format!(
            "{} JOIN reminder r ON r.account = a.name AND r.folder = b.name AND r.uid = m.uid
             ORDER BY r.remind_at ASC, m.date DESC LIMIT ?1",
            super::SUMMARY.replace(
                "COALESCE(m.has_attachments, 0)",
                "COALESCE(m.has_attachments, 0), r.remind_at"
            )
        ))?;
        let rows = st.query_map(params![limit], |r| Ok((super::row_to_summary(r)?, r.get::<_, i64>(16)?)))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Marks any due unnotified reminders (`remind_at <= now`) as notified and
    /// returns their messages so the app can fire desktop notifications once.
    pub fn take_due_reminders(&self, now: i64) -> Result<Vec<MessageSummary>> {
        self.in_transaction(|| {
            let mut st = self.conn.prepare(&format!(
                "{} JOIN reminder r ON r.account = a.name AND r.folder = b.name AND r.uid = m.uid
                 WHERE r.notified = 0 AND r.remind_at <= ?1
                 ORDER BY r.remind_at ASC",
                super::SUMMARY
            ))?;
            let due: Vec<MessageSummary> = st
                .query_map(params![now], super::row_to_summary)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for m in &due {
                self.conn.execute(
                    "UPDATE reminder SET notified = 1 WHERE account=?1 AND folder=?2 AND uid=?3",
                    params![m.account, m.folder, m.uid],
                )?;
            }
            Ok(due)
        })
    }
}
