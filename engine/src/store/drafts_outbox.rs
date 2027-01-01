//! Local drafts, draft attachments, server-draft cleanup queue, and the offline Outbox.

use super::{Account, Draft, MessageSummary, OutboxClaim, OutboxItem, Role, Store};
use crate::error::Result;
use rusqlite::{params, OptionalExtension};

impl Store {
    // ----- drafts -----

    /// Detect a stale editor before presenting recovery options. Writes check
    /// again inside their own transactions so this preview need not hold a lock.
    pub fn draft_is_current(&self, d: &Draft) -> Result<bool> {
        if d.id != 0 {
            return Ok(self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM draft WHERE id=?1 AND revision=?2)",
                params![d.id, d.revision], |r| r.get(0),
            )?);
        }
        // Two windows may open the same server draft before its first auto-save.
        // Once sync retires its deletion record the original must still exist
        // in this account's Drafts folder. Standalone offline stores have none.
        let Some(origin) = &d.origin_id else { return Ok(true) };
        Ok(self.conn.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM draft WHERE account=?1 AND (origin_id=?2 OR remote_id=?2))
             AND NOT EXISTS(SELECT 1 FROM draft_gone WHERE account=?1 AND message_id=?2)
             AND ((SELECT last_id FROM account_sequence WHERE singleton=1)=0 OR EXISTS(
                 SELECT 1 FROM account a JOIN mailbox b ON b.account_id=a.id
                 JOIN message m ON m.mailbox_id=b.id
                 WHERE a.name=?1 AND b.role=?3 AND m.message_id=?2))",
            params![d.account, origin, Role::Drafts.as_str()], |r| r.get(0),
        )?)
    }

    pub(super) fn check_draft(&self, d: &Draft) -> Result<()> {
        if !self.draft_is_current(d)? {
            return Err(crate::Error::Other(
                "Draft changed or removed. Close this window to save your changes as a copy.".into(),
            ));
        }
        Ok(())
    }

    /// Saves a draft and returns its id. A draft with id 0 is saved as new.
    /// For another edit, reload the draft or increment its revision after an update.
    pub fn save_draft(&self, d: &Draft, now: i64) -> Result<i64> {
        self.in_transaction(|| {
            self.check_mail_owner(&d.account)?;
            if d.id == 0 {
                // A late upload must never claim a different draft after deletion.
                let id: i64 = self.conn.query_row(
                    "UPDATE draft_sequence SET last_id=MAX(last_id, COALESCE((SELECT MAX(id) FROM draft), 0))+1
                     WHERE singleton=1 RETURNING last_id",
                    [], |r| r.get(0),
                )?;
                self.conn.execute(
                    "INSERT INTO draft(id, account, recipients, cc, subject, body, in_reply_to, updated, refs, origin_id, dirty, bcc, html, from_addr)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,1,?11,?12,?13)",
                    params![id, d.account, d.to, d.cc, d.subject, d.body, d.in_reply_to, now, d.references.join("\n"), d.origin_id, d.bcc, d.html, d.from_addr],
                )?;
                return Ok(id);
            }
            self.check_draft(d)?;
            // Moving a draft changes the account responsible for uploading it.
            // Only the old account can clean up the engine's prior upload.
            // Leave the original written by another device on its own server.
            self.conn.execute(
                "INSERT INTO draft_gone(account, message_id)
                 SELECT account, remote_id FROM draft WHERE id=?1 AND account<>?2 AND remote_id IS NOT NULL",
                params![d.id, d.account],
            )?;
            let changed = self.conn.execute(
                "UPDATE draft SET account=?2, recipients=?3, cc=?4, subject=?5, body=?6, in_reply_to=?7, updated=?8, refs=?9, dirty=1, revision=revision+1, bcc=?10, html=?11, from_addr=?12,
                 remote_id=CASE WHEN account=?2 THEN remote_id END, origin_id=CASE WHEN account=?2 THEN origin_id END
                 WHERE id=?1",
                params![d.id, d.account, d.to, d.cc, d.subject, d.body, d.in_reply_to, now, d.references.join("\n"), d.bcc, d.html, d.from_addr],
            )?;
            if changed == 0 {
                return Err(crate::Error::Other("This draft no longer exists. Save a new copy.".into()));
            }
            Ok(d.id)
        })
    }

    /// Saves a draft together with its attached files atomically.
    pub fn save_draft_with_attachments(
        &self,
        d: &Draft,
        attachments: &[crate::send::Attachment],
        now: i64,
    ) -> Result<i64> {
        self.in_transaction(|| {
            if d.id == 0 {
                self.check_draft(d)?;
            }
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

    /// Never load new attachments into a composer displaying an older draft.
    pub fn draft_files_for_edit(&self, d: &Draft) -> Result<Vec<crate::Attachment>> {
        self.in_transaction(|| {
            self.check_draft(d)?;
            self.draft_attachments(d.id)
        })
    }

    /// Discard only the copy still owned by this editor.
    pub fn discard_draft(&self, d: &Draft) -> Result<()> {
        self.in_transaction(|| {
            self.check_draft(d)?;
            self.delete_draft(d.id)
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
        Ok(self.drafts_where(None)?.into_iter().map(|(draft, _)| draft).collect())
    }

    /// The account's drafts that have changed since they were last uploaded.
    pub(crate) fn changed_drafts(&self, account_name: &str) -> Result<Vec<(Draft, i64)>> {
        self.drafts_where(Some(account_name))
    }

    /// Never combine an earlier snapshot with files attached by a later edit.
    pub(crate) fn upload_files(&self, id: i64, revision: i64) -> Result<Option<Vec<crate::Attachment>>> {
        self.in_transaction(|| {
            let current: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM draft WHERE id=?1 AND revision=?2 AND dirty=1)",
                params![id, revision], |r| r.get(0),
            )?;
            current.then(|| self.draft_attachments(id)).transpose()
        })
    }

    /// A late APPEND response can only mark the exact revision uploaded.
    /// Keep any newer edit dirty, and clean up the obsolete upload instead.
    pub(crate) fn draft_uploaded_replacing(
        &self,
        draft: &Draft,
        revision: i64,
        remote_id: &str,
    ) -> Result<()> {
        self.in_transaction(|| {
            let applied = self.conn.execute(
                "UPDATE draft SET remote_id=?2, dirty=0
                 WHERE id=?1 AND revision=?3 AND account=?4 AND dirty=1",
                params![draft.id, remote_id, revision, draft.account],
            )?;
            let obsolete = if applied == 0 { Some(remote_id) } else { draft.remote_id.as_deref() };
            if let Some(old) = obsolete {
                self.conn.execute(
                    "INSERT INTO draft_gone(account, message_id) VALUES (?1,?2)",
                    params![draft.account, old],
                )?;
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


    fn drafts_where(&self, only_changed_of: Option<&str>) -> Result<Vec<(Draft, i64)>> {
        let mut st = self.conn.prepare(
            "SELECT id, account, recipients, cc, subject, body, in_reply_to, updated, COALESCE(refs, ''),
                    remote_id, origin_id, COALESCE(bcc, ''), html, from_addr, revision
             FROM draft WHERE ?1 IS NULL OR (account = ?1 AND dirty = 1) ORDER BY updated DESC, id DESC",
        )?;
        let rows = st.query_map(params![only_changed_of], |r| {
            let draft = Draft {
                id: r.get(0)?,
                revision: r.get(14)?,
                account: r.get(1)?,
                to: r.get(2)?,
                cc: r.get(3)?,
                subject: r.get(4)?,
                body: r.get(5)?,
                html: r.get(12)?,
                from_addr: r.get(13)?,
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
            };
            let revision = draft.revision;
            Ok((draft, revision))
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
            // A normal SQLite rowid can be reused as soon as the queue drains.
            // An older editor must never address a newer message by that id.
            let id = self.conn.query_row(
                "UPDATE outbox_sequence SET last_id=MAX(last_id, COALESCE((SELECT MAX(id) FROM outbox), 0))+1
                 WHERE singleton=1 RETURNING last_id",
                [],
                |r| r.get(0),
            )?;
            self.insert_outgoing(id, account_name, out, now, send_at)
        })
    }

    fn insert_outgoing(
        &self,
        id: i64,
        account_name: &str,
        out: &crate::send::Outgoing,
        now: i64,
        send_at: Option<i64>,
    ) -> Result<i64> {
        self.check_mail_owner(account_name)?;
        // Rows store one mailbox per line. Never split a malformed recipient
        // into extra delivery targets when the dispatcher reopens the row.
        if out.to.iter().chain(&out.cc).chain(&out.bcc).any(|a| a.contains(['\r', '\n'])) {
            return Err(crate::Error::Other("An email address contains a line break.".into()));
        }
        // Freeze the primary sender as well as aliases. Otherwise a scheduled
        // message silently follows a later change to the account's From address.
        self.conn.execute(
            "INSERT INTO outbox(id, account, recipients, cc, subject, body, in_reply_to, created, refs, bcc, html, send_at, from_addr, from_name, reply_to)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,
                     COALESCE(?13, (SELECT from_addr FROM account WHERE name=?2)),?14,?15)",
            params![
                id,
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
        for (i, a) in out.attachments.iter().enumerate() {
            self.conn.execute(
                "INSERT INTO outbox_file(outbox_id, position, name, mime, data) VALUES (?1,?2,?3,?4,?5)",
                params![id, i as i64, a.name, a.mime, a.data],
            )?;
        }
        Ok(id)
    }

    /// Updates a waiting message without changing its scheduled time.
    pub fn replace_outgoing(&self, id: i64, account_name: &str, out: &crate::send::Outgoing, now: i64) -> Result<i64> {
        self.in_transaction(|| {
            let previous = self.conn.query_row("SELECT send_at FROM outbox WHERE id=?1", [id], |r| r.get(0))
                .optional()?
                .ok_or_else(|| crate::Error::Other("This message has already left the Outbox".into()))?;
            self.replace_outgoing_at(id, account_name, out, now, previous)
        })
    }

    /// Replaces content, attachments and schedule atomically, clearing earlier failures.
    /// An editor that lost the race to a delivery cannot recreate the old message.
    pub fn replace_outgoing_at(
        &self,
        id: i64,
        account_name: &str,
        out: &crate::send::Outgoing,
        now: i64,
        send_at: Option<i64>,
    ) -> Result<i64> {
        self.in_transaction(|| {
            self.remove_outgoing(id)?;
            self.insert_outgoing(id, account_name, out, now, send_at)
        })
    }

    /// How many messages are waiting in the outbox, without loading attachments.
    pub fn outbox_count(&self) -> Result<u32> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0))?)
    }

    /// How many messages the automatic sender may try now.
    pub fn due_outbox_count(&self, now: i64) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM outbox WHERE error IS NULL AND claim_until IS NULL
             AND (retry_at IS NULL OR retry_at<=?1) AND (send_at IS NULL OR send_at<=?1)",
            params![now],
            |r| r.get(0),
        )?)
    }

    /// Messages waiting to be sent, oldest first.
    pub fn outbox(&self) -> Result<Vec<OutboxItem>> {
        self.load_outgoing(None)
    }

    pub(super) fn load_outgoing(&self, id: Option<i64>) -> Result<Vec<OutboxItem>> {
        let lines = |s: String| -> Vec<String> {
            s.split('\n').filter(|p| !p.is_empty()).map(|p| p.to_string()).collect()
        };
        let mut st = self.conn.prepare(
            "SELECT id, account, recipients, cc, subject, body, in_reply_to, created, error,
                    COALESCE(refs, ''), COALESCE(bcc, ''), html, send_at, from_addr, from_name, reply_to
             FROM outbox WHERE id BETWEEN ?1 AND ?2 ORDER BY id",
        )?;
        let mut items = st
            .query_map([id.unwrap_or(i64::MIN), id.unwrap_or(i64::MAX)], |r| {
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

    /// Removes a message and its cascading attachments unless SMTP already owns it.
    pub fn remove_outgoing(&self, id: i64) -> Result<()> {
        let changed = self.conn.execute(
            "DELETE FROM outbox WHERE id=?1 AND (claim_until IS NULL OR claim_until<=unixepoch())",
            [id],
        )?;
        if changed == 0 {
            return Err(crate::Error::Other(
                "This message is being sent or has already left the Outbox".into(),
            ));
        }
        Ok(())
    }

    /// Only snapshot ids. The content and schedule may change during an earlier send.
    pub(crate) fn outgoing_ids(&self, account: &str, only: Option<i64>) -> Result<Vec<i64>> {
        let mut query = self.conn.prepare(
            "SELECT id FROM outbox WHERE account=?1 AND (?2 IS NULL OR id=?2) ORDER BY id",
        )?;
        let ids = query.query_map(params![account, only], |r| r.get(0))?;
        Ok(ids.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Take ownership and read the current content in the same transaction. Never hold
    /// a DB lock across network I/O. An interrupted attempt may have been accepted by
    /// SMTP, so even an expired claim requires manual review before another attempt.
    pub(crate) fn claim_outgoing(
        &self,
        id: i64,
        account: &Account,
        now: i64,
        until: i64,
        manual: bool,
    ) -> Result<OutboxClaim> {
        self.in_transaction(|| {
            // A worker may have been started before a settings change. Leave
            // the queue untouched for the worker with the current credentials.
            if !self.account(&account.name)?.is_some_and(|current| {
                current.id == account.id && current.smtp == account.smtp
                    && current.username == account.username && current.oauth == account.oauth
                    && current.goa == account.goa
            }) {
                return Err(crate::Error::Other("Sending settings changed. Check the Outbox.".into()));
            }
            let changed = self.conn.execute(
                "UPDATE outbox SET claim_until=?4, error='Delivery in progress or interrupted. Check Sent before retrying.'
                 WHERE id=?1 AND account=?2 AND error IS NULL AND claim_until IS NULL
                 AND (send_at IS NULL OR send_at<=?3) AND (?5 OR retry_at IS NULL OR retry_at<=?3)",
                params![id, account.name, now, until, manual],
            )?;
            if changed == 0 {
                return Ok(OutboxClaim::Waiting);
            }
            let Some(item) = self.load_outgoing(Some(id))?.pop() else { return Ok(OutboxClaim::Waiting) };
            if let Some(from) = &item.message.from_addr {
                let primary = account.smtp.as_ref().is_some_and(|smtp| smtp.from_addr.eq_ignore_ascii_case(from));
                if !primary && !self.aliases(&account.name)?.iter().any(|alias| {
                    alias.address.eq_ignore_ascii_case(from)
                        && alias.reply_to.trim() == item.message.reply_to.as_deref().unwrap_or("").trim()
                }) {
                    self.refuse_outgoing(id, until, "Sender changed. Review the From address before sending.")?;
                    return Ok(OutboxClaim::SenderChanged);
                }
            }
            Ok(OutboxClaim::Ready(Box::new(item)))
        })
    }

    pub(crate) fn complete_outgoing(&self, id: i64, until: i64) -> Result<()> {
        self.conn.execute("DELETE FROM outbox WHERE id=?1 AND claim_until=?2", [id, until])?;
        Ok(())
    }

    pub(crate) fn refuse_outgoing(&self, id: i64, until: i64, error: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE outbox SET error=?3, claim_until=NULL, retry_at=NULL WHERE id=?1 AND claim_until=?2",
            params![id, until, error],
        )?;
        Ok(())
    }

    /// Back off the failed account's ready queue together. Otherwise the next
    /// waiting message would wake the background timer again after 30 seconds.
    pub(crate) fn defer_outgoing(&self, id: i64, until: i64, now: i64) -> Result<()> {
        self.in_transaction(|| {
            let deferred = self.conn.query_row(
                "UPDATE outbox SET error=NULL, claim_until=NULL,
                 retry_at=?3+MIN(3600, 60 << MIN(6,retry_count)), retry_count=MIN(6,retry_count+1)
                 WHERE id=?1 AND claim_until=?2 RETURNING account,retry_at",
                params![id, until, now],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            ).optional()?;
            if let Some((account, retry_at)) = deferred {
                self.conn.execute(
                    "UPDATE outbox SET retry_at=?2 WHERE account=?1 AND error IS NULL AND claim_until IS NULL
                     AND (retry_at IS NULL OR retry_at<?2) AND (send_at IS NULL OR send_at<=?3)",
                    params![account, retry_at, now],
                )?;
            }
            Ok(())
        })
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

#[cfg(test)]
mod upload_tests {
    use super::*;

    #[test]
    fn late_upload_cannot_mark_another_edit_or_reused_id_clean() {
        let store = Store::open_in_memory().unwrap();
        let mut d = Draft { account: "test".into(), body: "first".into(), ..Draft::default() };
        d.id = store.save_draft(&d, 12).unwrap();
        let (first, revision) = store.changed_drafts("test").unwrap().pop().unwrap();
        d.body = "second".into();
        store.save_draft(&d, 12).unwrap();
        assert!(store.upload_files(first.id, revision).unwrap().is_none());
        store.draft_uploaded_replacing(&first, revision, "old@example.test").unwrap();
        let (second, revision) = store.changed_drafts("test").unwrap().pop().unwrap();
        assert_eq!(second.body, "second");
        assert_eq!(second.remote_id, None);
        store.delete_draft(second.id).unwrap();
        d.id = 0;
        let new_id = store.save_draft(&d, 12).unwrap();
        assert_ne!(new_id, second.id);
        store.draft_uploaded_replacing(&second, revision, "late@example.test").unwrap();
        assert_eq!(store.drafts_gone("test").unwrap().len(), 2);
        assert_eq!(store.changed_drafts("test").unwrap()[0].0.id, new_id);
    }
}
