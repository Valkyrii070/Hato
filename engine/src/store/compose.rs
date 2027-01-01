//! Atomic transitions between an open composer, Drafts and the Outbox.
use super::{Draft, OutboxItem, Store};
use crate::{Error, Outgoing, Result};
use rusqlite::params;

// A crash during editing or Undo must leave a visible, recoverable item,
// never an automatic send of text that might have been superseded.
const EDITING: &str = "Delivery paused for editing. Review before sending.";
const UNDO: &str = "Delivery paused for Undo Send. Review before sending.";

impl Store {
    /// Pause before opening a queued message. A sync that already claimed the
    /// row wins. Never let a stale list selection edit another revision.
    /// Use the returned id for all further operations on this edit.
    pub fn pause_outgoing_edit(&self, item: &OutboxItem, now: i64) -> Result<i64> {
        self.in_transaction(|| {
            let current = self.load_outgoing(Some(item.id))?.pop();
            if !current.is_some_and(|i| {
                i.account == item.account
                    && i.message == item.message
                    && i.send_at == item.send_at
                    && i.error == item.error
                    && i.created == item.created
            }) {
                return Err(Error::Other(
                    "The queued message changed. Reopen it from the Outbox.".into(),
                ));
            }
            let changed = self.conn.execute(
                "UPDATE outbox SET error=COALESCE(error, ?1)
                 WHERE id=?2 AND (claim_until IS NULL OR claim_until<=?3)",
                params![EDITING, item.id, now],
            )?;
            if changed != 1 {
                return Err(Error::Other("Delivery is already in progress.".into()));
            }
            let Some(reason) = &item.error else { return Ok(item.id) };
            // Reopening a held message takes over from an old editor or Undo
            // timer, possibly in another process. Retire their handle before
            // they can resume, discard or replace this revision.
            let id = self.queue_outgoing_at(&item.account, &item.message, item.created, item.send_at)?;
            self.conn.execute(
                "UPDATE outbox SET error=?1 WHERE id=?2",
                params![if reason == UNDO { EDITING } else { reason.as_str() }, id],
            )?;
            self.remove_outgoing(item.id)?;
            Ok(id)
        })
    }

    /// Recovered rows have a new id, so an old editor can offer Save Copy.
    pub fn outgoing_edit_is_current(&self, id: i64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM outbox WHERE id=?1 AND error IS NOT NULL)",
            [id], |r| r.get(0),
        )?)
    }

    /// Only resume messages that this edit paused. Refused or interrupted
    /// messages retain their previous reason until explicitly updated.
    pub fn resume_outgoing_edit(&self, id: i64) -> Result<()> {
        self.release_hold(id, EDITING)
    }

    fn release_hold(&self, id: i64, reason: &str) -> Result<()> {
        if self.conn.execute(
            "UPDATE outbox SET error=NULL WHERE id=?1 AND error=?2 AND claim_until IS NULL",
            params![id, reason],
        )? != 1
        {
            return Err(Error::Other(
                "Queued message changed. Check the Outbox.".into(),
            ));
        }
        Ok(())
    }

    /// Commit the complete message and attachment bytes before retiring its
    /// draft. A failed transition rolls back both operations.
    pub fn queue_composed(
        &self,
        draft: &Draft,
        message: &Outgoing,
        editing: Option<i64>,
        now: i64,
        send_at: Option<i64>,
        undo: bool,
    ) -> Result<i64> {
        self.in_transaction(|| {
            self.check_draft(draft)?;
            let id = match editing {
                Some(id) => self.replace_outgoing_at(id, &draft.account, message, now, send_at)?,
                None => self.queue_outgoing_at(&draft.account, message, now, send_at)?,
            };
            if undo {
                self.conn
                    .execute("UPDATE outbox SET error=?1 WHERE id=?2", params![UNDO, id])?;
            }
            if draft.id != 0 {
                self.draft_sent(draft.id)?;
            } else if draft.origin_id.is_some() {
                self.draft_sent(self.save_draft(draft, now)?)?;
            }
            Ok(id)
        })
    }

    pub fn finish_send_delay(&self, id: i64) -> Result<()> {
        self.release_hold(id, UNDO)
    }

    /// If saving the recovered draft fails, keep the original paused in the
    /// Outbox, including every attachment.
    pub fn undo_send(&self, id: i64, now: i64) -> Result<(Draft, Vec<crate::Attachment>)> {
        self.in_transaction(|| {
            self.finish_send_delay(id)?;
            let item = self
                .load_outgoing(Some(id))?
                .into_iter()
                .find(|i| i.id == id)
                .ok_or_else(|| Error::Other("Queued message is no longer available.".into()))?;
            let out = item.message;
            let mut draft = Draft {
                account: item.account,
                from_addr: out.from_addr,
                to: out.to.join(", "),
                cc: out.cc.join(", "),
                bcc: out.bcc.join(", "),
                subject: out.subject,
                body: out.body,
                html: out.html,
                in_reply_to: out.in_reply_to,
                references: out.references,
                updated: now,
                ..Draft::default()
            };
            draft.id = self.save_draft_with_attachments(&draft, &out.attachments, now)?;
            self.remove_outgoing(id)?;
            Ok((draft, out.attachments))
        })
    }
}

impl Store {
    /// A response waiting offline, in flight or held for review already
    /// represents this invitation. A second click must not send a duplicate.
    pub fn queue_rsvp(&self, account: &super::Account, out: &Outgoing, now: i64) -> Result<i64> {
        self.in_transaction(|| {
            self.check_account(account)?;
            if let Some(parent) = out.in_reply_to.as_deref().filter(|s| !s.is_empty()) {
                let pending: bool = self.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM outbox o JOIN outbox_file f ON f.outbox_id=o.id
                     WHERE o.account=?1 AND o.in_reply_to=?2 AND f.mime LIKE 'text/calendar%method=REPLY%')",
                    params![account.name, parent], |r| r.get(0),
                )?;
                if pending {
                    return Err(Error::Other("A response is already in the Outbox. Review it there first.".into()));
                }
            }
            self.queue_outgoing(&account.name, out, now)
        })
    }

    /// Save all unsent inline replies on close, or leave the entire set in
    /// the running app for another attempt. Never adopt a replacement account.
    pub fn save_inline_replies(&self, replies: &[(i64, Draft)], now: i64) -> Result<()> {
        self.in_transaction(|| {
            for (id, draft) in replies {
                if draft.id != 0 || self.account(&draft.account)?.is_none_or(|a| a.id != *id) {
                    return Err(Error::Other("The original account is unavailable.".into()));
                }
                self.save_draft(draft, now)?;
            }
            Ok(())
        })
    }
}
