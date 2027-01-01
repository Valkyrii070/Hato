//! Sidebar mailbox navigation, message list loading/filtering/grouping,
//! folder CRUD actions, and multi-select bulk operations.

use crate::{
    account_dot, clock, msg_key, plain, today_start_unix, who, worker, Group, ListFilter, MsgKey, Ui, View,
};
use adw::prelude::*;
use gtk::{glib, pango};
use hato_engine::{Account, Action, Draft, MessageSummary, OutboxItem, Pending, Role, Store};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BulkAction {
    MarkRead,
    MarkUnread,
    Archive,
    Junk,
    Delete,
}

pub(crate) fn bulk_undo_label(kind: BulkAction, conversations: usize, permanent: bool) -> String {
    match (kind, conversations) {
        (BulkAction::MarkRead, 1) => "Marked read".into(),
        (BulkAction::MarkRead, n) => format!("Marked {n} conversations read"),
        (BulkAction::MarkUnread, 1) => "Marked unread".into(),
        (BulkAction::MarkUnread, n) => format!("Marked {n} conversations unread"),
        (BulkAction::Archive, 1) => "Archived".into(),
        (BulkAction::Archive, n) => format!("Archived {n} conversations"),
        (BulkAction::Junk, 1) => "Updated Junk".into(),
        (BulkAction::Junk, n) => format!("Updated {n} conversations"),
        (BulkAction::Delete, 1) if permanent => "Deleted for good at the next check".into(),
        (BulkAction::Delete, n) if permanent => format!("Deleted {n} conversations for good at the next check"),
        (BulkAction::Delete, 1) => "Moved to Trash".into(),
        (BulkAction::Delete, n) => format!("Moved {n} conversations to Trash"),
    }
}

/// What a folder is called in the sidebar: its role where it has one, since
/// servers name the same folder in different ways.
pub(crate) fn folder_label(f: &hato_engine::Folder) -> &str {
    match f.role {
        Role::Sent => "Sent",
        Role::Archive => "Archive",
        Role::Trash => "Trash",
        Role::Junk => "Junk",
        _ => {
            let d = f.display.as_str();
            for prefix in ["[Gmail]/", "[Google Mail]/"] {
                if d.len() > prefix.len() && d[..prefix.len()].eq_ignore_ascii_case(prefix) {
                    return &d[prefix.len()..];
                }
            }
            d
        }
    }
}

pub(crate) fn nav_row(icon: &str, name: &str, indent: i32) -> (gtk::Box, gtk::Label) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.set_margin_start(indent);
    row.append(&gtk::Image::from_icon_name(icon));
    row.append(
        &gtk::Label::builder()
            .label(name)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::Middle)
            .build(),
    );
    let count = gtk::Label::builder().css_classes(["hato-count", "numeric"]).build();
    row.append(&count);
    (row, count)
}

impl Ui {
    // ----- the list -----

    pub(crate) fn now(&self) -> glib::DateTime {
        glib::DateTime::now_local().expect("the system clock is readable")
    }

    /// The rows to show: one per conversation when that is switched on.
    pub(crate) fn load(&self) -> (Vec<MessageSummary>, Vec<Group>) {
        let search = self.search.borrow().clone();
        let view = self.view.borrow().clone();
        let searching = !search.trim().is_empty();
        let limit = self.list_limit.get().max(1000);
        let today_since = today_start_unix();
        let vip_addrs = if view == View::Vips && searching {
            self.store.vip_addresses().unwrap_or_default()
        } else {
            HashSet::new()
        };
        let reminder_keys: HashSet<MsgKey> = if view == View::RemindMe && searching {
            self.store
                .reminded_messages(limit)
                .unwrap_or_default()
                .into_iter()
                .map(|(m, _)| msg_key(&m))
                .collect()
        } else {
            HashSet::new()
        };
        let mut all = if searching {
            self.store.search(&search, 300)
        } else {
            match &view {
                View::Folder(name, folder) => match self.store.account(name) {
                    Ok(Some(a)) => self.store.folder_messages(&a, folder, limit),
                    _ => Ok(Vec::new()),
                },
                View::Account(name) => match self.store.account(name) {
                    Ok(Some(a)) => self.store.inbox(&a, limit),
                    _ => Ok(Vec::new()),
                },
                View::Vips => self.store.vip_inboxes(limit),
                View::Today => self.store.today_inboxes(today_since, limit),
                View::Unread => self.store.unread_inboxes(limit),
                View::Flagged => self.store.flagged_inboxes(limit),
                View::RemindMe => self
                    .store
                    .reminded_messages(limit)
                    .map(|rows| rows.into_iter().map(|(m, _)| m).collect()),
                _ => self.store.all_inboxes(limit),
            }
        }
        .unwrap_or_default();
        if searching {
            let trimmed = search.trim();
            let remote = self.remote_results.borrow();
            if remote.0 == trimmed && !remote.1.is_empty() {
                let mut have: std::collections::HashSet<(String, String, u32)> = all
                    .iter()
                    .map(|m| (m.account.clone(), m.folder.clone(), m.uid))
                    .collect();
                for m in &remote.1 {
                    if have.insert((m.account.clone(), m.folder.clone(), m.uid))
                        && self.store.is_current_message(m).unwrap_or(false)
                    {
                        all.push(m.clone());
                    }
                }
                all.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| b.uid.cmp(&a.uid)));
            }
        }
        let wanted = all.into_iter().filter(|m| match &view {
            // A search from the inboxes looks in every folder.
            View::AllInboxes => searching || m.folder == "INBOX",
            View::Vips => m.folder == "INBOX" && (!searching || vip_addrs.contains(&m.from_addr.to_ascii_lowercase())),
            View::Today => m.folder == "INBOX" && m.date >= today_since,
            View::Unread => !m.seen && m.folder == "INBOX",
            View::Flagged => m.flagged && m.folder == "INBOX",
            View::RemindMe => !searching || reminder_keys.contains(&msg_key(m)),
            View::Account(name) => &m.account == name && (searching || m.folder == "INBOX"),
            View::Folder(name, folder) => &m.account == name && &m.folder == folder,
            View::Drafts | View::Outbox => false,
        });
        let together = self.settings.borrow().conversations;
        let mut rows: Vec<MessageSummary> = Vec::new();
        let mut groups: Vec<Group> = Vec::new();
        let mut seen: HashMap<(String, String), usize> = HashMap::new();
        // Newest first, so the first message met in a conversation stands for it.
        for m in wanted {
            let key = (m.account.clone(), format!("{}\u{0}{}", m.folder, m.thread_key));
            match seen.get(&key) {
                Some(&i) if together => {
                    groups[i].count += 1;
                    groups[i].unread |= !m.seen;
                    groups[i].flagged |= m.flagged;
                    groups[i].has_attachments |= m.has_attachments;
                }
                _ => {
                    seen.insert(key, rows.len());
                    groups.push(Group {
                        count: 1,
                        unread: !m.seen,
                        flagged: m.flagged,
                        has_attachments: m.has_attachments,
                    });
                    rows.push(m);
                }
            }
        }
        match self.filter.get() {
            ListFilter::All => (rows, groups),
            filter => {
                let mut f_rows = Vec::new();
                let mut f_groups = Vec::new();
                for (m, g) in rows.into_iter().zip(groups) {
                    let keep = match filter {
                        ListFilter::All => true,
                        ListFilter::Unread => g.unread,
                        ListFilter::Flagged => g.flagged,
                        ListFilter::Attachments => g.has_attachments,
                    };
                    if keep {
                        f_rows.push(m);
                        f_groups.push(g);
                    }
                }
                (f_rows, f_groups)
            }
        }
    }

    pub(crate) fn row(
        self: &Rc<Self>,
        m: &MessageSummary,
        g: Group,
        now: &glib::DateTime,
        sent_folders: &HashMap<String, String>,
        show_acct_dot: bool,
        is_vip: bool,
    ) -> gtk::Box {
        let dot = gtk::Box::builder()
            .valign(gtk::Align::Center)
            .css_classes(["hato-dot"])
            .build();
        dot.set_opacity(if g.unread { 1.0 } else { 0.0 });

        let from_me = m.folder != "INBOX" && sent_folders.get(&m.account).map(|s| s.as_str()) == Some(m.folder.as_str());
        let display_who = if from_me && !m.to.is_empty() {
            format!("To: {}", m.to)
        } else {
            who(m).to_string()
        };
        let avatar_label = if from_me && !m.to.is_empty() {
            m.to.split(',').next().unwrap_or(&m.to).trim()
        } else {
            who(m)
        };
        let avatar = adw::Avatar::new(36, Some(avatar_label), true);
        // Anchor the unread dot and avatar to the first two lines even when
        // the preview wraps. Account identity travels with the avatar.
        let leading = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        leading.set_valign(gtk::Align::Start);
        leading.append(&dot);
        if show_acct_dot {
            let portrait = gtk::Overlay::new();
            portrait.set_child(Some(&avatar));
            let account = account_dot(&m.account);
            account.set_halign(gtk::Align::End);
            account.set_valign(gtk::Align::End);
            portrait.add_overlay(&account);
            leading.append(&portrait);
        } else {
            leading.append(&avatar);
        }

        let sender = gtk::Label::builder()
            .label(&display_who)
            .tooltip_text(&display_who)
            .xalign(0.0)
            .hexpand(true)
            .single_line_mode(true)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(if g.unread { vec!["hato-sender"] } else { vec!["hato-sender", "read"] })
            .build();
        if g.unread {
            sender.update_property(&[gtk::accessible::Property::Description("Unread")]);
        }
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        top.append(&sender);
        top.append(&gtk::Label::builder().label(clock(m.date, now)).css_classes(["hato-time"]).build());

        let subject = if m.subject.trim().is_empty() { "No subject" } else { m.subject.as_str() };
        let subject_line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        subject_line.append(
            &gtk::Label::builder()
                .label(subject)
                .tooltip_text(subject)
                .xalign(0.0)
                .hexpand(true)
                .single_line_mode(true)
                .ellipsize(pango::EllipsizeMode::End)
                .build(),
        );
        if is_vip && !from_me {
            let vip = gtk::Label::builder()
                .label("VIP")
                .valign(gtk::Align::Center)
                .tooltip_text("VIP sender")
                .css_classes(["hato-vip-badge"])
                .build();
            subject_line.append(&vip);
        }
        if g.count > 1 {
            let description = format!("{} messages in this conversation", g.count);
            let count = gtk::Label::builder()
                .label(g.count.to_string())
                .tooltip_text(&description)
                .valign(gtk::Align::Center)
                .css_classes(["hato-thread-count", "numeric"])
                .build();
            count.update_property(&[gtk::accessible::Property::Label(&description)]);
            subject_line.append(&count);
        }

        let preview_line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        preview_line.append(
            &gtk::Label::builder()
                .label(&m.preview)
                .xalign(0.0)
                .hexpand(true)
                .wrap(true)
                .wrap_mode(pango::WrapMode::WordChar)
                .lines(2)
                .ellipsize(pango::EllipsizeMode::End)
                .css_classes(["hato-dim"])
                .build(),
        );
        if g.has_attachments {
            let clip = gtk::Image::from_icon_name("mail-attachment-symbolic");
            clip.add_css_class("dim-label");
            clip.set_tooltip_text(Some("Has attachments"));
            clip.set_valign(gtk::Align::End);
            preview_line.append(&clip);
        }
        if g.flagged {
            let star = gtk::Image::from_icon_name("starred-symbolic");
            star.add_css_class("hato-star");
            star.set_tooltip_text(Some("Flagged"));
            star.set_valign(gtk::Align::End);
            preview_line.append(&star);
        }

        let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        text.set_hexpand(true);
        text.append(&top);
        text.append(&subject_line);
        text.append(&preview_line);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        if self.select_mode.get() {
            let key = msg_key(m);
            let check = gtk::CheckButton::builder()
                .active(self.selected.borrow().contains(&key))
                .valign(gtk::Align::Center)
                .build();
            check.update_property(&[gtk::accessible::Property::Label(&format!("Select {display_who}, {subject}"))]);
            let ui = self.clone();
            check.connect_toggled(move |c| {
                if ui.busy.get() {
                    return;
                }
                if c.is_active() {
                    ui.selected.borrow_mut().insert(key.clone());
                } else {
                    ui.selected.borrow_mut().remove(&key);
                }
                ui.update_select_bar();
            });
            row.append(&check);
        }
        row.append(&leading);
        row.append(&text);
        row
    }

    pub(crate) fn sent_folders_map(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for a in self.store.accounts().unwrap_or_default() {
            if let Ok(Some(sent)) = self.store.folder_with_role(&a, Role::Sent) {
                out.insert(a.name, sent);
            }
        }
        out
    }

    pub(crate) fn is_sent_folder(&self, account: &str, folder: &str) -> bool {
        folder != "INBOX"
            && self
                .store
                .account(account)
                .ok()
                .flatten()
                .and_then(|a| self.store.folder_with_role(&a, Role::Sent).ok().flatten())
                .as_deref()
                == Some(folder)
    }

    pub(crate) fn outbox_row(&self, item: &OutboxItem, now: &glib::DateTime) -> gtk::Box {
        let d = Draft {
            to: item.message.to.join(", "),
            subject: item.message.subject.clone(),
            body: match (&item.error, item.send_at) {
                (Some(why), _) => why.clone(),
                (None, Some(ts)) => format!("Scheduled for {}", crate::format_schedule_time(ts)),
                (None, None) => "Waiting for a connection".to_string(),
            },
            updated: item.created,
            ..Draft::default()
        };
        self.draft_row(&d, now)
    }

    pub(crate) fn draft_row(&self, d: &Draft, now: &glib::DateTime) -> gtk::Box {
        let to = if d.to.trim().is_empty() { "No recipient yet".to_string() } else { format!("To: {}", d.to) };
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        top.append(
            &gtk::Label::builder()
                .label(to)
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(pango::EllipsizeMode::End)
                .css_classes(["hato-sender", "read"])
                .build(),
        );
        top.append(&gtk::Label::builder().label(clock(d.updated, now)).css_classes(["hato-time"]).build());
        let subject = if d.subject.trim().is_empty() { "No subject" } else { d.subject.as_str() };
        let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        text.set_margin_start(17);
        text.append(&top);
        text.append(&gtk::Label::builder().label(subject).xalign(0.0).ellipsize(pango::EllipsizeMode::End).build());
        text.append(
            &gtk::Label::builder()
                .label(d.body.trim().lines().next().unwrap_or(""))
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::End)
                .css_classes(["hato-dim"])
                .build(),
        );
        text
    }

    /// Rebuilds the list and the counts from the store. Keeps the open
    /// conversation selected when it is still in the list.
    pub(crate) fn refresh(self: &Rc<Self>) {
        self.busy.set(true);
        self.list.remove_all();
        let now = self.now();
        if *self.view.borrow() == View::Drafts {
            let drafts = self.store.drafts().unwrap_or_default();
            for d in &drafts {
                self.list.append(&self.draft_row(d, &now));
            }
            *self.drafts.borrow_mut() = drafts;
            // Then the drafts started on other devices.
            let elsewhere = self.drafts_elsewhere();
            for m in &elsewhere {
                let d = Draft {
                    to: m.to.clone(),
                    subject: m.subject.clone(),
                    body: if m.preview.is_empty() { "Started on another device".to_string() } else { m.preview.clone() },
                    updated: m.date,
                    ..Draft::default()
                };
                self.list.append(&self.draft_row(&d, &now));
            }
            *self.server_drafts.borrow_mut() = elsewhere;
            self.outbox.borrow_mut().clear();
            self.messages.borrow_mut().clear();
            self.groups.borrow_mut().clear();
            *self.current.borrow_mut() = None;
            self.thread.borrow_mut().clear();
            self.show_current();
            self.busy.set(false);
            self.update_titles();
            return;
        }
        if *self.view.borrow() == View::Outbox {
            let items = self.store.outbox().unwrap_or_default();
            for item in &items {
                self.list.append(&self.outbox_row(item, &now));
            }
            *self.outbox.borrow_mut() = items;
            self.drafts.borrow_mut().clear();
            self.messages.borrow_mut().clear();
            self.groups.borrow_mut().clear();
            *self.current.borrow_mut() = None;
            self.thread.borrow_mut().clear();
            self.show_current();
            self.busy.set(false);
            self.update_titles();
            return;
        }
        let (messages, groups) = self.load();
        if self.select_mode.get() {
            let present: HashSet<MsgKey> = messages.iter().map(msg_key).collect();
            self.selected.borrow_mut().retain(|k| present.contains(k));
        }
        let sent_folders = self.sent_folders_map();
        let vip_addrs = self.store.vip_addresses().unwrap_or_default();
        let show_acct_dot = matches!(
            &*self.view.borrow(),
            View::AllInboxes | View::Vips | View::Today | View::Unread | View::Flagged | View::RemindMe
        ) && self.store.accounts().map(|a| a.len() > 1).unwrap_or(false);
        for (m, g) in messages.iter().zip(&groups) {
            let is_vip = !m.from_addr.is_empty() && vip_addrs.contains(&m.from_addr.to_ascii_lowercase());
            self.list.append(&self.row(m, *g, &now, &sent_folders, show_acct_dot, is_vip));
        }
        // A reused UID (or a surviving sibling in the same conversation)
        // must not keep an obsolete sender and body in the reading pane.
        let still_exists = self.current.borrow().as_ref()
            .is_some_and(|c| self.store.is_current_message(c).unwrap_or(false));
        let keep = self.current.borrow().as_ref().and_then(|c| {
            messages.iter().position(|m| {
                m.account == c.account && ((m.uid == c.uid && m.folder == c.folder)
                    || (self.settings.borrow().conversations && m.thread_key == c.thread_key))
            })
        });
        *self.messages.borrow_mut() = messages;
        *self.groups.borrow_mut() = groups;
        if !still_exists {
            *self.current.borrow_mut() = None;
            self.thread.borrow_mut().clear();
            self.show_current();
        } else if !self.select_mode.get() {
            // Keep reading when the message just left a filtered view
            // (for example, opening an unread message in Unread).
            self.list.select_row(keep.and_then(|i| self.list.row_at_index(i as i32)).as_ref());
        }
        self.busy.set(false);
        self.update_select_bar();
        self.update_titles();
    }


    /// Drafts in the accounts' Drafts folders that were started elsewhere.
    pub(crate) fn drafts_elsewhere(&self) -> Vec<MessageSummary> {
        let mut all: Vec<MessageSummary> = self
            .store
            .accounts()
            .unwrap_or_default()
            .iter()
            .flat_map(|a| self.store.server_drafts(a).unwrap_or_default())
            .collect();
        all.sort_by_key(|m| std::cmp::Reverse(m.date));
        all
    }

    /// The folder the list is showing, when it is a single one.
    pub(crate) fn folder_in_view(&self) -> Option<(Account, hato_engine::Folder)> {
        let (name, folder) = match &*self.view.borrow() {
            View::Account(name) => (name.clone(), "INBOX".to_string()),
            View::Folder(name, folder) => (name.clone(), folder.clone()),
            _ => return None,
        };
        let account = self.store.account(&name).ok().flatten()?;
        let found = self.store.folders(&account).ok()?.into_iter().find(|f| f.name == folder)?;
        Some((account, found))
    }

    pub(crate) fn mark_all_read(self: &Rc<Self>) {
        let targets: Vec<(Account, String)> = match self.folder_in_view() {
            Some((a, f)) => vec![(a, f.name)],
            None if matches!(*self.view.borrow(), View::AllInboxes | View::Unread) => self
                .store
                .accounts()
                .unwrap_or_default()
                .into_iter()
                .map(|a| (a, "INBOX".to_string()))
                .collect(),
            None => Vec::new(),
        };
        let n: u32 = targets.iter().map(|(a, f)| self.store.queue_all_seen(a, f).unwrap_or(0)).sum();
        self.refresh();
        self.toast(&match n {
            0 => "Everything here is already read".to_string(),
            1 => "1 message marked as read".to_string(),
            n => format!("{n} messages marked as read"),
        });
    }

    pub(crate) fn empty_folder(self: &Rc<Self>) {
        let Some((account, folder)) = self.folder_in_view().filter(|(_, f)| matches!(f.role, Role::Trash | Role::Junk)) else {
            self.toast("Open the Trash or Junk folder first");
            return;
        };
        let trash = folder.role == Role::Trash;
        let ask = adw::AlertDialog::builder()
            .heading(if trash { "Empty the Trash?" } else { "Empty Junk?" })
            .body(if trash {
                "Everything in it is deleted from the mail server for good."
            } else {
                "Everything in it is moved to the Trash."
            })
            .default_response("cancel")
            .close_response("cancel")
            .build();
        ask.add_response("cancel", "Cancel");
        ask.add_response("empty", "Empty");
        ask.set_response_appearance("empty", adw::ResponseAppearance::Destructive);
        let ui = self.clone();
        ask.connect_response(None, move |_, response| {
            if response != "empty" {
                return;
            }
            match ui.store.queue_empty(&account, &folder.name) {
                Ok(n) => {
                    *ui.current.borrow_mut() = None;
                    ui.refresh();
                    ui.toast(&format!("{n} messages removed"));
                }
                Err(e) => ui.toast(&e.to_string()),
            }
        });
        ask.present(Some(&self.window));
    }

    /// Asks for a folder name, then calls `then` with it.
    pub(crate) fn ask_name(self: &Rc<Self>, heading: &str, start: &str, ok: &str, then: impl Fn(String) + 'static) {
        let entry = gtk::Entry::builder().text(start).activates_default(true).build();
        entry.update_property(&[gtk::accessible::Property::Label("Folder name")]);
        let ask = adw::AlertDialog::builder()
            .heading(heading)
            .extra_child(&entry)
            .default_response("ok")
            .close_response("cancel")
            .build();
        ask.add_response("cancel", "Cancel");
        ask.add_response("ok", ok);
        ask.set_response_appearance("ok", adw::ResponseAppearance::Suggested);
        ask.set_focus(Some(&entry));
        ask.connect_response(None, move |_, response| {
            let name = entry.text().trim().to_string();
            if response == "ok" && !name.is_empty() {
                then(name);
            }
        });
        ask.present(Some(&self.window));
    }

    /// Runs a change to the account's folders on the server, then shows it.
    pub(crate) fn change_folders<W>(self: &Rc<Self>, account: Account, done: &'static str, next_view: Option<View>, work: W)
    where
        W: FnOnce(&Store, &tokio::runtime::Runtime, &Account, &str) -> hato_engine::Result<()> + Send + 'static,
    {
        if self.syncing.get() {
            self.toast("Wait for the current check to finish first");
            return;
        }
        let Some(db) = self.db.clone() else {
            self.toast("The sample mail has no folders to change");
            return;
        };
        self.syncing.set(true);
        let ui = self.clone();
        self.credential(&account.clone(), true, None, move |secret| {
            let Some(secret) = secret else {
                ui.finish_sync();
                return;
            };
            ui.sync_button.set_sensitive(false);
            let ui2 = ui.clone();
            let acct = account.clone();
            let secret_copy = secret.clone();
            worker::run(
                db,
                move |store, rt| {
                    work(store, rt, &account, &secret)
                        .map_err(|e| (matches!(e, hato_engine::Error::SignIn(_)), plain(&e)))
                },
                move |result| {
                    ui2.finish_sync();
                    ui2.sync_button.set_sensitive(true);
                    match result {
                        Ok(Ok(())) => {
                            ui2.save_verified_secret(&acct, &secret_copy);
                            if let Some(view) = next_view {
                                *ui2.view.borrow_mut() = view;
                                *ui2.current.borrow_mut() = None;
                            }
                            ui2.rebuild_nav();
                            ui2.toast(done);
                        }
                        Ok(Err((sign_in, why))) => {
                            if sign_in {
                                ui2.mark_sign_in_rejected(&acct);
                            }
                            ui2.toast(&why);
                        }
                        Err(why) => ui2.toast(&why),
                    }
                },
            );
        });
    }

    pub(crate) fn new_folder(self: &Rc<Self>) {
        let accounts = self.store.accounts().unwrap_or_default();
        let account = match (self.folder_in_view(), accounts.len()) {
            (Some((a, _)), _) => a,
            (None, 1) => accounts[0].clone(),
            _ => {
                self.toast("Choose an account in the sidebar first");
                return;
            }
        };
        let ui = self.clone();
        self.ask_name(&format!("New Folder in {}", account.name), "", "Create", move |name| {
            ui.change_folders(account.clone(), "Folder created", None, move |store, rt, a, secret| {
                rt.block_on(hato_engine::create_folder(store, a, secret, &name))
            });
        });
    }

    pub(crate) fn rename_folder(self: &Rc<Self>) {
        let Some((account, folder)) = self.folder_in_view().filter(|(_, f)| f.role == Role::Other) else {
            self.toast("Open one of your own folders first");
            return;
        };
        let ui = self.clone();
        self.ask_name("Rename Folder", &folder.display, "Rename", move |name| {
            let from = folder.name.clone();
            let next = Some(View::Account(account.name.clone()));
            ui.change_folders(account.clone(), "Folder renamed", next, move |store, rt, a, secret| {
                rt.block_on(hato_engine::rename_folder(store, a, secret, &from, &name))
            });
        });
    }

    pub(crate) fn delete_folder(self: &Rc<Self>) {
        let Some((account, folder)) = self.folder_in_view().filter(|(_, f)| f.role == Role::Other) else {
            self.toast("Open one of your own folders first");
            return;
        };
        let ask = adw::AlertDialog::builder()
            .heading(format!("Delete {}?", folder.display))
            .body("The folder and all the mail in it are deleted from the mail server for good.")
            .default_response("cancel")
            .close_response("cancel")
            .build();
        ask.add_response("cancel", "Cancel");
        ask.add_response("delete", "Delete");
        ask.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        let ui = self.clone();
        ask.connect_response(None, move |_, response| {
            if response != "delete" {
                return;
            }
            let name = folder.name.clone();
            let next = Some(View::Account(account.name.clone()));
            ui.change_folders(account.clone(), "Folder deleted", next, move |store, rt, a, secret| {
                rt.block_on(hato_engine::delete_folder(store, a, secret, &name))
            });
        });
        ask.present(Some(&self.window));
    }

    pub(crate) fn update_titles(&self) {
        let searching = !self.search.borrow().trim().is_empty();
        self.older_button
            .set_visible(!searching && !self.partial_folders().is_empty());
        let is_mail_view = !matches!(&*self.view.borrow(), View::Drafts | View::Outbox);
        self.server_search_button
            .set_visible(searching && self.db.is_some() && is_mail_view);
        self.select_button.set_visible(is_mail_view);
        self.filter_bar.set_visible(
            is_mail_view && !matches!(&*self.view.borrow(), View::Unread | View::Flagged),
        );
        let unread_total = self.store.unread_total().unwrap_or(0) as usize;
        let vip_unread = self.store.vip_unread_total().unwrap_or(0) as usize;
        let today_unread = self.store.today_unread_total(today_start_unix()).unwrap_or(0) as usize;
        let flagged_total = self.store.flagged_total().unwrap_or(0) as usize;
        let reminder_total = self.store.reminder_total().unwrap_or(0) as usize;
        let unread_by_account = self.store.account_unread_counts().unwrap_or_default();
        let drafts = self.store.drafts().map(|d| d.len()).unwrap_or(0) + self.drafts_elsewhere().len();
        let waiting = self.store.outbox_count().unwrap_or(0) as usize;
        // Cache folders per account once instead of querying per folder row.
        let mut folders_by_account: HashMap<String, Vec<hato_engine::Folder>> = HashMap::new();
        for a in self.store.accounts().unwrap_or_default() {
            if let Ok(fs) = self.store.folders(&a) {
                folders_by_account.insert(a.name, fs);
            }
        }
        for (view, label) in self.nav_counts.borrow().iter() {
            let n = match view {
                View::AllInboxes | View::Unread => unread_total,
                View::Vips => vip_unread,
                View::Today => today_unread,
                View::Flagged => flagged_total,
                View::RemindMe => reminder_total,
                View::Drafts => drafts,
                View::Outbox => waiting,
                View::Account(name) => unread_by_account.get(name).copied().unwrap_or(0) as usize,
                View::Folder(name, folder) => folders_by_account
                    .get(name)
                    .and_then(|fs| fs.iter().find(|f| &f.name == folder))
                    .map(|f| f.unread as usize)
                    .unwrap_or(0),
            };
            label.set_label(&if n > 0 { n.to_string() } else { String::new() });
        }
        let view = self.view.borrow().clone();
        let title = match &view {
            View::AllInboxes => "All Inboxes".to_string(),
            View::Vips => "VIPs".to_string(),
            View::Today => "Today".to_string(),
            View::Unread => "Unread".to_string(),
            View::Flagged => "Flagged".to_string(),
            View::RemindMe => "Remind Me".to_string(),
            View::Drafts => "Drafts".to_string(),
            View::Outbox => "Outbox".to_string(),
            View::Account(name) => name.clone(),
            View::Folder(name, folder) => folders_by_account
                .get(name)
                .and_then(|fs| fs.iter().find(|f| &f.name == folder))
                .map(|f| folder_label(f).to_string())
                .unwrap_or_else(|| folder.clone()),
        };
        let shown = self.messages.borrow().len();
        let unread_shown = self.groups.borrow().iter().filter(|g| g.unread).count();
        let sub = if self.select_mode.get() && is_mail_view {
            let n = self.selected.borrow().len();
            if n == 0 {
                "Select conversations".to_string()
            } else {
                format!("{n} selected")
            }
        } else if view == View::Outbox {
            match waiting {
                0 => "Nothing waiting".to_string(),
                1 => "1 message waiting to be sent".to_string(),
                n => format!("{n} messages waiting to be sent"),
            }
        } else if view == View::Drafts {
            match drafts {
                0 => "No drafts".to_string(),
                1 => "1 draft".to_string(),
                n => format!("{n} drafts"),
            }
        } else if view == View::RemindMe && self.search.borrow().trim().is_empty() {
            match shown {
                0 => "No reminders".to_string(),
                1 => "1 reminder".to_string(),
                n => format!("{n} reminders"),
            }
        } else if !self.search.borrow().trim().is_empty() {
            format!("{shown} found")
        } else if unread_shown > 0 {
            format!("{unread_shown} unread")
        } else if shown == 0 {
            "No mail".to_string()
        } else {
            "All read".to_string()
        };
        self.list_title.set_title(&title);
        self.list_title.set_subtitle(&sub);
    }

    /// Rebuilds the mailboxes in the sidebar, after accounts change.
    pub(crate) fn rebuild_nav(self: &Rc<Self>) {
        self.busy.set(true);
        self.nav.remove_all();
        let mut views: Vec<Option<View>> = Vec::new();
        let mut counts: Vec<(View, gtk::Label)> = Vec::new();
        fn add_section(nav: &gtk::ListBox, views: &mut Vec<Option<View>>, title: &str) {
            let head = gtk::Label::builder().label(title).xalign(0.0).css_classes(["hato-section"]).build();
            let row = gtk::ListBoxRow::builder().child(&head).selectable(false).activatable(false).build();
            nav.append(&row);
            views.push(None);
        }
        fn add_item(
            nav: &gtk::ListBox,
            views: &mut Vec<Option<View>>,
            counts: &mut Vec<(View, gtk::Label)>,
            icon: &str,
            name: &str,
            view: View,
        ) {
            let (row, count) = nav_row(icon, name, 0);
            nav.append(&row);
            views.push(Some(view.clone()));
            counts.push((view, count));
        }
        add_section(&self.nav, &mut views, "Favourites");
        add_item(&self.nav, &mut views, &mut counts, "mail-read-symbolic", "All Inboxes", View::AllInboxes);
        add_item(&self.nav, &mut views, &mut counts, "emblem-favorite-symbolic", "VIPs", View::Vips);
        add_item(&self.nav, &mut views, &mut counts, "starred-symbolic", "Flagged", View::Flagged);
        add_item(&self.nav, &mut views, &mut counts, "alarm-symbolic", "Remind Me", View::RemindMe);
        add_item(&self.nav, &mut views, &mut counts, "document-edit-symbolic", "Drafts", View::Drafts);
        // The Outbox shows only while something is waiting in it.
        if self.store.outbox_count().unwrap_or(0) > 0 || *self.view.borrow() == View::Outbox {
            add_item(&self.nav, &mut views, &mut counts, "mail-send-symbolic", "Outbox", View::Outbox);
        }
        let accounts = self.store.accounts().unwrap_or_default();
        if !accounts.is_empty() {
            add_section(&self.nav, &mut views, "Accounts");
        }
        for a in &accounts {
            let (row, count) = nav_row("avatar-default-symbolic", &a.name, 0);
            row.insert_child_after(&account_dot(&a.name), row.first_child().as_ref());
            self.nav.append(&row);
            views.push(Some(View::Account(a.name.clone())));
            counts.push((View::Account(a.name.clone()), count));
            // The account's other folders, once a sync has listed them.
            for f in self.store.folders(a).unwrap_or_default() {
                let icon = match f.role {
                    Role::Inbox => continue,
                    Role::Sent => "mail-send-symbolic",
                    Role::Archive => "folder-symbolic",
                    Role::Trash => "user-trash-symbolic",
                    Role::Junk => "dialog-warning-symbolic",
                    Role::Drafts => "document-edit-symbolic",
                    Role::Other => "folder-symbolic",
                };
                let (row, count) = nav_row(icon, folder_label(&f), 18);
                self.nav.append(&row);
                let view = View::Folder(a.name.clone(), f.name.clone());
                views.push(Some(view.clone()));
                counts.push((view, count));
            }
        }
        add_section(&self.nav, &mut views, "Smart Mailboxes");
        add_item(&self.nav, &mut views, &mut counts, "x-office-calendar-symbolic", "Today", View::Today);
        add_item(&self.nav, &mut views, &mut counts, "mail-unread-symbolic", "Unread", View::Unread);

        let default_at = views
            .iter()
            .position(|v| v.as_ref() == Some(&View::AllInboxes))
            .unwrap_or(0);
        let at = views
            .iter()
            .position(|v| v.as_ref() == Some(&*self.view.borrow()))
            .unwrap_or_else(|| {
                *self.view.borrow_mut() = View::AllInboxes;
                default_at
            });
        *self.nav_views.borrow_mut() = views;
        *self.nav_counts.borrow_mut() = counts;
        self.nav.select_row(self.nav.row_at_index(at as i32).as_ref());
        self.busy.set(false);
        self.refresh();
    }


    /// Turns multi-select mode on or off for the message list.
    pub(crate) fn set_select_mode(self: &Rc<Self>, on: bool) {
        if on && matches!(*self.view.borrow(), View::Drafts | View::Outbox) {
            self.select_button.set_active(false);
            return;
        }
        if self.select_mode.get() == on {
            return;
        }
        self.select_mode.set(on);
        if !on {
            self.selected.borrow_mut().clear();
        }
        self.select_button.set_active(on);
        self.list.set_selection_mode(if on {
            gtk::SelectionMode::None
        } else {
            gtk::SelectionMode::Single
        });
        self.select_bar.set_revealed(on);
        self.refresh();
    }

    /// Syncs the bottom bulk-action bar count, button sensitivity, and header subtitle.
    pub(crate) fn update_select_bar(&self) {
        let n = self.selected.borrow().len();
        self.select_actions.set_sensitive(n > 0);
        self.select_count
            .set_label(&if n > 0 { n.to_string() } else { String::new() });
        if self.select_mode.get() {
            let sub = if n == 0 {
                "Select conversations".to_string()
            } else {
                format!("{n} selected")
            };
            self.list_title.set_subtitle(&sub);
        }
    }

    /// Selects every visible conversation, or clears the selection when all are already selected.
    pub(crate) fn toggle_select_all(self: &Rc<Self>) {
        if !self.select_mode.get() {
            return;
        }
        let all: Vec<MsgKey> = self.messages.borrow().iter().map(msg_key).collect();
        let all_selected = !all.is_empty() && all.iter().all(|k| self.selected.borrow().contains(k));
        {
            let mut sel = self.selected.borrow_mut();
            sel.clear();
            if !all_selected {
                sel.extend(all);
            }
        }
        // Sync row checkboxes in place so the scroll position stays put.
        self.busy.set(true);
        let sel = self.selected.borrow();
        let msgs = self.messages.borrow();
        for (i, m) in msgs.iter().enumerate() {
            if let Some(row) = self.list.row_at_index(i as i32) {
                if let Some(hbox) = row.child().and_downcast::<gtk::Box>() {
                    if let Some(check) = hbox.first_child().and_downcast::<gtk::CheckButton>() {
                        check.set_active(sel.contains(&msg_key(m)));
                    }
                }
            }
        }
        drop(msgs);
        drop(sel);
        self.busy.set(false);
        self.update_select_bar();
    }

    /// Expands selected list rows into all unique messages in those conversations
    /// within each row's current folder (keeping Sent replies intact).
    pub(crate) fn expand_selected(&self, rows: &[MessageSummary]) -> Vec<MessageSummary> {
        let together = self.settings.borrow().conversations;
        let mut accounts: HashMap<String, Option<Account>> = HashMap::new();
        let mut seen: HashSet<MsgKey> = HashSet::new();
        let mut out = Vec::new();
        for m in rows {
            let group = if together {
                let acct = accounts
                    .entry(m.account.clone())
                    .or_insert_with(|| self.store.account(&m.account).ok().flatten());
                match acct.as_ref() {
                    Some(acct) => self
                        .store
                        .conversation_in(acct, &m.folder, &m.thread_key)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|t| t.folder == m.folder)
                        .collect(),
                    None => Vec::new(),
                }
            } else {
                Vec::new()
            };
            let items = if group.is_empty() { vec![m.clone()] } else { group };
            for item in items {
                if seen.insert(msg_key(&item)) {
                    out.push(item);
                }
            }
        }
        out
    }

    /// Runs a bulk action on all selected conversations, offering a single Undo toast.
    pub(crate) fn bulk_act(self: &Rc<Self>, kind: BulkAction, confirmed: Option<&[MessageSummary]>) {
        let sel = self.selected.borrow().clone();
        if sel.is_empty() {
            return;
        }
        let rows: Vec<MessageSummary> = self
            .messages
            .borrow()
            .iter()
            .filter(|m| sel.contains(&msg_key(m)))
            .cloned()
            .collect();
        if rows.is_empty() {
            return;
        }
        let conv_count = rows.len();
        let targets = self.expand_selected(&rows);

        // Cache account roles needed by Archive / Junk / Delete.
        let mut accounts: HashMap<String, Option<Account>> = HashMap::new();
        let mut role_folders: HashMap<(String, u8), Option<String>> = HashMap::new();
        let mut role_folder = |account_name: &str, role: Role| -> Option<String> {
            let key = (account_name.to_string(), role as u8);
            if let Some(cached) = role_folders.get(&key) {
                return cached.clone();
            }
            let acct = accounts
                .entry(account_name.to_string())
                .or_insert_with(|| self.store.account(account_name).ok().flatten());
            let found = acct
                .as_ref()
                .and_then(|a| self.store.folder_with_role(a, role).ok().flatten());
            role_folders.insert(key, found.clone());
            found
        };

        let any_permanent = kind == BulkAction::Delete
            && targets
                .iter()
                .any(|t| role_folder(&t.account, Role::Trash).as_deref() == Some(t.folder.as_str()));
        if confirmed.is_some_and(|messages| messages != targets) {
            self.toast("The selection changed. Review it before deleting");
            return;
        }
        if any_permanent && confirmed.is_none() {
            let ask = adw::AlertDialog::builder()
                .heading("Delete Selected for Good?")
                .body("Selected mail in the Trash will be removed from the mail server permanently.")
                .default_response("cancel")
                .close_response("cancel")
                .build();
            ask.add_response("cancel", "Cancel");
            ask.add_response("delete", "Delete");
            ask.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
            let ui = self.clone();
            ask.connect_response(None, move |_, response| {
                if response == "delete" {
                    ui.bulk_act(BulkAction::Delete, Some(&targets));
                }
            });
            ask.present(Some(&self.window));
            return;
        }

        let mut edits = Vec::new();
        let mut affected: HashSet<MsgKey> = HashSet::new();
        for t in &targets {
            let uid = t.uid;
            let edit = match kind {
                BulkAction::MarkRead if t.seen => continue,
                BulkAction::MarkUnread if !t.seen => continue,
                BulkAction::MarkRead | BulkAction::MarkUnread => {
                    Pending::Act(Action::SetSeen { uid, seen: kind == BulkAction::MarkRead })
                }
                BulkAction::Archive => {
                    if role_folder(&t.account, Role::Archive).as_deref() == Some(t.folder.as_str()) {
                        continue;
                    }
                    Pending::Act(Action::Archive { uid })
                }
                BulkAction::Junk => match role_folder(&t.account, Role::Junk) {
                    Some(jf) if jf == t.folder => Pending::Move { uid, to: "INBOX".into() },
                    Some(_) => Pending::Act(Action::Junk { uid }),
                    None => {
                        self.toast("One of the selected accounts has no Junk folder");
                        return;
                    }
                },
                BulkAction::Delete => Pending::Act(Action::Delete { uid }),
            };
            edits.push((t, edit));
            affected.insert(msg_key(t));
        }

        if edits.is_empty() {
            let msg = match kind {
                BulkAction::MarkRead => "Selected mail is already read",
                BulkAction::MarkUnread => "Selected mail is already unread",
                BulkAction::Archive => "Selected mail is already in the Archive",
                BulkAction::Junk => "No Junk folder is available for the selected accounts",
                BulkAction::Delete => "Nothing could be deleted",
            };
            self.toast(msg);
            return;
        }

        let Some(tickets) = self.queue_selection(&edits) else { return };

        // Keep the reading pane consistent when the open conversation was affected.
        let cur_affected = self
            .current
            .borrow()
            .as_ref()
            .map(|c| affected.contains(&msg_key(c)))
            .unwrap_or(false);
        match kind {
            BulkAction::MarkRead | BulkAction::MarkUnread => {
                let seen = kind == BulkAction::MarkRead;
                if let Some(c) = self.current.borrow_mut().as_mut() {
                    if affected.contains(&msg_key(c)) {
                        c.seen = seen;
                    }
                }
                for t in self.thread.borrow_mut().iter_mut() {
                    if affected.contains(&msg_key(t)) {
                        t.seen = seen;
                    }
                }
                if cur_affected {
                    self.show_current();
                }
            }
            BulkAction::Archive | BulkAction::Junk | BulkAction::Delete => {
                if cur_affected {
                    *self.current.borrow_mut() = None;
                    self.thread.borrow_mut().clear();
                    self.show_current();
                }
            }
        }

        let label = bulk_undo_label(kind, conv_count, any_permanent);
        self.offer_undo(&label, tickets);
        self.set_select_mode(false);
    }

}

#[cfg(test)]
mod tests {
    use super::{bulk_undo_label, folder_label, BulkAction};
    use hato_engine::{Folder, Role};

    #[test]
    fn bulk_undo_labels_handle_single_and_plural_actions() {
        assert_eq!(bulk_undo_label(BulkAction::MarkRead, 1, false), "Marked read");
        assert_eq!(bulk_undo_label(BulkAction::MarkRead, 3, false), "Marked 3 conversations read");
        assert_eq!(bulk_undo_label(BulkAction::Archive, 2, false), "Archived 2 conversations");
        assert_eq!(bulk_undo_label(BulkAction::Delete, 1, false), "Moved to Trash");
        assert_eq!(
            bulk_undo_label(BulkAction::Delete, 4, true),
            "Deleted 4 conversations for good at the next check"
        );
    }

    #[test]
    fn folder_label_strips_gmail_container_prefix_for_other_folders() {
        let mk = |display: &str, role: Role| Folder {
            name: display.to_string(),
            display: display.to_string(),
            role,
            total: 0,
            unread: 0,
            last_sync: None,
            partial: false,
        };
        assert_eq!(folder_label(&mk("[Gmail]/Important", Role::Other)), "Important");
        assert_eq!(folder_label(&mk("[Google Mail]/Receipts", Role::Other)), "Receipts");
        assert_eq!(folder_label(&mk("[Gmail]/All Mail", Role::Archive)), "Archive");
        assert_eq!(folder_label(&mk("Work", Role::Other)), "Work");
    }

    #[test]
    fn selected_rows_and_quick_replies_do_not_follow_recycled_uids() {
        let store = hato_engine::Store::open_in_memory().unwrap();
        store.fill_with_demo_mail(1_800_000_000).unwrap();
        let mut row = store.all_inboxes(1).unwrap().pop().unwrap();
        row.message_id = None;
        let key = crate::msg_key(&row);
        row.seen = !row.seen;
        row.flagged = !row.flagged;
        row.has_body = !row.has_body;
        assert_eq!(key, crate::msg_key(&row));
        row.subject.push_str(" replacement");
        assert_ne!(key, crate::msg_key(&row));
        assert_ne!(key, crate::quick_key(&row));
    }
}
