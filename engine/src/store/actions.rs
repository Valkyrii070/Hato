//! Offline action queue, undo stash, mailbox sync state, and lightweight counts.

use super::{Account, Action, MessageSummary, Pending, Store};
use crate::error::{Error, Result};
use rusqlite::{params, OptionalExtension};

impl Store {
    // ----- actions waiting for a connection -----

    /// Does an action now in the local copy and queues it for the server.
    /// Needs no connection; the next sync carries it out.
    ///
    /// Returns a ticket that `undo` accepts for as long as the server has
    /// not carried the action out.
    pub fn queue(&self, account: &Account, action: Action) -> Result<i64> {
        self.queue_in(account, "INBOX", action)
    }

    /// Use the ticket as the pending row ID too. Otherwise SQLite can reuse
    /// the ID of an undone action while its server response is still in flight.
    fn new_ticket(&self) -> Result<i64> {
        static LAST: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros() as i64)
            .unwrap_or(0);
        // Older stores assigned ids and tokens separately. Advance past both
        // while the queue transaction holds the write lock, even on clock skew.
        let last = self.conn.query_row(
            "SELECT COALESCE((SELECT MAX(id) FROM pending),0), COALESCE((SELECT MAX(token) FROM pending),0)",
            [],
            |r| Ok(r.get::<_, i64>(0)?.max(r.get(1)?)),
        )?;
        LAST.fetch_max(now.max(last), std::sync::atomic::Ordering::Relaxed);
        Ok(LAST.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1)
    }

    /// A desktop selection can outlive a refresh or a mailbox reset. Check
    /// the displayed messages inside the write transaction, then commit the
    /// entire selection or none. Never hold this transaction during IMAP.
    pub fn queue_batch(&self, edits: &[(&MessageSummary, Pending)]) -> Result<Vec<i64>> {
        self.in_transaction(|| {
            let mut tickets = Vec::with_capacity(edits.len());
            let changed = || Error::Other("The mailbox changed. Select the messages again.".into());
            for (m, edit) in edits {
                let account = self.account(&m.account)?.ok_or_else(changed)?;
                if !self.is_current_message(m)? {
                    return Err(changed());
                }
                let uid = match edit {
                    Pending::Act(Action::SetSeen { uid, .. } | Action::SetFlagged { uid, .. }
                        | Action::Delete { uid } | Action::Archive { uid } | Action::Junk { uid })
                    | Pending::Move { uid, .. } => *uid,
                };
                if uid != m.uid {
                    return Err(changed());
                }
                tickets.push(match edit {
                    Pending::Act(action) => self.queue_in(&account, &m.folder, *action)?,
                    Pending::Move { to, .. } => self.queue_move(&account, &m.folder, uid, to)?,
                });
            }
            Ok(tickets)
        })
    }

    /// A reminder dialog can outlive a sync. Check the target and apply
    /// the change atomically, including when clearing a reminder.
    pub fn update_reminder(&self, m: &MessageSummary, when: Option<i64>) -> Result<()> {
        self.in_transaction(|| {
            if !self.is_current_message(m)? {
                return Err(Error::Other("The mailbox changed. Select the message again.".into()));
            }
            match when {
                Some(ts) => self.set_reminder(&m.account, &m.folder, m.uid, ts),
                None => self.clear_reminder(&m.account, &m.folder, m.uid),
            }
        })
    }

    // Read one row, not the entire folder for each item of a bulk action.
    fn local_flags(&self, mailbox_id: i64, uid: u32) -> Result<Option<(bool, bool)>> {
        Ok(self.conn.query_row(
            "SELECT seen, flagged FROM message WHERE mailbox_id=?1 AND uid=?2",
            params![mailbox_id, uid], |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?)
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
            let Some((seen, flagged)) = self.local_flags(mailbox_id, uid)? else {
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
            let ticket = self.new_ticket()?;
            let previous = match kind {
                "seen" => Some(seen),
                "flagged" => Some(flagged),
                _ => None,
            };
            self.conn.execute(
                "INSERT INTO pending(account_id, kind, uid, value, mailbox, token, id, previous_value)
                 VALUES (?1,?2,?3,?4,?5,?6,?6,?7)",
                params![account.id, kind, uid, value, folder, ticket, previous],
            )?;
            if remove {
                self.stash(ticket, mailbox_id, uid)?;
                self.hide_message(mailbox_id, uid)?;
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
            if self.local_flags(mailbox_id, uid)?.is_none() {
                return Err(Error::Other(format!(
                    "message {uid} is not in {}",
                    if folder == "INBOX" { "the inbox" } else { folder }
                )));
            }
            let ticket = self.new_ticket()?;
            self.conn.execute(
                "INSERT INTO pending(account_id, kind, uid, value, mailbox, target, token, id)
                 VALUES (?1,'move',?2,1,?3,?4,?5,?5)",
                params![account.id, uid, folder, to, ticket],
            )?;
            self.stash(ticket, mailbox_id, uid)?;
            self.hide_message(mailbox_id, uid)?;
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
        // Large messages keep only their headers in raw. Preserve deferred
        // sections (including any downloaded bytes) until the action settles.
        self.conn.execute(
            "INSERT INTO undo_part(pending_id, section, name, mime, size, encoding, data)
             SELECT ?1, section, name, mime, size, encoding, data FROM message_part
             WHERE mailbox_id=?2 AND uid=?3 ORDER BY rowid",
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
                "SELECT p.id, p.kind, p.uid, COALESCE(p.previous_value, NOT p.value), b.id FROM pending p
                 JOIN mailbox b ON b.account_id=p.account_id AND b.name=p.mailbox
                 WHERE p.token=?1",
            )?;
            let mut rows: Vec<(i64, String, u32, bool, i64)> = Vec::new();
            for ticket in tickets {
                rows.extend(
                    st.query_map(params![ticket], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
                        .collect::<std::result::Result<Vec<_>, _>>()?,
                );
            }
            drop(st);
            // Ticket order and duplicates are caller-controlled. Roll back
            // each pending row once, newest first, using its database order.
            rows.sort_unstable_by_key(|row| std::cmp::Reverse(row.0));
            rows.dedup_by_key(|row| row.0);
            let mut undone = 0;
            for (id, kind, uid, previous, mailbox_id) in rows {
                match kind.as_str() {
                    "seen" | "flagged" => {
                        // If a newer edit supersedes this one, leave the visible
                        // flag alone and link its Undo to the earlier baseline.
                        let newer = self.conn.execute(
                            "UPDATE pending SET previous_value=?2 WHERE id=(
                                 SELECT n.id FROM pending p JOIN pending n
                                   ON n.account_id=p.account_id AND n.mailbox=p.mailbox
                                  AND n.uid=p.uid AND n.kind=p.kind
                                 WHERE p.id=?1 AND n.id>p.id ORDER BY n.id LIMIT 1
                             )",
                            params![id, previous],
                        )?;
                        if newer == 0 {
                            // The message can already be hidden by a move.
                            // A later Undo of that move must see this change.
                            self.conn.execute(
                                "UPDATE undo_stash SET
                                    seen=CASE WHEN ?3='seen' THEN ?4 ELSE seen END,
                                    flagged=CASE WHEN ?3='flagged' THEN ?4 ELSE flagged END
                                 WHERE mailbox_id=?1 AND uid=?2",
                                params![mailbox_id, uid, kind, previous],
                            )?;
                            self.conn.execute(
                                "UPDATE message SET
                                    seen=CASE WHEN ?3='seen' THEN ?4 ELSE seen END,
                                    flagged=CASE WHEN ?3='flagged' THEN ?4 ELSE flagged END
                                 WHERE mailbox_id=?1 AND uid=?2",
                                params![mailbox_id, uid, kind, previous],
                            )?;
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
                        // save_body clears deferred sections and infers attachments
                        // from raw, so restore the separate rows and flag last.
                        let restored = self.conn.execute(
                            "INSERT INTO message_part(mailbox_id, uid, section, name, mime, size, encoding, data)
                             SELECT ?1, ?2, section, name, mime, size, encoding, data FROM undo_part
                             WHERE pending_id=?3 ORDER BY rowid",
                            params![mailbox_id, uid, id],
                        )?;
                        if restored > 0 {
                            self.conn.execute(
                                "UPDATE message SET has_attachments=1 WHERE mailbox_id=?1 AND uid=?2",
                                params![mailbox_id, uid],
                            )?;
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

    /// Unread inbox messages from pinned VIP senders across every account.
    pub fn vip_unread_total(&self) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM message m JOIN mailbox b ON b.id = m.mailbox_id
             WHERE b.name='INBOX' AND m.seen=0 AND lower(m.from_addr) IN (SELECT address FROM vip)",
            [],
            |r| r.get(0),
        )?)
    }

    /// Unread inbox messages dated on or after `since_unix` across every account.
    pub fn today_unread_total(&self, since_unix: i64) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM message m JOIN mailbox b ON b.id = m.mailbox_id
             WHERE b.name='INBOX' AND m.seen=0 AND m.date >= ?1",
            params![since_unix],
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

    /// A refused move leaves the original on the server. Restore its local
    /// body and cached files before clearing the action and its undo stash.
    pub(crate) fn reject_pending(&self, id: i64) -> Result<()> {
        self.in_transaction(|| {
            let ticket: Option<i64> = self.conn.query_row(
                "SELECT token FROM pending WHERE id=?1 AND token IS NOT NULL
                 AND kind IN ('archive', 'delete', 'junk', 'move')",
                [id],
                |r| r.get(0),
            ).optional()?;
            if let Some(ticket) = ticket {
                if self.undo(&[ticket])? > 0 {
                    return Ok(());
                }
            }
            // Legacy actions may lack a ticket. Reconcile those and flags
            // from the server on this sync.
            self.clear_pending(id)
        })
    }

    pub(crate) fn clear_pending(&self, id: i64) -> Result<()> {
        self.in_transaction(|| {
            // A refused or undone move already restored its message. Only
            // retire the reminder when the source really is gone.
            self.conn.execute(
                "DELETE FROM reminder WHERE (account, folder, uid) = (
                    SELECT a.name, p.mailbox, p.uid FROM pending p JOIN account a ON a.id=p.account_id
                    JOIN mailbox b ON b.account_id=p.account_id AND b.name=p.mailbox
                    WHERE p.id=?1 AND p.kind IN ('archive','delete','junk','move')
                    AND NOT EXISTS (SELECT 1 FROM message WHERE mailbox_id=b.id AND uid=p.uid)
                 )",
                [id],
            )?;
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
            if n > 0 {
                self.conn.execute("DELETE FROM undo_stash WHERE pending_id NOT IN (SELECT id FROM pending)", [])?;
            }
            Ok(n)
        })
    }

}

#[cfg(test)]
mod tests {
    use super::{Action, Result, Store};
    use crate::{RemoteAttachment, Security};

    #[test]
    fn a_late_refusal_cannot_undo_a_different_local_action() -> Result<()> {
        let store = Store::open_in_memory()?;
        let a = store.add_account("test", "127.0.0.1", 12345, "you", Security::PlainLocalOnly)?;
        let mailbox = store.mailbox_id(a.id, "INBOX")?;
        store.insert_message(mailbox, 1, "Trip", "", "", 0, true, false, 50, None, "trip", "")?;
        let first = store.queue_move(&a, "INBOX", 1, "Trips")?;
        let old_id = store.pending(a.id)?[0].0;
        assert_eq!(store.undo(&[first])?, 1);
        let second = store.queue(&a, Action::Archive { uid: 1 })?;
        store.reject_pending(old_id)?;
        assert_eq!(store.pending_count(&a)?, 1);
        assert!(store.message(&a, 1)?.is_none());
        assert_eq!(store.undo(&[second])?, 1);
        Ok(())
    }

    #[test]
    fn undo_parts_follow_the_action_through_restore_or_mailbox_reset() -> Result<()> {
        let store = Store::open_in_memory()?;
        let a = store.add_account("test", "127.0.0.1", 12345, "you", Security::PlainLocalOnly)?;
        let mailbox = store.mailbox_id(a.id, "INBOX")?;
        let parts = ["2", "10"].map(|section| RemoteAttachment {
            section: section.into(),
            name: format!("{section}.bin"),
            mime: "application/octet-stream".into(),
            size: 3,
            encoding: "base64".into(),
        });
        for uid in [1, 2] {
            store.insert_message(mailbox, uid, "Files", "", "", 0, true, false, 600_000, None, "files", "")?;
            store.save_light_body(mailbox, uid, "Files", None, b"Subject: Files\r\n\r\n", &parts)?;
            store.save_part_data(mailbox, uid, "2", &[uid as u8, 0, 255])?;
        }
        let stashed = || store.conn.query_row("SELECT COUNT(*) FROM undo_part", [], |row| row.get::<_, u32>(0));
        let moved = store.queue_move(&a, "INBOX", 1, "Projects")?;
        let deleted = store.queue(&a, Action::Delete { uid: 2 })?;
        assert_eq!(stashed()?, 4);
        assert_eq!(store.undo(&[moved])?, 1);
        assert_eq!(stashed()?, 2);
        assert!(store.message(&a, 1)?.unwrap().has_attachments);
        assert_eq!(store.message_parts(&a, "INBOX", 1)?, parts);
        assert_eq!(store.cached_part_data(&a, "INBOX", 1, "2")?, Some(vec![1, 0, 255]));
        assert_eq!(store.cached_part_data(&a, "INBOX", 1, "10")?, None);
        // A refused server-side move must restore the same data as manual Undo.
        store.queue_move(&a, "INBOX", 1, "Missing")?;
        let pending_id = store.pending(a.id)?.last().unwrap().0;
        store.reject_pending(pending_id)?;
        assert_eq!(stashed()?, 2);
        assert_eq!(store.message_parts(&a, "INBOX", 1)?, parts);
        assert_eq!(store.cached_part_data(&a, "INBOX", 1, "2")?, Some(vec![1, 0, 255]));
        assert_eq!(store.clear_pending_in(a.id, "INBOX")?, 1);
        assert_eq!(stashed()?, 0);
        assert_eq!(store.undo(&[deleted])?, 0);
        assert!(store.message_parts(&a, "INBOX", 2)?.is_empty());
        Ok(())
    }

    fn mail() -> Result<(Store, crate::Account, i64)> {
        let store = Store::open_in_memory()?;
        let a = store.add_account("test", "127.0.0.1", 12345, "you", Security::PlainLocalOnly)?;
        let id = store.mailbox_id(a.id, "Work")?;
        store.set_uid_validity(id, 4)?;
        store.insert_message(id, 1, "Trip", "", "", 0, false, false, 50, None, "trip", "")?;
        Ok((store, a, id))
    }

    #[test]
    fn recreated_folder_cannot_inherit_queued_deletion_or_undo() -> Result<()> {
        let (s, a, _) = mail()?;
        let stale = s.queue_in(&a, "Work", Action::Delete { uid: 1 })?;
        s.set_folders(a.id, &[])?;
        let new = s.mailbox_id(a.id, "Work")?;
        s.set_uid_validity(new, 5)?;
        s.insert_message(new, 1, "Invoice", "", "", 0, false, false, 50, None, "invoice", "")?;
        assert_eq!(s.pending_count(&a)?, 0);
        assert_eq!(s.undo(&[stale])?, 0);
        assert_eq!(s.message_in(&a, "Work", 1)?.unwrap().subject, "Invoice");
        Ok(())
    }

    #[test]
    fn reminders_do_not_follow_recycled_uids() -> Result<()> {
        let (s, a, id) = mail()?;
        s.set_reminder(&a.name, "Work", 1, 10)?;
        s.clear_mailbox(id)?;
        s.set_uid_validity(id, 5)?;
        s.insert_message(id, 1, "Invoice", "", "", 0, false, false, 50, None, "invoice", "")?;
        assert!(s.take_due_reminders(11)?.is_empty());
        assert_eq!(s.reminder_total()?, 0);
        Ok(())
    }

    #[test]
    fn reminders_survive_rename_and_undo_but_retire_on_expunge() -> Result<()> {
        let (s, a, id) = mail()?;
        s.set_reminder(&a.name, "Work", 1, 10)?;
        let ticket = s.queue_in(&a, "Work", Action::Archive { uid: 1 })?;
        s.rename_mailbox(a.id, "Work", "Trips")?;
        assert_eq!(s.undo(&[ticket])?, 1);
        assert_eq!(s.reminder_for(&a.name, "Trips", 1)?, Some(10));
        assert_eq!(s.reminder_for(&a.name, "Work", 1)?, None);
        s.remove_message(id, 1)?;
        assert_eq!(s.reminder_for(&a.name, "Trips", 1)?, None);
        Ok(())
    }

    #[test]
    fn completed_move_does_not_leave_an_orphan_reminder() -> Result<()> {
        let (s, a, _) = mail()?;
        s.set_reminder(&a.name, "Work", 1, 10)?;
        s.queue_move(&a, "Work", 1, "Trips")?;
        s.clear_pending(s.pending(a.id)?[0].0)?;
        assert_eq!(s.reminder_for(&a.name, "Work", 1)?, None);
        Ok(())
    }

    #[test]
    fn undo_older_flag_preserves_later_edit_and_rebases_its_undo() -> Result<()> {
        let (s, a, _) = mail()?;
        let edit = Action::SetSeen { uid: 1, seen: true };
        let first = s.queue_in(&a, "Work", edit)?;
        let second = s.queue_in(&a, "Work", edit)?;
        assert_eq!(s.undo(&[first])?, 1);
        assert!(s.message_in(&a, "Work", 1)?.unwrap().seen);
        assert_eq!(s.undo(&[second])?, 1);
        assert!(!s.message_in(&a, "Work", 1)?.unwrap().seen);
        Ok(())
    }

    #[test]
    fn undo_flag_hidden_by_pending_move_updates_stashed_copy() -> Result<()> {
        let (s, a, _) = mail()?;
        let flag = s.queue_in(&a, "Work", Action::SetFlagged { uid: 1, flagged: true })?;
        let mv = s.queue_move(&a, "Work", 1, "Trips")?;
        assert_eq!(s.undo(&[flag])?, 1);
        assert_eq!(s.undo(&[mv])?, 1);
        assert!(!s.message_in(&a, "Work", 1)?.unwrap().flagged);
        Ok(())
    }

    #[test]
    fn undo_tickets_are_order_independent_and_idempotent() -> Result<()> {
        let (s, a, _) = mail()?;
        let on = s.queue_in(&a, "Work", Action::SetSeen { uid: 1, seen: true })?;
        let off = s.queue_in(&a, "Work", Action::SetSeen { uid: 1, seen: false })?;
        assert_eq!(s.undo(&[off, on, off])?, 2);
        assert!(!s.message_in(&a, "Work", 1)?.unwrap().seen);
        assert_eq!(s.undo(&[on, off])?, 0);
        Ok(())
    }

    #[test]
    fn expired_dialog_cannot_set_or_clear_another_messages_reminder() -> Result<()> {
        let (s, a, id) = mail()?;
        let expired = s.message_in(&a, "Work", 1)?.unwrap();
        s.clear_mailbox(id)?;
        s.insert_message(id, 1, "Invoice", "", "", 0, false, false, 50, None, "invoice", "")?;
        let current = s.message_in(&a, "Work", 1)?.unwrap();
        s.update_reminder(&current, Some(50))?;
        assert!(s.update_reminder(&expired, Some(20)).is_err());
        assert!(s.update_reminder(&expired, None).is_err());
        assert_eq!(s.reminder_for(&a.name, "Work", 1)?, Some(50));
        Ok(())
    }

    #[test]
    fn in_flight_mailbox_id_cannot_become_a_different_folder() -> Result<()> {
        let (s, a, prior) = mail()?;
        s.set_folders(a.id, &[])?;
        let next = s.mailbox_id(a.id, "Other")?;
        s.set_uid_validity(next, 4)?;
        assert_ne!(prior, next, "a stale fetch can still pass its UIDVALIDITY check");
        Ok(())
    }

    #[test]
    fn stale_reader_cannot_save_a_replacement_attachment() -> Result<()> {
        let (s, a, id) = mail()?;
        let expired = s.message_in(&a, "Work", 1)?.unwrap();
        s.clear_mailbox(id)?;
        s.insert_message(id, 1, "Invoice", "", "", 0, false, false, 50, None, "invoice", "")?;
        let part = RemoteAttachment {
            section: "2".into(), name: "file.txt".into(), size: 3,
            mime: "text/plain".into(), encoding: "7bit".into(),
        };
        s.save_light_body(id, 1, "Files", None, b"", &[part])?;
        s.save_part_data(id, 1, "2", b"new")?;
        let current = s.message_in(&a, "Work", 1)?.unwrap();
        assert_eq!(s.cached_part_of(&current, "2")?, Some(b"new".to_vec()));
        assert_eq!(s.cached_part_of(&expired, "2")?, None);
        Ok(())
    }
}
