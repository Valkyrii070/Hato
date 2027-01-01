//! Reading pane rendering, stacked conversation cards, message actions
//! (archive, delete, move, flag, read/unread, junk, undo), Quick-Reply, printing, and dialogs.

use crate::html::{has_remote_pictures, is_allowed_internal_navigation, parse_mailto, printable_page, safe_page};
use crate::invite::is_calendar_attachment;
use crate::list::folder_label;
use crate::{clock, compose, format_schedule_time, human_size, long_date, schedule_presets, unix_now, who, Ui, APP_ID};
use adw::prelude::*;
use gtk::{gio, glib, pango};
use hato_engine::{Action, MessageBody, MessageSummary, Role, UnsubscribeInfo};
use std::cell::Cell;
use std::rc::Rc;
use webkit::prelude::*;

fn attachment_content(name: &str, size: usize) -> gtk::Box {
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let image = gtk::Image::from_icon_name(crate::attachment_icon(name));
    image.add_css_class("accent");
    inner.append(&image);
    inner.append(&gtk::Label::builder()
        .label(name)
        .ellipsize(pango::EllipsizeMode::Middle)
        .max_width_chars(25)
        .build());
    inner.append(&gtk::Label::builder().label(human_size(size)).css_classes(["caption", "hato-dim"]).build());
    inner
}

impl Ui {
    // ----- the reading pane -----

    /// Builds one compact clickable collapsed card for another message in the thread.
    pub(crate) fn collapsed_thread_card(self: &Rc<Self>, t: &MessageSummary, now: &glib::DateTime) -> gtk::Button {
        let from_me = self.is_sent_folder(&t.account, &t.folder);
        let name = if from_me { "You" } else { who(t) };
        let avatar = adw::Avatar::new(26, Some(name), true);
        let sender = gtk::Label::builder()
            .label(name)
            .ellipsize(pango::EllipsizeMode::End)
            .max_width_chars(24)
            .css_classes(["hato-sender"])
            .build();
        let preview = gtk::Label::builder()
            .label(&t.preview)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["hato-dim"])
            .build();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.set_valign(gtk::Align::Center);
        row.append(&avatar);
        row.append(&sender);
        row.append(&preview);
        if t.has_attachments {
            let clip = gtk::Image::from_icon_name("mail-attachment-symbolic");
            clip.add_css_class("dim-label");
            row.append(&clip);
        }
        if t.flagged {
            let star = gtk::Image::from_icon_name("starred-symbolic");
            star.add_css_class("hato-star");
            row.append(&star);
        }
        row.append(&gtk::Label::builder().label(clock(t.date, now)).css_classes(["hato-time"]).build());

        let button = gtk::Button::builder()
            .child(&row)
            .tooltip_text(format!("Expand message from {name} ({})", long_date(t.date)))
            .css_classes(["hato-thread-collapsed"])
            .build();
        let ui = self.clone();
        let t = t.clone();
        button.connect_clicked(move |_| {
            *ui.current.borrow_mut() = Some(t.clone());
            ui.show_current();
        });
        button
    }

    /// Fills the reading pane from `current` and `thread` as stacked collapsible cards.
    pub(crate) fn show_current(self: &Rc<Self>) {
        let current = self.current.borrow().clone();
        self.actions.set_sensitive(current.is_some());
        let Some(m) = current else {
            let welcome = self.db.is_some() && self.store.accounts().map(|a| a.is_empty()).unwrap_or(false);
            self.stack.set_visible_child_name(if welcome { "welcome" } else { "empty" });
            return;
        };

        while let Some(child) = self.thread_before.first_child() {
            self.thread_before.remove(&child);
        }
        while let Some(child) = self.thread_after.first_child() {
            self.thread_after.remove(&child);
        }
        let thread = self.thread.borrow().clone();
        let now = self.now();
        let active_pos = thread
            .iter()
            .position(|t| t.uid == m.uid && t.folder == m.folder && t.account == m.account)
            .unwrap_or_else(|| thread.len().saturating_sub(1));

        let mut before_count = 0usize;
        let mut after_count = 0usize;
        for (i, t) in thread.iter().enumerate() {
            if i == active_pos {
                continue;
            }
            let card = self.collapsed_thread_card(t, &now);
            if i < active_pos {
                self.thread_before.append(&card);
                before_count += 1;
            } else {
                self.thread_after.append(&card);
                after_count += 1;
            }
        }
        self.thread_before_scroll.set_visible(before_count > 0);
        self.thread_after_scroll.set_visible(after_count > 0);

        let folder_display = self
            .store
            .account(&m.account)
            .ok()
            .flatten()
            .and_then(|a| self.store.folders(&a).ok())
            .and_then(|fs| {
                let base = self.thread_base.borrow().clone();
                fs.into_iter().find(|f| f.name == base).map(|f| {
                    if f.role == Role::Inbox {
                        "Inbox".to_string()
                    } else {
                        folder_label(&f).to_string()
                    }
                })
            })
            .unwrap_or_else(|| self.thread_base.borrow().clone());
        let count_label = match thread.len() {
            0 | 1 => "1 message".to_string(),
            n => format!("{n} messages"),
        };
        self.thread_meta
            .set_label(&format!("{count_label}  ·  {}  ·  {folder_display}", m.account));

        self.show_message();
        self.stack.set_visible_child_name("message");
    }

    /// Shows `current` itself inside the expanded message card.
    pub(crate) fn show_message(self: &Rc<Self>) {
        let Some(m) = self.current.borrow().clone() else { return };
        self.subject.set_label(if m.subject.trim().is_empty() { "No subject" } else { &m.subject });
        self.avatar.set_text(Some(who(&m)));
        self.from.set_label(who(&m));
        self.msg_star.set_visible(m.flagged);
        self.meta.set_label(&if m.to.is_empty() {
            m.from_addr.clone()
        } else {
            format!("To: {}", m.to)
        });
        let now = self.now();
        let stamp = glib::DateTime::from_unix_local(m.date)
            .and_then(|t| {
                let format = if t.year() != now.year() {
                    "%b %-e, %Y"
                } else if t.day_of_year() == now.day_of_year() {
                    "Today at %H:%M"
                } else {
                    "%b %-e, %H:%M"
                };
                t.format(format)
            })
            .unwrap_or_default();
        self.msg_date.set_label(&stamp);
        self.msg_date.set_tooltip_text(Some(&long_date(m.date)));
        self.meta.set_tooltip_text(Some(&self.meta.text()));

        self.set_flag_icon(m.flagged);
        self.refresh_read_menu(&m);
        let trusted_sender = self.store.sender_images_trusted(&m.from_addr).unwrap_or(false);
        self.pictures_allowed
            .set(self.settings.borrow().remote_images || trusted_sender);

        let body = self.body_of(&m);
        // Show the same Reply-To override used by Outgoing::in_conversation.
        // A downloaded body may re-render this card while the user types.
        let target = body.as_ref().and_then(|b| hato_engine::reply_address(&b.raw));
        let address = target.as_deref().unwrap_or(&m.from_addr);
        let display = target.as_deref().unwrap_or_else(|| who(&m));
        self.quick_reply.set_placeholder_text(Some(&format!("Reply to {display}…")));
        self.quick_recipient.set_label(&format!("Reply to {address}"));
        self.quick_recipient.set_tooltip_text(Some(address));
        self.quick_reply.update_property(&[gtk::accessible::Property::Label(&format!("Reply to {address}"))]);
        let key = crate::quick_key(&m);
        if self.quick_message.borrow().as_ref() != Some(&key) {
            let mut drafts = self.quick_drafts.borrow_mut();
            let text = self.quick_reply.text();
            if let Some(previous) = self.quick_message.replace(Some(key.clone())) {
                if !text.is_empty() {
                    drafts.insert(previous, text.to_string());
                }
            }
            self.quick_reply.set_text(&drafts.remove(&key).unwrap_or_default());
        }
        let unsub = body.as_ref().and_then(|b| hato_engine::unsubscribe_info(&b.raw));
        self.show_unsubscribe_bar(&m, unsub);
        let remind_at = self.store.reminder_for(&m.account, &m.folder, m.uid).ok().flatten();
        self.show_reminder_bar(&m, remind_at);

        let invite = body.as_ref().and_then(|b| hato_engine::calendar_invite(&b.raw));
        let has_invite = invite.is_some();
        self.show_calendar_invite(&m, invite);

        self.files.remove_all();
        let infos: Vec<_> = body
            .as_ref()
            .map(|b| hato_engine::attachments(&b.raw))
            .unwrap_or_default()
            .into_iter()
            .filter(|info| !has_invite || !is_calendar_attachment(info))
            .collect();
        let remote_parts = if infos.is_empty() && !has_invite {
            self.store
                .account(&m.account)
                .ok()
                .flatten()
                .and_then(|acct| self.store.message_parts(&acct, &m.folder, m.uid).ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let total_files = infos.len() + remote_parts.len();
        self.files.set_visible(total_files > 0);
        for info in infos {
            let inner = attachment_content(&info.name, info.size);
            let button = gtk::Button::builder()
                .child(&inner)
                .tooltip_text(format!("Save {}", info.name))
                .css_classes(["hato-chip"])
                .build();
            let ui = self.clone();
            let m = m.clone();
            button.connect_clicked(move |_| ui.save_attachment(&m, info.index, &info.name));
            self.files.insert(&button, -1);
        }
        for part in remote_parts {
            let inner = attachment_content(&part.name, part.size as usize);
            let button = gtk::Button::builder()
                .child(&inner)
                .tooltip_text(format!("Download and save {}", part.name))
                .css_classes(["hato-chip"])
                .build();
            let ui = self.clone();
            let m = m.clone();
            let section = part.section.clone();
            let name = part.name.clone();
            button.connect_clicked(move |_| ui.save_remote_attachment(&m, &section, &name));
            self.files.insert(&button, -1);
        }
        if total_files >= 2 {
            let inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            inner.append(&gtk::Image::from_icon_name("document-save-symbolic"));
            inner.append(&gtk::Label::new(Some("Save All")));
            let save_all = gtk::Button::builder()
                .child(&inner)
                .tooltip_text("Save all attachments to a folder")
                .css_classes(["hato-chip"])
                .build();
            let ui = self.clone();
            let m = m.clone();
            save_all.connect_clicked(move |_| ui.save_all_attachments(&m));
            self.files.insert(&save_all, -1);
        }
        let missing = body.is_none();
        self.show_body(body);
        if missing {
            self.fetch_current(m);
        }
    }

    /// Shows the Apple Mail–style mailing-list Unsubscribe banner when the message
    /// advertises a safe RFC 2369 / RFC 8058 `List-Unsubscribe` header.
    pub(crate) fn show_unsubscribe_bar(self: &Rc<Self>, m: &MessageSummary, info: Option<UnsubscribeInfo>) {
        while let Some(child) = self.unsubscribe_bar.first_child() {
            self.unsubscribe_bar.remove(&child);
        }
        let Some(info) = info else {
            self.unsubscribe_bar.set_visible(false);
            return;
        };
        self.unsubscribe_bar
            .append(&gtk::Image::from_icon_name("mail-read-symbolic"));
        let note = if info.one_click {
            "This message is from a mailing list (one-click unsubscribe supported)."
        } else {
            "This message is from a mailing list."
        };
        self.unsubscribe_bar.append(
            &gtk::Label::builder()
                .label(note)
                .xalign(0.0)
                .hexpand(true)
                .wrap(true)
                .build(),
        );
        let button = gtk::Button::builder()
            .label("Unsubscribe")
            .valign(gtk::Align::Center)
            .css_classes(["pill"])
            .build();
        let ui = self.clone();
        let sender = who(m).to_string();
        button.connect_clicked(move |_| {
            let body = if info.web.is_some() {
                "Hato will open the sender's unsubscribe page in your browser."
            } else {
                "Hato will prepare an unsubscribe email to this mailing list."
            };
            let ask = adw::AlertDialog::builder()
                .heading(format!("Unsubscribe from {sender}?"))
                .body(body)
                .default_response("cancel")
                .close_response("cancel")
                .build();
            ask.add_response("cancel", "Cancel");
            ask.add_response("unsubscribe", "Unsubscribe");
            ask.set_response_appearance("unsubscribe", adw::ResponseAppearance::Suggested);
            let ui2 = ui.clone();
            let info = info.clone();
            ask.connect_response(None, move |_, response| {
                if response != "unsubscribe" {
                    return;
                }
                if let Some(url) = &info.web {
                    gtk::UriLauncher::new(url).launch(Some(&ui2.window), gio::Cancellable::NONE, |_| {});
                } else if let Some(mailto) = &info.mailto {
                    if let Some(start) = parse_mailto(mailto) {
                        compose::open(&ui2, start);
                    } else {
                        ui2.toast("This unsubscribe link could not be opened");
                    }
                }
            });
            ask.present(Some(&ui.window));
        });
        self.unsubscribe_bar.append(&button);
        self.unsubscribe_bar.set_visible(true);
    }

    /// Shows the active Remind Me follow-up banner when a reminder is set on this message.
    pub(crate) fn show_reminder_bar(self: &Rc<Self>, m: &MessageSummary, remind_at: Option<i64>) {
        while let Some(child) = self.reminder_bar.first_child() {
            self.reminder_bar.remove(&child);
        }
        let Some(ts) = remind_at else {
            self.reminder_bar.set_visible(false);
            return;
        };
        self.reminder_bar
            .append(&gtk::Image::from_icon_name("alarm-symbolic"));
        self.reminder_bar.append(
            &gtk::Label::builder()
                .label(format!("Reminder set for {}", format_schedule_time(ts)))
                .xalign(0.0)
                .hexpand(true)
                .wrap(true)
                .build(),
        );
        let change = gtk::Button::builder()
            .label("Change")
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        {
            let ui = self.clone();
            change.connect_clicked(move |_| ui.open_remind_me());
        }
        let clear = gtk::Button::builder()
            .label("Clear")
            .valign(gtk::Align::Center)
            .css_classes(["pill"])
            .build();
        {
            let ui = self.clone();
            let m = m.clone();
            clear.connect_clicked(move |_| {
                if let Err(e) = ui.store.clear_reminder(&m.account, &m.folder, m.uid) {
                    ui.toast(&e.to_string());
                    return;
                }
                ui.show_reminder_bar(&m, None);
                ui.refresh_read_menu(&m);
                ui.refresh();
                ui.toast("Reminder cleared");
            });
        }
        self.reminder_bar.append(&change);
        self.reminder_bar.append(&clear);
        self.reminder_bar.set_visible(true);
    }

    /// Opens a dialog to schedule or clear a Remind Me follow-up for the current message.
    pub(crate) fn open_remind_me(self: &Rc<Self>) {
        let Some(m) = self.current.borrow().clone() else { return };
        let existing = self.store.reminder_for(&m.account, &m.folder, m.uid).ok().flatten();
        let choices = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .margin_top(6)
            .build();
        let body = match existing {
            Some(ts) => format!("Currently set for {}. Choose a new time:", format_schedule_time(ts)),
            None => "Choose when Hato should remind you about this message:".to_string(),
        };
        let dialog = adw::AlertDialog::builder()
            .heading("Remind Me")
            .body(body)
            .extra_child(&choices)
            .default_response("cancel")
            .close_response("cancel")
            .build();
        dialog.add_response("cancel", "Cancel");
        if existing.is_some() {
            dialog.add_response("clear", "Clear Reminder");
            dialog.set_response_appearance("clear", adw::ResponseAppearance::Destructive);
        }
        for (label, ts) in schedule_presets() {
            let btn = gtk::Button::builder()
                .label(&label)
                .css_classes(["pill"])
                .build();
            let ui = self.clone();
            let m = m.clone();
            let dialog = dialog.clone();
            btn.connect_clicked(move |_| {
                dialog.force_close();
                if let Err(e) = ui.store.set_reminder(&m.account, &m.folder, m.uid, ts) {
                    ui.toast(&e.to_string());
                    return;
                }
                ui.show_reminder_bar(&m, Some(ts));
                ui.refresh_read_menu(&m);
                ui.refresh();
                ui.toast(&format!("Reminder set for {}", format_schedule_time(ts)));
            });
            choices.append(&btn);
        }
        {
            let ui = self.clone();
            let m = m.clone();
            dialog.connect_response(None, move |_, response| {
                if response == "clear" {
                    if let Err(e) = ui.store.clear_reminder(&m.account, &m.folder, m.uid) {
                        ui.toast(&e.to_string());
                        return;
                    }
                    ui.show_reminder_bar(&m, None);
                    ui.refresh_read_menu(&m);
                    ui.refresh();
                    ui.toast("Reminder cleared");
                }
            });
        }
        dialog.present(Some(&self.window));
    }

    /// Fires desktop notifications once for any Remind Me follow-ups whose time has arrived.
    pub(crate) fn check_due_reminders(self: &Rc<Self>) {
        let Ok(due) = self.store.take_due_reminders(unix_now()) else { return };
        if due.is_empty() {
            return;
        }
        for m in &due {
            let title = if m.subject.trim().is_empty() {
                "Reminder: (No subject)".to_string()
            } else {
                format!("Reminder: {}", m.subject)
            };
            let note = gio::Notification::new(&title);
            note.set_body(Some(&format!("From {}", who(m))));
            note.set_default_action("app.show");
            let id = format!("reminder-{}-{}-{}", m.account, m.folder, m.uid);
            self.app.send_notification(Some(&id), &note);
        }
        let msg = if due.len() == 1 {
            format!("Reminder: {}", due[0].subject)
        } else {
            format!("{} reminders are due", due.len())
        };
        self.toast(&msg);
        self.refresh();
    }

    pub(crate) fn show_body(&self, body: Option<MessageBody>) {
        match body {
            Some(MessageBody { html: Some(html), raw, .. }) if !html.trim().is_empty() => {
                let allowed = self.pictures_allowed.get();
                self.pictures_bar.set_visible(!allowed && has_remote_pictures(&html));
                // Pictures that travel inside the message are put in place.
                let html = hato_engine::html_with_inline_images(&raw, &html);
                self.web.load_html(&safe_page(&html, allowed), None);
                self.body_stack.set_visible_child_name("html");
            }
            Some(b) => {
                self.pictures_bar.set_visible(false);
                self.body.set_label(b.text.trim_end());
                self.body_stack.set_visible_child_name("text");
            }
            None => {
                self.pictures_bar.set_visible(false);
                self.body.set_label("Downloading this message…");
                self.body_stack.set_visible_child_name("text");
            }
        }
    }

    pub(crate) fn set_flag_icon(&self, flagged: bool) {
        self.flag_button
            .set_icon_name(if flagged { "starred-symbolic" } else { "non-starred-symbolic" });
        self.flag_button
            .set_tooltip_text(Some(if flagged { "Remove Flag" } else { "Flag" }));
        self.msg_star.set_visible(flagged);
    }

    pub(crate) fn refresh_read_menu(&self, m: &MessageSummary) {
        let in_junk = self
            .store
            .account(&m.account)
            .ok()
            .flatten()
            .and_then(|a| self.store.folder_with_role(&a, Role::Junk).ok().flatten())
            .as_deref()
            == Some(self.thread_base.borrow().as_str());
        let is_vip = self.store.is_vip(&m.from_addr).unwrap_or(false);
        let has_reminder = self
            .store
            .reminder_for(&m.account, &m.folder, m.uid)
            .ok()
            .flatten()
            .is_some();
        self.update_read_menu(m.seen, in_junk, is_vip, has_reminder, who(m));
    }

    pub(crate) fn update_read_menu(
        &self,
        seen: bool,
        in_junk: bool,
        is_vip: bool,
        has_reminder: bool,
        sender: &str,
    ) {
        self.read_menu.remove_all();
        self.read_menu.append(
            Some(if seen { "Mark as Unread" } else { "Mark as Read" }),
            Some("win.toggle-unread"),
        );
        self.read_menu.append(
            Some(if has_reminder { "Change Reminder…" } else { "Remind Me…" }),
            Some("win.remind-me"),
        );
        if !sender.trim().is_empty() {
            let vip_label = if is_vip {
                format!("Remove {sender} from VIPs")
            } else {
                format!("Add {sender} to VIPs")
            };
            self.read_menu.append(Some(&vip_label), Some("win.toggle-vip"));
        }
        self.read_menu.append(
            Some(if in_junk { "Not Junk — Move to Inbox" } else { "Mark as Junk" }),
            Some("win.junk"),
        );
        self.read_menu.append(Some("Print…"), Some("win.print"));
        self.read_menu.append(Some("View Message Source…"), Some("win.view-source"));
    }

    /// Sends a quick inline reply from the bottom reading-pane pill, or opens full Compose if empty.
    pub(crate) fn submit_quick_reply(self: &Rc<Self>) {
        let Some(m) = self.current.borrow().clone() else { return };
        let text = self.quick_reply.text().trim().to_string();
        if text.is_empty() {
            compose::open(self, compose::Start::Reply(m));
            return;
        }
        compose::send_quick_reply(self, &m, &text);
    }

    // ----- acting on mail -----

    /// Does an action on a message: locally now, on the server at the next sync.
    /// Returns the ticket Undo needs, when the action was queued.
    pub(crate) fn act_on(&self, m: &MessageSummary, action: Action) -> Option<i64> {
        let account = self.store.account(&m.account).ok().flatten()?;
        match self.store.queue_in(&account, &m.folder, action) {
            Ok(ticket) => Some(ticket),
            Err(e) => {
                eprintln!("hato: {e}");
                None
            }
        }
    }

    pub(crate) fn open(ui: &Rc<Ui>, index: usize) {
        let Some(m) = ui.messages.borrow().get(index).cloned() else { return };
        let together = ui.settings.borrow().conversations;
        let mut thread = if together {
            ui.store
                .account(&m.account)
                .ok()
                .flatten()
                .and_then(|a| ui.store.conversation_in(&a, &m.folder, &m.thread_key).ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if thread.is_empty() {
            thread = vec![m.clone()];
        }
        thread.sort_by_key(|t| t.date);
        let unread: Vec<MessageSummary> = thread.iter().filter(|t| !t.seen).cloned().collect();
        if !unread.is_empty() {
            for t in &unread {
                ui.act_on(t, Action::SetSeen { uid: t.uid, seen: true });
            }
            for t in &mut thread {
                t.seen = true;
            }
        }
        // Open at the newest message of the conversation.
        *ui.thread_base.borrow_mut() = m.folder.clone();
        let shown = thread.last().cloned().unwrap_or(m);
        *ui.current.borrow_mut() = Some(shown);
        *ui.thread.borrow_mut() = thread;
        ui.show_current();
        ui.split.set_show_content(true);
        if !unread.is_empty() {
            // Rebuild the list once GTK has finished handling the click:
            // removing the clicked row from inside its own signal is unsafe.
            let ui = ui.clone();
            glib::idle_add_local_once(move || ui.refresh());
        }
    }

    /// Archives or deletes the open conversation, then opens the next one.
    pub(crate) fn remove_current(self: &Rc<Self>, archive: bool) {
        if self.current.borrow().is_none() {
            return;
        }
        let index = self.list.selected_row().map(|r| r.index()).unwrap_or(0);
        let base = self.thread_base.borrow().clone();
        // Your own replies stay in Sent; only the folder in view is cleared.
        let here: Vec<MessageSummary> = self.thread.borrow().iter().filter(|t| t.folder == base).cloned().collect();
        let Some(first) = here.first() else { return };
        let already = self.store.account(&first.account).ok().flatten().and_then(|a| {
            self.store
                .folder_with_role(&a, if archive { Role::Archive } else { Role::Trash })
                .ok()
                .flatten()
        });
        if already.as_deref() == Some(base.as_str()) && archive {
            self.toast("This is already in the Archive");
            return;
        }
        if already.as_deref() == Some(base.as_str()) && !self.confirmed_forever.replace(false) {
            // In the Trash, deleting is for good: ask first.
            let ask = adw::AlertDialog::builder()
                .heading("Delete for Good?")
                .body("This removes it from the Trash on the mail server too. It cannot be brought back.")
                .default_response("cancel")
                .close_response("cancel")
                .build();
            ask.add_response("cancel", "Cancel");
            ask.add_response("delete", "Delete");
            ask.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
            let ui = self.clone();
            ask.connect_response(None, move |_, response| {
                if response == "delete" {
                    ui.confirmed_forever.set(true);
                    ui.remove_current(false);
                }
            });
            ask.present(Some(&self.window));
            return;
        }
        let tickets: Vec<i64> = here
            .iter()
            .filter_map(|t| {
                self.act_on(t, if archive { Action::Archive { uid: t.uid } } else { Action::Delete { uid: t.uid } })
            })
            .collect();
        self.offer_undo(
            if archive {
                "Archived"
            } else if already.as_deref() == Some(base.as_str()) {
                "Deleted for good at the next check"
            } else {
                "Moved to Trash"
            },
            tickets,
        );
        *self.current.borrow_mut() = None;
        self.thread.borrow_mut().clear();
        self.refresh();
        let count = self.messages.borrow().len() as i32;
        if count > 0 {
            let next = index.min(count - 1);
            self.list.select_row(self.list.row_at_index(next).as_ref());
        } else {
            self.split.set_show_content(false);
        }
    }

    /// Says what was just done, with a button to take it back. Undo works
    /// until the next check for mail has carried the change out.
    pub(crate) fn offer_undo(self: &Rc<Self>, what: &str, tickets: Vec<i64>) {
        if tickets.is_empty() {
            return;
        }
        let count = tickets.len() as u32;
        let toast = adw::Toast::builder().title(what).button_label("Undo").timeout(8).build();
        let ui = self.clone();
        toast.connect_button_clicked(move |_| {
            match ui.store.undo(&tickets) {
                Ok(n) if n == count => {}
                Ok(_) => ui.toast("It had already been carried out on the mail server"),
                Err(e) => ui.toast(&e.to_string()),
            }
            let updated_cur = ui.current.borrow().as_ref().and_then(|c| {
                ui.store
                    .account(&c.account)
                    .ok()
                    .flatten()
                    .and_then(|a| ui.store.message_in(&a, &c.folder, c.uid).ok().flatten())
            });
            if let Some(m) = updated_cur {
                for t in ui
                    .thread
                    .borrow_mut()
                    .iter_mut()
                    .filter(|t| t.uid == m.uid && t.folder == m.folder && t.account == m.account)
                {
                    t.seen = m.seen;
                    t.flagged = m.flagged;
                }
                *ui.current.borrow_mut() = Some(m);
                ui.show_current();
            }
            ui.refresh();
        });
        self.toasts.add_toast(toast);
    }

    /// Moves the open conversation to another folder of its account.
    pub(crate) fn move_current(self: &Rc<Self>, to: &str) {
        let base = self.thread_base.borrow().clone();
        let here: Vec<MessageSummary> = self.thread.borrow().iter().filter(|t| t.folder == base).cloned().collect();
        let Some(first) = here.first() else { return };
        let Ok(Some(account)) = self.store.account(&first.account) else { return };
        let index = self.list.selected_row().map(|r| r.index()).unwrap_or(0);
        let mut tickets = Vec::new();
        for t in &here {
            match self.store.queue_move(&account, &t.folder, t.uid, to) {
                Ok(ticket) => tickets.push(ticket),
                Err(e) => eprintln!("hato: {e}"),
            }
        }
        self.offer_undo("Moved", tickets);
        *self.current.borrow_mut() = None;
        self.thread.borrow_mut().clear();
        self.refresh();
        let count = self.messages.borrow().len() as i32;
        if count > 0 {
            self.list.select_row(self.list.row_at_index(index.min(count - 1)).as_ref());
        } else {
            self.split.set_show_content(false);
        }
    }

    /// Fills the Move menu with the folders of the open message's account.
    pub(crate) fn fill_move_menu(self: &Rc<Self>) {
        self.move_list.remove_all();
        let Some(m) = self.current.borrow().clone() else { return };
        let Ok(Some(account)) = self.store.account(&m.account) else { return };
        let base = self.thread_base.borrow().clone();
        for f in self.store.folders(&account).unwrap_or_default() {
            if f.name == base || f.role == Role::Drafts {
                continue;
            }
            let label = if f.role == Role::Inbox { "Inbox" } else { folder_label(&f) };
            let button = gtk::Button::builder()
                .child(&gtk::Label::builder().label(label).xalign(0.0).build())
                .css_classes(["flat"])
                .build();
            let ui = self.clone();
            let to = f.name.clone();
            button.connect_clicked(move |_| {
                ui.move_button.popdown();
                ui.move_current(&to);
            });
            self.move_list.append(&button);
        }
    }

    pub(crate) fn toggle_flag(self: &Rc<Self>) {
        let Some(m) = self.current.borrow().clone() else { return };
        let flagged = !m.flagged;
        self.act_on(&m, Action::SetFlagged { uid: m.uid, flagged });
        if let Some(c) = self.current.borrow_mut().as_mut() {
            c.flagged = flagged;
        }
        for t in self
            .thread
            .borrow_mut()
            .iter_mut()
            .filter(|t| t.uid == m.uid && t.folder == m.folder && t.account == m.account)
        {
            t.flagged = flagged;
        }
        self.set_flag_icon(flagged);
        self.refresh();
    }

    /// Toggles read/unread on the currently shown message, with Undo.
    pub(crate) fn toggle_unread(self: &Rc<Self>) {
        let Some(mut m) = self.current.borrow().clone() else { return };
        let seen = !m.seen;
        if let Some(ticket) = self.act_on(&m, Action::SetSeen { uid: m.uid, seen }) {
            self.offer_undo(if seen { "Marked read" } else { "Marked unread" }, vec![ticket]);
        }
        m.seen = seen;
        if let Some(c) = self.current.borrow_mut().as_mut() {
            c.seen = seen;
        }
        for t in self
            .thread
            .borrow_mut()
            .iter_mut()
            .filter(|t| t.uid == m.uid && t.folder == m.folder && t.account == m.account)
        {
            t.seen = seen;
        }
        self.refresh_read_menu(&m);
        self.refresh();
    }

    /// Pins or unpins the current message's sender as a VIP.
    pub(crate) fn toggle_vip(self: &Rc<Self>) {
        let Some(m) = self.current.borrow().clone() else { return };
        if m.from_addr.trim().is_empty() {
            return;
        }
        let was_vip = self.store.is_vip(&m.from_addr).unwrap_or(false);
        let res = if was_vip {
            self.store.remove_vip(&m.from_addr)
        } else {
            self.store.add_vip(&m.from_addr, &m.from_name)
        };
        if let Err(e) = res {
            self.toast(&e.to_string());
            return;
        }
        let is_vip = !was_vip;
        self.refresh_read_menu(&m);
        self.refresh();
        self.toast(&if is_vip {
            format!("Added {} to VIPs", who(&m))
        } else {
            format!("Removed {} from VIPs", who(&m))
        });
    }

    /// Moves the open conversation to Junk, or back to Inbox if already in Junk.
    pub(crate) fn junk_current(self: &Rc<Self>) {
        if self.current.borrow().is_none() {
            return;
        }
        let base = self.thread_base.borrow().clone();
        let here: Vec<MessageSummary> = self.thread.borrow().iter().filter(|t| t.folder == base).cloned().collect();
        let Some(first) = here.first() else { return };
        let junk_folder = self
            .store
            .account(&first.account)
            .ok()
            .flatten()
            .and_then(|a| self.store.folder_with_role(&a, Role::Junk).ok().flatten());
        if junk_folder.as_deref() == Some(base.as_str()) {
            self.move_current("INBOX");
            return;
        }
        if junk_folder.is_none() {
            self.toast("This account has no Junk folder");
            return;
        }
        let index = self.list.selected_row().map(|r| r.index()).unwrap_or(0);
        let tickets: Vec<i64> = here
            .iter()
            .filter_map(|t| self.act_on(t, Action::Junk { uid: t.uid }))
            .collect();
        self.offer_undo("Moved to Junk", tickets);
        *self.current.borrow_mut() = None;
        self.thread.borrow_mut().clear();
        self.refresh();
        let count = self.messages.borrow().len() as i32;
        if count > 0 {
            let next = index.min(count - 1);
            self.list.select_row(self.list.row_at_index(next).as_ref());
        } else {
            self.split.set_show_content(false);
        }
    }

    /// Steps backward (`-1`) or forward (`+1`) through messages in the open conversation.
    pub(crate) fn step_thread(self: &Rc<Self>, delta: isize) {
        let Some(cur) = self.current.borrow().clone() else { return };
        let thread = self.thread.borrow().clone();
        if thread.len() <= 1 {
            return;
        }
        let Some(pos) = thread
            .iter()
            .position(|t| t.uid == cur.uid && t.folder == cur.folder && t.account == cur.account)
        else {
            return;
        };
        let next = pos as isize + delta;
        if next < 0 || next >= thread.len() as isize {
            return;
        }
        *self.current.borrow_mut() = Some(thread[next as usize].clone());
        self.show_current();
    }


    pub(crate) fn about(&self) {
        let about = adw::AboutDialog::builder()
            .application_name("Hato")
            .application_icon(APP_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .comments("Mail for GNOME")
            .website("https://github.com/Valkyrii070/Hato")
            .issue_url("https://github.com/Valkyrii070/Hato/issues")
            .license_type(gtk::License::Gpl30)
            .build();
        about.present(Some(&self.window));
    }

    /// Focuses the search bar in the message list pane.
    pub(crate) fn focus_search(&self) {
        self.split.set_show_content(false);
        self.search_entry.grab_focus();
        self.search_entry.select_region(0, -1);
    }

    /// Prints the currently open message (with headers and either HTML or plain body)
    /// using an isolated offscreen WebKitGTK PrintOperation.
    pub(crate) fn print_current(self: &Rc<Self>) {
        let Some(m) = self.current.borrow().clone() else { return };
        let Some(body) = self.body_of(&m) else {
            self.toast("Wait for the message to finish downloading before printing");
            return;
        };
        let html = printable_page(&m, Some(&body), self.pictures_allowed.get());

        let print_session = webkit::NetworkSession::new_ephemeral();
        let print_web = webkit::WebView::builder().network_session(&print_session).build();
        if let Some(s) = webkit::prelude::WebViewExt::settings(&print_web) {
            s.set_enable_javascript(false);
            s.set_enable_javascript_markup(false);
            s.set_enable_media(false);
            s.set_enable_webrtc(false);
            s.set_enable_developer_extras(false);
        }
        print_web.connect_decide_policy(|_, decision, kind| {
            if kind == webkit::PolicyDecisionType::Response {
                return false;
            }
            if let Some(nav) = decision.downcast_ref::<webkit::NavigationPolicyDecision>() {
                if let Some(mut action) = nav.navigation_action() {
                    let uri = action.request().and_then(|r| r.uri()).map(|u| u.to_string()).unwrap_or_default();
                    if kind == webkit::PolicyDecisionType::NavigationAction
                        && action.navigation_type() == webkit::NavigationType::Other
                        && is_allowed_internal_navigation(&uri)
                    {
                        return false;
                    }
                }
            }
            decision.ignore();
            true
        });

        let token = self.take_token();
        let ui = self.clone();
        let started = Rc::new(Cell::new(false));
        print_web.connect_load_changed(move |view, event| {
            if event != webkit::LoadEvent::Finished || started.replace(true) {
                return;
            }
            let op = webkit::PrintOperation::new(view);
            {
                let ui = ui.clone();
                op.connect_finished(move |_| {
                    ui.print_webs.borrow_mut().remove(&token);
                });
            }
            {
                let ui = ui.clone();
                op.connect_failed(move |_, err| {
                    ui.print_webs.borrow_mut().remove(&token);
                    ui.toast(&format!("Could not print: {}", err.message()));
                });
            }
            if op.run_dialog(Some(&ui.window)) == webkit::PrintOperationResponse::Cancel {
                ui.print_webs.borrow_mut().remove(&token);
            }
        });

        self.print_webs.borrow_mut().insert(token, print_web.clone());
        print_web.load_html(&html, None);
    }

    /// Trusts the current message's sender so remote images always load for them.
    pub(crate) fn trust_current_sender_images(self: &Rc<Self>) {
        let Some(m) = self.current.borrow().clone() else { return };
        if m.from_addr.trim().is_empty() {
            return;
        }
        if let Err(e) = self.store.trust_sender_images(&m.from_addr) {
            self.toast(&e.to_string());
            return;
        }
        self.pictures_allowed.set(true);
        let body = self.body_of(&m);
        self.show_body(body);
        self.toast(&format!("Always loading remote images from {}", who(&m)));
    }

    /// Steps forward (`+1`, `J`) or backward (`-1`, `K`) through the message list.
    pub(crate) fn step_list(self: &Rc<Self>, delta: i32) {
        if self.select_mode.get() {
            return;
        }
        let count = self.messages.borrow().len() as i32;
        if count == 0 {
            return;
        }
        let next = match self.list.selected_row().map(|r| r.index()) {
            Some(i) => (i + delta).clamp(0, count - 1),
            None => {
                if delta >= 0 { 0 } else { count - 1 }
            }
        };
        if let Some(row) = self.list.row_at_index(next) {
            self.list.select_row(Some(&row));
            row.grab_focus();
        }
    }

    /// Opens a read-only monospace dialog showing the raw RFC 5322 headers and body.
    pub(crate) fn view_source(self: &Rc<Self>) {
        let Some(m) = self.current.borrow().clone() else { return };
        let Some(body) = self.body_of(&m) else {
            self.toast("Wait for the message to finish downloading first");
            return;
        };
        let raw_text = String::from_utf8_lossy(&body.raw).into_owned();
        let text = gtk::TextView::builder()
            .editable(false)
            .cursor_visible(true)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .top_margin(14)
            .bottom_margin(14)
            .left_margin(16)
            .right_margin(16)
            .build();
        text.buffer().set_text(&raw_text);
        let scroll = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hexpand(true)
            .child(&text)
            .build();

        let copy = gtk::Button::builder()
            .label("Copy")
            .tooltip_text("Copy raw message source to clipboard")
            .css_classes(["flat"])
            .build();
        let header = adw::HeaderBar::new();
        header.pack_start(&copy);
        let view = adw::ToolbarView::builder().content(&scroll).build();
        view.add_top_bar(&header);

        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&view));
        {
            let toasts = toasts.clone();
            let text = text.clone();
            copy.connect_clicked(move |_| {
                text.clipboard().set_text(&raw_text);
                toasts.add_toast(adw::Toast::new("Message source copied"));
            });
        }

        let dialog = adw::Dialog::builder()
            .title("Message Source")
            .content_width(720)
            .content_height(560)
            .child(&toasts)
            .build();
        dialog.add_css_class("hato");
        dialog.present(Some(&self.window));
    }

    /// Shows a GNOME-native dialog listing Hato's keyboard shortcuts.
    pub(crate) fn show_shortcuts(&self) {
        let dialog = adw::PreferencesDialog::builder()
            .title("Keyboard Shortcuts")
            .search_enabled(true)
            .build();
        let page = adw::PreferencesPage::new();

        let add_group = |title: &str, items: &[(&str, &str)]| {
            let group = adw::PreferencesGroup::builder().title(title).build();
            for (label, accel) in items {
                let row = adw::ActionRow::builder().title(*label).build();
                let shortcut = gtk::ShortcutLabel::builder()
                    .accelerator(*accel)
                    .valign(gtk::Align::Center)
                    .build();
                row.add_suffix(&shortcut);
                group.add(&row);
            }
            page.add(&group);
        };

        add_group(
            "Writing",
            &[
                ("New Message", "<Control>n"),
                ("Reply", "<Control>r"),
                ("Reply (single-key when reading)", "r"),
                ("Reply to All", "<Control><Shift>r"),
                ("Forward", "<Control><Shift>f"),
                ("Bold / Italic / Underline (in Compose)", "<Control>b"),
                ("Insert Link (in Compose)", "<Control>k"),
                ("Bulleted List (in Compose)", "<Control><Shift>l"),
            ],
        );
        add_group(
            "Reading & Organizing",
            &[
                ("Next / Previous Conversation", "j"),
                ("Previous Conversation", "k"),
                ("Flag / Unflag Message", "s"),
                ("Archive Conversation", "<Control>e"),
                ("Delete Conversation", "Delete"),
                ("Mark as Junk / Not Junk", "<Control><Shift>j"),
                ("Mark as Read / Unread", "<Control><Shift>u"),
                ("Older Message in Conversation", "<Alt>Up"),
                ("Newer Message in Conversation", "<Alt>Down"),
                ("Print Message", "<Control>p"),
            ],
        );
        add_group(
            "Navigation & Window",
            &[
                ("Search Mail", "<Control>f"),
                ("Exit Selection Mode / Clear Search", "Escape"),
                ("Preferences", "<Control>comma"),
                ("Keyboard Shortcuts", "<Control>question"),
            ],
        );

        dialog.add(&page);
        dialog.present(Some(&self.window));
    }
}

