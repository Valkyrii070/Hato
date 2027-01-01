//! Accounts, folders/mailboxes, signatures, and contact autocomplete queries.

use super::{
    is_loopback, row_to_account, row_to_summary, Account, Action, Contact, Folder, MessageSummary, Role, Security,
    SmtpSecurity, Store, SUMMARY,
};
use crate::error::{Error, Result};
use rusqlite::{params, OptionalExtension};

impl Store {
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
        if name.trim().is_empty() {
            return Err(Error::Other("Choose an account name.".into()));
        }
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
            // Offline stores may contain unowned mail. Never silently give a
            // new account those drafts, scheduled sends or deletion requests.
            if self.has_unsent_mail(name)? || self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM draft_gone WHERE account=?1)", [name], |r| r.get::<_, bool>(0),
            )? {
                return Err(Error::Other("Local mail already uses this name. Choose a different account name.".into()));
            }
            // Do not reuse the rowid of a removed account. A background task
            // may still hold a snapshot with the same name and old credentials.
            let account_id: i64 = self.conn.query_row(
                "UPDATE account_sequence SET last_id=MAX(last_id, COALESCE((SELECT MAX(id) FROM account), 0))+1
                 WHERE singleton=1 RETURNING last_id",
                [], |r| r.get(0),
            )?;
            self.conn.execute(
                "INSERT INTO account(id, name, host, port, username, security) VALUES (?1,?2,?3,?4,?5,?6)",
                params![account_id, name, host, port, username, sec],
            )?;
            self.mailbox_id(account_id, "INBOX")?;
            self.account(name)?.ok_or_else(|| Error::Other("account was not saved".into()))
        })
    }

    /// Local drafts and queued mail are removed along with the account.
    pub fn has_unsent_mail(&self, account_name: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM draft WHERE account=?1) OR EXISTS(SELECT 1 FROM outbox WHERE account=?1)",
            [account_name], |r| r.get(0),
        )?)
    }

    /// A standalone local store can hold drafts before its first account.
    /// Once configured, stale composers cannot recreate a removed mailbox.
    pub(super) fn check_mail_owner(&self, name: &str) -> Result<()> {
        let valid: bool = self.conn.query_row(
            "SELECT last_id=0 OR EXISTS(SELECT 1 FROM account WHERE name=?1) FROM account_sequence WHERE singleton=1",
            [name], |r| r.get(0),
        )?;
        if !valid {
            return Err(Error::Other("This account is no longer available. Choose another sender.".into()));
        }
        Ok(())
    }

    /// Bind a background operation to one account lifetime. Use inside the
    /// same transaction as the reads/writes keyed by account name.
    pub(crate) fn check_account(&self, account: &Account) -> Result<()> {
        if !self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM account WHERE id=?1 AND name=?2)",
            params![account.id, account.name], |r| r.get::<_, bool>(0),
        )? {
            return Err(Error::Other("This account was removed or replaced.".into()));
        }
        Ok(())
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

    /// Marks an account's password as supplied by GNOME Online Accounts
    /// (`PasswordBased`), using normal IMAP/SMTP password auth without storing
    /// the password in Hato's own keyring.
    pub fn set_goa_password(&self, account_name: &str, goa: bool) -> Result<Account> {
        self.conn.execute(
            "UPDATE account SET auth=?2 WHERE name=?1",
            params![account_name, if goa { Some("goa") } else { None }],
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
        self.remove_account_checked(&account, true)
    }

    /// Recheck the exact account and what the confirmation covered in the
    /// transaction that deletes it. A dialog can outlive an account or a save.
    pub fn remove_account_checked(&self, account: &Account, allow_unsent: bool) -> Result<()> {
        let account_name = &account.name;
        self.in_transaction(|| {
            self.check_account(account)?;
            if !allow_unsent && self.has_unsent_mail(account_name)? {
                return Err(Error::Other("New unsent mail is present. Review it before removing this account.".into()));
            }
            if self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM outbox WHERE account=?1 AND claim_until>unixepoch())",
                [account_name], |r| r.get::<_, bool>(0),
            )? {
                return Err(Error::Other("Delivery is in progress. Wait before removing this account.".into()));
            }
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
            self.conn.execute("DELETE FROM reminder WHERE account=?1", params![account_name])?;
            self.conn.execute("DELETE FROM alias WHERE account=?1", params![account_name])?;
            self.conn.execute("DELETE FROM account WHERE id=?1", params![account.id])?;
            Ok(())
        })
    }


    pub(crate) fn set_folder_counts(&self, account_id: i64, folder: &str, total: u32, unread: u32) -> Result<()> {
        self.conn.execute(
            "UPDATE mailbox SET server_total=?3, server_unread=?4 WHERE account_id=?1 AND name=?2",
            params![account_id, folder, total, unread],
        )?;
        Ok(())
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
        if let Some(id) = self.find_mailbox_id(account_id, name)? {
            return Ok(id);
        }
        self.in_transaction(|| {
            if let Some(id) = self.find_mailbox_id(account_id, name)? {
                return Ok(id);
            }
            // Previous releases could leave actions and reminders behind
            // after forgetting a folder. They have no valid UID scope now.
            self.clear_pending_in(account_id, name)?;
            self.conn.execute(
                "DELETE FROM reminder WHERE account=(SELECT name FROM account WHERE id=?1) AND folder=?2",
                params![account_id, name],
            )?;
            // Distinct folders can report identical UIDVALIDITY. Never
            // recycle the local ID while a fetch may still own its snapshot.
            let id: i64 = self.conn.query_row(
                "UPDATE mailbox_sequence SET last_id=MAX(last_id, COALESCE((SELECT MAX(id) FROM mailbox), 0))+1
                 WHERE singleton=1 RETURNING last_id",
                [], |r| r.get(0),
            )?;
            self.conn.execute(
                "INSERT INTO mailbox(id, account_id, name) VALUES (?1, ?2, ?3)",
                params![id, account_id, name],
            )?;
            Ok(id)
        })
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

    pub(crate) fn has_synced(&self, mailbox_id: i64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT last_sync IS NOT NULL FROM mailbox WHERE id=?1",
            [mailbox_id],
            |r| r.get(0),
        )?)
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
            self.conn.execute("UPDATE mailbox SET last_sync=NULL WHERE id=?1", [mailbox_id])?;
            self.conn.execute(
                "DELETE FROM reminder WHERE (account, folder) = (
                     SELECT a.name, b.name FROM mailbox b JOIN account a ON a.id=b.account_id WHERE b.id=?1
                 )",
                [mailbox_id],
            )?;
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
            // Carry reminders along with hidden messages too. A reminder
            // left at the destination by an older version is obsolete.
            self.conn.execute(
                "UPDATE OR REPLACE reminder SET folder=?3
                 WHERE account=(SELECT name FROM account WHERE id=?1) AND folder=?2",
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
    /// Returns the number of queued changes invalidated by a vanished source folder.
    pub(crate) fn set_folders(&self, account_id: i64, folders: &[(String, Role)]) -> Result<u32> {
        self.in_transaction(|| {
            let mut invalidated = 0;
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
                    // A later folder with this name can assign these UIDs
                    // to unrelated messages. Invalidate the tickets as well.
                    invalidated += self.clear_pending_in(account_id, &name)?;
                    self.clear_mailbox(id)?;
                    self.conn.execute("DELETE FROM mailbox WHERE id=?1", params![id])?;
                }
            }
            Ok(invalidated)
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

    // ----- VIP senders -----

    /// Pins a sender address as a VIP (case-insensitive).
    pub fn add_vip(&self, address: &str, name: &str) -> Result<()> {
        let addr = address.trim().to_ascii_lowercase();
        if addr.is_empty() {
            return Ok(());
        }
        let name = name.trim();
        self.conn.execute(
            "INSERT INTO vip (address, name) VALUES (?1, ?2)
             ON CONFLICT(address) DO UPDATE SET name = CASE WHEN excluded.name != '' THEN excluded.name ELSE vip.name END",
            params![addr, name],
        )?;
        Ok(())
    }

    /// Removes a sender address from VIPs.
    pub fn remove_vip(&self, address: &str) -> Result<()> {
        let addr = address.trim().to_ascii_lowercase();
        self.conn.execute("DELETE FROM vip WHERE address=?1", params![addr])?;
        Ok(())
    }

    /// True when the sender address is pinned as a VIP.
    pub fn is_vip(&self, address: &str) -> Result<bool> {
        let addr = address.trim().to_ascii_lowercase();
        if addr.is_empty() {
            return Ok(false);
        }
        let found: Option<i64> = self
            .conn
            .query_row("SELECT 1 FROM vip WHERE address=?1", params![addr], |r| r.get(0))
            .optional()?;
        Ok(found.is_some())
    }

    /// All pinned VIP senders, ordered by display name then address.
    pub fn vips(&self) -> Result<Vec<super::Vip>> {
        let mut st = self.conn.prepare(
            "SELECT address, name FROM vip ORDER BY CASE WHEN name != '' THEN lower(name) ELSE address END",
        )?;
        let rows = st.query_map([], |r| Ok(super::Vip { address: r.get(0)?, name: r.get(1)? }))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Fast lookup set of lowercased VIP sender email addresses.
    pub fn vip_addresses(&self) -> Result<std::collections::HashSet<String>> {
        let mut st = self.conn.prepare("SELECT address FROM vip")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<std::collections::HashSet<_>, _>>()?)
    }

    // ----- From aliases & Reply-To -----

    /// Adds or updates a sender alias (and optional Reply-To) for an account.
    pub fn add_alias(&self, account: &str, address: &str, name: &str, reply_to: &str) -> Result<()> {
        let addr = address.trim().to_ascii_lowercase();
        if addr.is_empty() || !addr.contains('@') {
            return Err(Error::Other("enter a valid email address for the alias".into()));
        }
        let name = name.trim();
        let reply_to = reply_to.trim();
        self.conn.execute(
            "INSERT INTO alias (account, address, name, reply_to) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(account, address) DO UPDATE SET name=excluded.name, reply_to=excluded.reply_to",
            params![account, addr, name, reply_to],
        )?;
        Ok(())
    }

    /// Removes a sender alias from an account.
    pub fn remove_alias(&self, account: &str, address: &str) -> Result<()> {
        let addr = address.trim().to_ascii_lowercase();
        self.conn.execute(
            "DELETE FROM alias WHERE account=?1 AND address=?2",
            params![account, addr],
        )?;
        Ok(())
    }

    /// Sender aliases configured for one account, ordered by address.
    pub fn aliases(&self, account: &str) -> Result<Vec<super::Alias>> {
        let mut st = self.conn.prepare(
            "SELECT account, address, name, reply_to FROM alias WHERE account=?1 ORDER BY address",
        )?;
        let rows = st.query_map(params![account], |r| {
            Ok(super::Alias {
                account: r.get(0)?,
                address: r.get(1)?,
                name: r.get(2)?,
                reply_to: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// All configured sender aliases across all accounts.
    pub fn all_aliases(&self) -> Result<Vec<super::Alias>> {
        let mut st = self
            .conn
            .prepare("SELECT account, address, name, reply_to FROM alias ORDER BY account, address")?;
        let rows = st.query_map([], |r| {
            Ok(super::Alias {
                account: r.get(0)?,
                address: r.get(1)?,
                name: r.get(2)?,
                reply_to: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    // ----- Trusted remote-image senders -----

    /// Always allows remote images from `address` (case-insensitive).
    pub fn trust_sender_images(&self, address: &str) -> Result<()> {
        let addr = address.trim().to_ascii_lowercase();
        if addr.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO trusted_sender (address) VALUES (?1)",
            params![addr],
        )?;
        Ok(())
    }

    /// Stops automatically loading remote images for `address`.
    pub fn untrust_sender_images(&self, address: &str) -> Result<()> {
        let addr = address.trim().to_ascii_lowercase();
        self.conn
            .execute("DELETE FROM trusted_sender WHERE address=?1", params![addr])?;
        Ok(())
    }

    /// True when remote images are always allowed for `address`.
    pub fn sender_images_trusted(&self, address: &str) -> Result<bool> {
        let addr = address.trim().to_ascii_lowercase();
        if addr.is_empty() {
            return Ok(false);
        }
        let found: Option<i64> = self
            .conn
            .query_row("SELECT 1 FROM trusted_sender WHERE address=?1", params![addr], |r| r.get(0))
            .optional()?;
        Ok(found.is_some())
    }

    /// All sender addresses allowed to load remote images automatically.
    pub fn trusted_image_senders(&self) -> Result<Vec<String>> {
        let mut st = self
            .conn
            .prepare("SELECT address FROM trusted_sender ORDER BY address")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }
}
