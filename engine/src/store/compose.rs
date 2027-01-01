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
    pub fn pause_outgoing_edit(&self, item: &OutboxItem, now: i64) -> Result<()> {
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
            Ok(())
        })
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
            let id = match editing {
                Some(id) => self.replace_outgoing_at(id, &draft.account, message, now, send_at)?,
                None => self.queue_outgoing_at(&draft.account, message, now, send_at)?,
            };
            if undo {
                self.conn
                    .execute("UPDATE outbox SET error=?1 WHERE id=?2", params![UNDO, id])?;
            }
            if draft.id != 0 {
                if !self.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM draft WHERE id=?1)",
                    [draft.id],
                    |r| r.get::<_, bool>(0),
                )? {
                    return Err(Error::Other(
                        "Draft already sent or removed. Check the Outbox.".into(),
                    ));
                }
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
