//! The window for writing a new message, a reply or a forward.
//!
//! Organized into focused submodules:
//! - [`format`]: HTML rich-text serialization/restore, quoting, and signature swapping
//! - [`send`]: Undo-Send scheduling, background dispatch, Outbox fallback, and Quick-Reply

mod format;
mod send;
mod reply;
pub(crate) use reply::InlineReply;

pub use send::send_quick_reply;

use format::{
    apply_quote_dimming, buffer_to_html, forwarded, insert_link, is_safe_link_url, load_html_into_buffer, quoted,
    signature_block, signature_replacement, toggle_bullet_list,
};

use crate::{format_schedule_time, human_size, schedule_presets, Ui, View};
use adw::prelude::*;
use gtk::{gio, glib};
use hato_engine::{Attachment, Draft, MessageSummary, OutboxItem, Outgoing};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Attachments above this total are refused: most mail servers refuse them too.
const MAX_ATTACHED_BYTES: usize = 25 * 1024 * 1024;

fn set_send_state(button: &gtk::Button, sending: bool) {
    button.set_sensitive(!sending);
    if sending {
        button.set_label("Sending…");
        button.update_property(&[gtk::accessible::Property::Label("Sending")]);
    } else {
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        content.set_halign(gtk::Align::Center);
        content.append(&gtk::Label::new(Some("Send")));
        content.append(&gtk::Image::from_icon_name("go-up-symbolic"));
        button.set_child(Some(&content));
        button.update_property(&[gtk::accessible::Property::Label("Send")]);
    }
}

/// How a compose window starts out.
pub enum Start {
    New,
    Reply(MessageSummary),
    /// A reply opened from the inline quick-reply bar with already-typed text.
    ReplyWithText(MessageSummary, String),
    ReplyAll(MessageSummary),
    Forward(MessageSummary),
    /// A draft, with any files that came with it from another device.
    Draft(Draft, Vec<Attachment>),
    /// A message taken back out of the Outbox to be changed.
    Outbox(OutboxItem),
    /// A message prefilled from a `mailto:` link.
    Mailto {
        to: String,
        cc: String,
        bcc: String,
        subject: String,
        body: String,
    },
}

// Keep the original entry as the sole source of addresses for drafts and sending.
// Preview the same recipients the engine will use, only while not editing.
fn recipient_field(entry: &gtk::Entry) -> gtk::Stack {
    let field = gtk::Stack::builder().hexpand(true).hhomogeneous(false).vhomogeneous(false).build();
    let chips = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .min_children_per_line(1)
        .column_spacing(4)
        .row_spacing(4)
        .hexpand(true)
        .vexpand(true)
        .build();
    let preview = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(96)
        .child(&chips)
        .build();
    field.add_named(entry, Some("edit"));
    field.add_named(&preview, Some("preview"));

    // Clicking empty space in the chip preview re-opens the text entry so users
    // can easily append another recipient without having to hit an existing chip.
    {
        let click = gtk::GestureClick::new();
        let weak_entry = entry.downgrade();
        let weak_field = field.downgrade();
        let weak_chips = chips.downgrade();
        click.connect_released(move |_, _, x, y| {
            let (Some(field), Some(entry), Some(chips)) =
                (weak_field.upgrade(), weak_entry.upgrade(), weak_chips.upgrade())
            else {
                return;
            };
            if chips.child_at_pos(x as i32, y as i32).is_none() {
                field.set_visible_child_name("edit");
                entry.grab_focus();
                entry.set_position(-1);
            }
        });
        chips.add_controller(click);
    }

    // Track which chip index to restore keyboard focus to after a chip is removed.
    let focus_after: Rc<Cell<Option<usize>>> = Rc::new(Cell::new(None));
    let refresh = {
        let field = field.downgrade();
        let focus_after = focus_after.clone();
        move |entry: &gtk::Entry| {
            let Some(field) = field.upgrade() else { return };
            let target_focus = focus_after.take();
            chips.remove_all();
            let addresses = hato_engine::split_addresses(&entry.text());
            if addresses.is_empty() {
                field.set_visible_child_name("edit");
                if target_focus.is_some() {
                    entry.grab_focus();
                }
                return;
            }
            let mut edit_buttons = Vec::with_capacity(addresses.len());
            for (i, address) in addresses.iter().enumerate() {
                let chip = gtk::Box::new(gtk::Orientation::Horizontal, 2);
                chip.add_css_class("hato-recipient");
                chip.set_halign(gtk::Align::Start);
                chip.set_valign(gtk::Align::Center);
                let info = gtk::Box::new(gtk::Orientation::Horizontal, 5);
                info.append(&adw::Avatar::new(20, Some(address), true));
                let name = gtk::Label::builder()
                    .label(address)
                    .ellipsize(gtk::pango::EllipsizeMode::Middle)
                    .max_width_chars(28)
                    .build();
                info.append(&name);
                let edit = gtk::Button::builder()
                    .child(&info)
                    .tooltip_text(format!("Edit recipients · {address}"))
                    .css_classes(["flat"])
                    .build();
                let weak_entry = entry.downgrade();
                let weak_field = field.downgrade();
                edit.connect_clicked(move |_| {
                    let (Some(field), Some(entry)) = (weak_field.upgrade(), weak_entry.upgrade()) else { return };
                    field.set_visible_child_name("edit");
                    entry.grab_focus();
                    entry.set_position(-1);
                });
                let remove = gtk::Button::builder()
                    .icon_name("window-close-symbolic")
                    .css_classes(["flat", "circular"])
                    .tooltip_text(format!("Remove {address}"))
                    .build();
                let weak_entry = entry.downgrade();
                let focus_after = focus_after.clone();
                remove.connect_clicked(move |_| {
                    let Some(entry) = weak_entry.upgrade() else { return };
                    let mut remaining = hato_engine::split_addresses(&entry.text());
                    if i < remaining.len() {
                        remaining.remove(i);
                        focus_after.set(Some(i));
                        entry.set_text(&remaining.join(", "));
                    }
                });
                chip.append(&edit);
                chip.append(&remove);
                chips.insert(&chip, -1);
                edit_buttons.push(edit);
            }
            field.set_visible_child_name("preview");
            if let Some(idx) = target_focus {
                if let Some(btn) = edit_buttons.get(idx.min(edit_buttons.len().saturating_sub(1))) {
                    btn.grab_focus();
                }
            }
        }
    };
    let focus = gtk::EventControllerFocus::new();
    {
        let weak_entry = entry.downgrade();
        let refresh = refresh.clone();
        focus.connect_leave(move |_| {
            if let Some(entry) = weak_entry.upgrade() {
                refresh(&entry);
            }
        });
    }
    entry.add_controller(focus.clone());
    entry.connect_changed(move |entry| {
        if !focus.contains_focus() {
            refresh(entry);
        }
    });
    field
}

fn suggest_addresses(ui: &Rc<Ui>, row: &gtk::Entry) {
    let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).can_focus(false).build();
    let popover = gtk::Popover::builder()
        .autohide(false)
        .has_arrow(false)
        .can_focus(false)
        .position(gtk::PositionType::Bottom)
        .halign(gtk::Align::Start)
        .child(&list)
        .build();
    popover.set_parent(row);
    let found: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    // Set while a suggestion is being filled in, so that does not ask again.
    let filling = Rc::new(Cell::new(false));

    let take: Rc<dyn Fn(usize)> = {
        let (row, popover, found, filling) = (row.clone(), popover.clone(), found.clone(), filling.clone());
        Rc::new(move |i: usize| {
            let Some(address) = found.borrow().get(i).cloned() else { return };
            let text = row.text().to_string();
            let keep = text.rfind([',', ';']).map(|p| text[..=p].trim_end().to_string());
            let new = match keep {
                Some(before) => format!("{before} {address}, "),
                None => format!("{address}, "),
            };
            filling.set(true);
            row.set_text(&new);
            row.set_position(-1);
            filling.set(false);
            popover.popdown();
        })
    };
    {
        let (ui, list, popover, found, take, filling) =
            (ui.clone(), list.clone(), popover.clone(), found.clone(), take.clone(), filling.clone());
        row.connect_changed(move |row| {
            if filling.get() || !row.is_mapped() {
                return;
            }
            let text = row.text().to_string();
            let typed = text.rsplit([',', ';']).next().unwrap_or("").trim().to_string();
            let contacts = if typed.is_empty() { Vec::new() } else { ui.store.contacts(&typed, 5).unwrap_or_default() };
            list.remove_all();
            *found.borrow_mut() = contacts.iter().map(|c| c.address.clone()).collect();
            if contacts.is_empty() {
                popover.popdown();
                return;
            }
            for (i, c) in contacts.iter().enumerate() {
                let label = if c.name.is_empty() { c.address.clone() } else { format!("{}  ·  {}", c.name, c.address) };
                let button = gtk::Button::builder()
                    .child(&gtk::Label::builder().label(label).xalign(0.0).build())
                    .can_focus(false)
                    .css_classes(["flat"])
                    .build();
                let take = take.clone();
                button.connect_clicked(move |_| take(i));
                list.append(&button);
            }
            popover.popup();
        });
    }
    {
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let (popover, take) = (popover.clone(), take.clone());
        keys.connect_key_pressed(move |_, key, _, _| {
            if !popover.is_visible() {
                return glib::Propagation::Proceed;
            }
            // Tab leaves the field and previews exactly what was typed.
            // Only an explicit click or Enter accepts a contact suggestion.
            match key {
                gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter => {
                    take(0);
                    glib::Propagation::Stop
                }
                gtk::gdk::Key::Escape => {
                    popover.popdown();
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        row.add_controller(keys);
    }
    {
        let focus = gtk::EventControllerFocus::new();
        let suggestions = popover.clone();
        focus.connect_leave(move |_| suggestions.popdown());
        row.add_controller(focus);
        let popover = popover.clone();
        row.connect_destroy(move |_| popover.unparent());
    }
}



#[derive(Clone)]
struct SenderIdentity {
    account: hato_engine::Account,
    from_addr: String,
    from_name: String,
    reply_to: String,
    is_alias: bool,
}

impl SenderIdentity {
    fn apply_to(&self, out: &mut Outgoing) {
        if self.is_alias {
            out.from_addr = Some(self.from_addr.clone());
            out.from_name = (!self.from_name.is_empty()).then(|| self.from_name.clone());
        }
        out.reply_to = (!self.reply_to.is_empty()).then(|| self.reply_to.clone());
    }
}

fn sender_identities(store: &hato_engine::Store, accounts: &[hato_engine::Account])
    -> hato_engine::Result<Vec<SenderIdentity>>
{
    let mut identities: Vec<SenderIdentity> = Vec::new();
    for a in accounts {
        let primary_addr = a.smtp.as_ref().map(|s| s.from_addr.clone()).unwrap_or_default();
        let primary_name = a.smtp.as_ref().map(|s| s.from_name.clone()).unwrap_or_default();
        identities.push(SenderIdentity {
            account: a.clone(),
            from_addr: primary_addr.clone(),
            from_name: primary_name.clone(),
            reply_to: String::new(),
            is_alias: false,
        });
        for alias in store.aliases(&a.name)? {
            if alias.address.eq_ignore_ascii_case(&primary_addr) {
                continue;
            }
            identities.push(SenderIdentity {
                account: a.clone(),
                from_addr: alias.address,
                from_name: if alias.name.is_empty() {
                    primary_name.clone()
                } else {
                    alias.name
                },
                reply_to: alias.reply_to,
                is_alias: true,
            });
        }
    }

    Ok(identities)
}

// Old drafts without an address use the primary sender. A stored address
// must still belong to this account, including when it was the primary.
fn saved_sender_index(ids: &[SenderIdentity], account: &str, addr: Option<&str>) -> Option<usize> {
    let target = addr.map(str::trim).filter(|s| !s.is_empty());
    ids.iter().position(|id| {
        id.account.name == account && match target {
            Some(address) => id.from_addr.eq_ignore_ascii_case(address),
            None => !id.is_alias,
        }
    })
}

// The user may have changed Preferences while a composer or a sign-in
// prompt was open. An account name on its own is not a stable identity.
pub(crate) fn check_sender(
    store: &hato_engine::Store,
    account: &hato_engine::Account,
    out: &Outgoing,
) -> hato_engine::Result<()> {
    let changed = || hato_engine::Error::Other("Sender changed. Reopen the draft and choose a From address.".into());
    let current = store.account(&account.name)?.filter(|a| a.id == account.id).ok_or_else(changed)?;
    let current_identities = sender_identities(store, std::slice::from_ref(&current))?;
    let expected = out.from_addr.as_deref().or_else(|| account.smtp.as_ref().map(|s| s.from_addr.as_str()));
    if current.smtp.is_none() || !current_identities.iter().any(|id| {
        expected.is_some_and(|addr| id.from_addr.eq_ignore_ascii_case(addr))
            && id.is_alias == out.from_addr.is_some()
            && id.reply_to.trim() == out.reply_to.as_deref().unwrap_or("").trim()
    }) {
        return Err(changed());
    }
    Ok(())
}

/// The SMTP envelope and the iCalendar ATTENDEE must use the same identity.
pub(crate) fn calendar_response(
    store: &hato_engine::Store,
    account: &hato_engine::Account,
    message: &MessageSummary,
    invite: &hato_engine::CalendarInvite,
    status: hato_engine::RsvpStatus,
) -> hato_engine::Result<Outgoing> {
    let body = store.body_of(message)?.ok_or_else(|| hato_engine::Error::Other("Download the invitation first".into()))?;
    let identities = sender_identities(store, std::slice::from_ref(account))?;
    let sender = reply_identity(&identities, &message.account, &hato_engine::recipients(&body.raw))
        .ok_or_else(|| hato_engine::Error::Other("Choose a sender before replying".into()))?;
    let mut out = Outgoing::calendar_reply(message, invite, &sender.from_addr, &sender.from_name, status, crate::unix_now());
    sender.apply_to(&mut out);
    Ok(out)
}

fn reply_identity<'a>(
    ids: &'a [SenderIdentity],
    account: &str,
    recipients: &hato_engine::Recipients,
) -> Option<&'a SenderIdentity> {
    let mut mine = ids.iter().filter(|id| id.account.name == account);
    // Prefer an explicit alias over the default address when both were copied.
    recipients.to.iter().chain(&recipients.cc).find_map(|addr| {
        mine.clone().find(|id| id.is_alias && id.from_addr.eq_ignore_ascii_case(addr))
    }).or_else(|| mine.find(|id| !id.is_alias))
}

// A lightweight fetch can contain only headers and attachment descriptors.
// Never open a forward or remote draft with an incomplete set of files.
pub(crate) fn original_files(
    store: &hato_engine::Store,
    message: &MessageSummary,
    raw: &[u8],
) -> hato_engine::Result<Vec<Attachment>> {
    let missing = || hato_engine::Error::Other("Download the original attachments before continuing".into());
    let mut files = Vec::new();
    let account = store.account(&message.account)?.ok_or_else(missing)?;
    let remote = store.message_parts(&account, &message.folder, message.uid)?;
    if remote.is_empty() {
        for info in hato_engine::attachments(raw) {
            let data = hato_engine::attachment_data(raw, info.index).ok_or_else(missing)?;
            files.push(Attachment { name: info.name, mime: info.mime, data });
        }
    } else {
        for part in remote {
            let data = store.cached_part_of(message, &part.section)?
                .ok_or_else(missing)?;
            files.push(Attachment { name: part.name, mime: part.mime, data });
        }
    }
    if message.has_attachments && files.is_empty() {
        return Err(missing());
    }
    Ok(files)
}

pub fn open(ui: &Rc<Ui>, mut start: Start) {
    let accounts = ui.store.accounts().unwrap_or_default();
    if accounts.is_empty() {
        ui.toast("Add an account before writing mail");
        return;
    }

    let identities = match sender_identities(&ui.store, &accounts) {
        Ok(ids) => ids,
        Err(e) => {
            ui.toast(&format!("Could not check sender aliases: {e}"));
            return;
        }
    };
    if let Start::Draft(draft, _) = &start {
        if draft.id != 0 && !ui.editing_drafts.borrow_mut().insert(draft.id) {
            ui.toast("This draft is already open");
            return;
        }
    }
    let paused_here = if let Start::Outbox(item) = &mut start {
        if ui.pending_sends.borrow().contains(&item.id) || ui.editing_outbox.borrow().contains(&item.id) {
            ui.toast("This message is already being edited or waiting for Undo Send");
            return;
        }
        match ui.store.pause_outgoing_edit(item, crate::unix_now()) {
            Ok(id) => item.id = id,
            Err(e) => {
                ui.toast(&e.to_string());
                ui.refresh();
                return;
            }
        }
        ui.editing_outbox.borrow_mut().insert(item.id);
        item.error.is_none()
    } else {
        false
    };

    let names: Vec<String> = identities
        .iter()
        .map(|id| {
            if id.is_alias {
                format!("{}  ·  {} (Alias)", id.account.name, id.from_addr)
            } else if !id.from_addr.is_empty() {
                format!("{}  ·  {}", id.account.name, id.from_addr)
            } else {
                id.account.name.clone()
            }
        })
        .collect();
    let choices = gtk::StringList::new(&names.iter().map(|s| s.as_str()).collect::<Vec<_>>());
    let from = gtk::DropDown::builder()
        .model(&choices)
        .hexpand(true)
        .halign(gtk::Align::Start)
        .css_classes(["hato-flat-dropdown"])
        .build();
    let from_dot_holder = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    from_dot_holder.set_valign(gtk::Align::Center);

    let to = gtk::Entry::builder()
        .hexpand(true)
        .width_chars(1)
        .placeholder_text("Recipients")
        .css_classes(["hato-flat-entry"])
        .build();
    let cc = gtk::Entry::builder()
        .hexpand(true)
        .width_chars(1)
        .css_classes(["hato-flat-entry"])
        .build();
    let bcc = gtk::Entry::builder()
        .hexpand(true)
        .width_chars(1)
        .css_classes(["hato-flat-entry"])
        .build();
    let subject = gtk::Entry::builder()
        .hexpand(true)
        .placeholder_text("Subject")
        .css_classes(["hato-flat-entry"])
        .build();

    fn field_row(label: &str, widget: &impl IsA<gtk::Widget>) -> gtk::Box {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.set_valign(gtk::Align::Center);
        row.add_css_class("hato-field-row");
        row.append(
            &gtk::Label::builder()
                .label(label)
                .xalign(0.0)
                .css_classes(["hato-field-label"])
                .build(),
        );
        row.append(widget);
        row
    }

    for (entry, name) in [(&to, "To"), (&cc, "Cc"), (&bcc, "Bcc"), (&subject, "Subject")] {
        entry.update_property(&[gtk::accessible::Property::Label(name)]);
    }
    from.update_property(&[gtk::accessible::Property::Label("From")]);
    let to_row = field_row("To", &recipient_field(&to));

    let from_inner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    from_inner.add_css_class("hato-from");
    from_inner.set_halign(gtk::Align::Start);
    from_inner.set_valign(gtk::Align::Center);
    from_inner.append(&from_dot_holder);
    from_inner.append(&from);
    let from_row = field_row("From", &from_inner);
    let subject_row = field_row("Subject", &subject);

    let fields = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(0)
        .css_classes(["hato-compose-fields"])
        .build();
    fields.append(&to_row);
    for (label, entry) in [("Cc", &cc), ("Bcc", &bcc)] {
        let toggle = gtk::ToggleButton::builder()
            .label(label)
            .css_classes(["flat", "hato-cc-toggle"])
            .valign(gtk::Align::Center)
            .build();
        to_row.append(&toggle);
        let extra = gtk::Box::new(gtk::Orientation::Vertical, 0);
        extra.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        extra.append(&field_row(label, &recipient_field(entry)));
        extra.set_visible(false);
        fields.append(&extra);
        let weak_entry = entry.downgrade();
        toggle.connect_toggled(move |button| {
            let active = button.is_active();
            extra.set_visible(active);
            if active {
                if let Some(entry) = weak_entry.upgrade() {
                    if entry.text().trim().is_empty() {
                        entry.grab_focus();
                    }
                }
            }
        });
        // Prefilled copies must be visible, and collapsing must never hide a recipient.
        let toggle = toggle.downgrade();
        entry.connect_changed(move |entry| {
            let Some(toggle) = toggle.upgrade() else { return };
            let populated = !entry.text().trim().is_empty();
            if populated {
                toggle.set_active(true);
            }
            toggle.set_sensitive(!populated);
        });
    }
    fields.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    fields.append(&from_row);
    fields.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    fields.append(&subject_row);
    fields.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

    let text = gtk::TextView::builder()
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(14)
        .bottom_margin(14)
        .left_margin(16)
        .right_margin(16)
        .vexpand(true)
        .css_classes(["hato-compose-text"])
        .build();
    text.update_property(&[gtk::accessible::Property::Label("Message")]);
    let format_tags: [gtk::TextTag; 3] = [
        text.buffer().create_tag(Some("bold"), &[("weight", &700i32)]).expect("a new tag"),
        text.buffer().create_tag(Some("italic"), &[("style", &gtk::pango::Style::Italic)]).expect("a new tag"),
        text.buffer().create_tag(Some("underline"), &[("underline", &gtk::pango::Underline::Single)]).expect("a new tag"),
    ];
    let dim_tag = text
        .buffer()
        .create_tag(Some("dim-quote"), &[("foreground", &"#77767b")])
        .expect("a new tag");
    let text_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&text)
        .build();

    // ----- how it starts -----
    // GtkDropDown auto-selects the first item on an empty selection. A real
    // placeholder row outside the identities list keeps every send path blocked.
    let unavailable = identities.len() as u32;
    let require_sender = || {
        if choices.n_items() == unavailable {
            choices.append("Choose a From address");
        }
        from.set_selected(unavailable);
    };
    let pick_account = |name: &str| {
        if let Some(i) = identities.iter().position(|id| id.account.name == name && !id.is_alias) {
            from.set_selected(i as u32);
        } else {
            require_sender();
        }
    };
    let pick_identity = |account_name: &str, addr: Option<&str>| {
        if let Some(i) = saved_sender_index(&identities, account_name, addr) {
            from.set_selected(i as u32);
        } else {
            require_sender();
        }
    };
    let attached: Rc<RefCell<Vec<Attachment>>> = Rc::new(RefCell::new(Vec::new()));
    let draft_id = Rc::new(Cell::new(0i64));
    let draft_revision = Rc::new(Cell::new(0i64));
    let outbox_id = Rc::new(Cell::new(0i64));
    // True when closing must always ask, because the text exists nowhere else.
    let mut unsaved = false;
    let mut in_reply_to = None;
    // The conversation's history, so a long exchange stays together.
    let mut references: Vec<String> = Vec::new();
    // For a draft started on another device: that original's id.
    let mut origin: Option<String> = None;
    let mut cursor_at_top = false;
    let title = match &start {
        Start::New => {
            if let View::Account(name) | View::Folder(name, _) = &*ui.view.borrow() {
                pick_account(name);
            }
            let name = identities
                .get(from.selected() as usize)
                .map(|id| id.account.name.clone())
                .unwrap_or_default();
            text.buffer().set_text(&signature_block(ui, &name));
            cursor_at_top = true;
            "New Message"
        }
        Start::Reply(m) | Start::ReplyWithText(m, _) | Start::ReplyAll(m) => {
            let Some(body) = ui.body_of(m) else {
                ui.toast("Download the original message before replying");
                return;
            };
            let prefill = match &start {
                Start::ReplyWithText(_, text) => text.as_str(),
                _ => "",
            };
            let quote = format!(
                "{prefill}{}{}",
                signature_block(ui, &m.account),
                quoted(m, &body.text)
            );
            let sent = ui.is_sent_folder(&m.account, &m.folder);
            let (out, sender) = reply::plan(m, &body.raw, sent, matches!(start, Start::ReplyAll(_)), &identities);
            to.set_text(&out.to.join(", "));
            cc.set_text(&out.cc.join(", "));
            subject.set_text(&out.subject);
            references = out.references;
            in_reply_to = out.in_reply_to;
            if let Some(sender) = sender {
                pick_identity(&m.account, Some(&sender.from_addr));
            } else {
                require_sender();
            }
            text.buffer().set_text(&quote);
            if prefill.is_empty() {
                cursor_at_top = true;
            } else {
                let end_prefill = text.buffer().iter_at_offset(prefill.chars().count() as i32);
                text.buffer().place_cursor(&end_prefill);
                unsaved = true;
            }
            "Reply"
        }
        Start::Forward(m) => {
            let Some(body) = ui.body_of(m) else {
                ui.toast("Download the original message before forwarding");
                return;
            };
            match original_files(&ui.store, m, &body.raw) {
                Ok(files) => *attached.borrow_mut() = files,
                Err(e) => {
                    ui.toast(&e.to_string());
                    return;
                }
            }
            subject.set_text(&Outgoing::forward(m, "").subject);
            pick_account(&m.account);
            text.buffer().set_text(&format!("{}{}", signature_block(ui, &m.account), forwarded(m, &body.text)));
            cursor_at_top = true;
            "Forward"
        }
        Start::Draft(d, files) => {
            bcc.set_text(&d.bcc);
            origin = d.origin_id.clone();
            *attached.borrow_mut() = files.clone();
            // Any draft not yet stored locally (from another device, or reopened after Undo Send / error)
            // must prompt before discarding on close.
            unsaved = d.id == 0;
            draft_id.set(d.id);
            draft_revision.set(d.revision);
            pick_identity(&d.account, d.from_addr.as_deref());
            to.set_text(&d.to);
            cc.set_text(&d.cc);
            subject.set_text(&d.subject);
            match d.html.as_deref().filter(|h| !h.trim().is_empty()) {
                Some(html) => load_html_into_buffer(&text.buffer(), &format_tags, html, &d.body),
                None => text.buffer().set_text(&d.body),
            }
            in_reply_to = d.in_reply_to.clone();
            references = d.references.clone();
            "Draft"
        }
        Start::Outbox(item) => {
            outbox_id.set(item.id);
            pick_identity(&item.account, item.message.from_addr.as_deref());
            to.set_text(&item.message.to.join(", "));
            cc.set_text(&item.message.cc.join(", "));
            subject.set_text(&item.message.subject);
            match item.message.html.as_deref().filter(|h| !h.trim().is_empty()) {
                Some(html) => load_html_into_buffer(&text.buffer(), &format_tags, html, &item.message.body),
                None => text.buffer().set_text(&item.message.body),
            }
            in_reply_to = item.message.in_reply_to.clone();
            references = item.message.references.clone();
            bcc.set_text(&item.message.bcc.join(", "));
            *attached.borrow_mut() = item.message.attachments.clone();
            "Message"
        }
        Start::Mailto { to: m_to, cc: m_cc, bcc: m_bcc, subject: m_subject, body: m_body } => {
            if let View::Account(name) | View::Folder(name, _) = &*ui.view.borrow() {
                pick_account(name);
            }
            let name = identities
                .get(from.selected() as usize)
                .map(|id| id.account.name.clone())
                .unwrap_or_default();
            to.set_text(m_to);
            cc.set_text(m_cc);
            bcc.set_text(m_bcc);
            subject.set_text(m_subject);
            let sig = signature_block(ui, &name);
            text.buffer().set_text(&format!("{m_body}{sig}"));
            cursor_at_top = m_body.is_empty();
            "New Message"
        }
    };
    let original_sender = match &start {
        Start::Draft(d, _) => (d.account.clone(), d.from_addr.clone()),
        Start::Outbox(item) => (item.account.clone(), item.message.from_addr.clone()),
        Start::Reply(m) | Start::ReplyWithText(m, _) | Start::ReplyAll(m) => (m.account.clone(), Some(m.from_addr.clone())),
        _ => (String::new(), None),
    };
    let update_from_dot = {
        let from_dot_holder = from_dot_holder.clone();
        let identities = identities.clone();
        move |idx: u32| {
            while let Some(child) = from_dot_holder.first_child() {
                from_dot_holder.remove(&child);
            }
            if let Some(id) = identities.get(idx as usize) {
                from_dot_holder.append(&crate::account_dot(&id.account.name));
            }
        }
    };
    update_from_dot(from.selected());
    apply_quote_dimming(&text.buffer(), &dim_tag);
    if cursor_at_top {
        let start_iter = text.buffer().start_iter();
        text.buffer().place_cursor(&start_iter);
    }

    let draft_status = gtk::Label::builder()
        .xalign(1.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["hato-dim", "caption"])
        .build();
    for field in [&to, &cc, &bcc, &subject] {
        let status = draft_status.clone();
        field.connect_changed(move |_| status.set_label(""));
    }
    {
        let status = draft_status.clone();
        from.connect_selected_notify(move |_| status.set_label(""));
    }

    // ----- attachments -----
    let chips = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .min_children_per_line(1)
        .max_children_per_line(6)
        .column_spacing(6)
        .row_spacing(6)
        .margin_start(12)
        .margin_end(12)
        .css_classes(["hato-files"])
        .build();
    let files_scroll = gtk::ScrolledWindow::builder()
        .child(&chips)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(104)
        .build();
    // Replacing a file with another of the same name and size is still an edit.
    let file_revision = Rc::new(Cell::new(0u64));
    let rebuild_chips: Rc<dyn Fn()> = {
        let file_revision = file_revision.clone();
        let files_scroll = files_scroll.clone();
        let status = draft_status.clone();
        let attached = attached.clone();
        type WeakRebuild = std::rc::Weak<dyn Fn()>;
        let again: Rc<RefCell<Option<WeakRebuild>>> = Rc::new(RefCell::new(None));
        let again2 = again.clone();
        let f: Rc<dyn Fn()> = Rc::new(move || {
            status.set_label("");
            chips.remove_all();
            for (i, a) in attached.borrow().iter().enumerate() {
                let chip = gtk::Box::builder()
                    .orientation(gtk::Orientation::Horizontal)
                    .spacing(6)
                    .halign(gtk::Align::Start)
                    .css_classes(["hato-chip"])
                    .build();
                let file = gtk::Image::from_icon_name(crate::attachment_icon(&a.name));
                file.add_css_class("accent");
                chip.append(&file);
                chip.append(&gtk::Label::builder()
                    .label(&a.name)
                    .tooltip_text(&a.name)
                    .ellipsize(gtk::pango::EllipsizeMode::Middle)
                    .max_width_chars(32)
                    .build());
                chip.append(&gtk::Label::builder()
                    .label(human_size(a.data.len()))
                    .css_classes(["caption", "hato-dim"])
                    .build());
                let remove = gtk::Button::builder()
                    .icon_name("window-close-symbolic")
                    .tooltip_text(format!("Remove {}", a.name))
                    .css_classes(["flat", "circular"])
                    .build();
                let attached = attached.clone();
                let again = again2.clone();
                let file_revision = file_revision.clone();
                remove.connect_clicked(move |_| {
                    if i < attached.borrow().len() {
                        attached.borrow_mut().remove(i);
                        file_revision.set(file_revision.get() + 1);
                    }
                    // Rebuild once this click has been handled.
                    let again = again.clone();
                    glib::idle_add_local_once(move || {
                        if let Some(f) = again.borrow().as_ref().and_then(std::rc::Weak::upgrade) {
                            f();
                        }
                    });
                });
                chip.append(&remove);
                chips.insert(&chip, -1);
            }
            files_scroll.set_visible(!attached.borrow().is_empty());
        });
        *again.borrow_mut() = Some(Rc::downgrade(&f));
        f
    };
    rebuild_chips();

    let cancel = gtk::Button::builder().label("Cancel").css_classes(["pill"]).build();
    let send = gtk::Button::builder().css_classes(["suggested-action", "pill"]).build();
    set_send_state(&send, false);
    let attach = gtk::Button::builder()
        .child(&adw::ButtonContent::builder().icon_name("mail-attachment-symbolic").label("Attach").build())
        .tooltip_text("Attach Files")
        .css_classes(["pill-btn"])
        .build();
    let format_toggle = gtk::ToggleButton::builder()
        .child(&adw::ButtonContent::builder().icon_name("format-text-rich-symbolic").label("Format").build())
        .tooltip_text("Bold, italic, and underline (Ctrl+B, I, U)")
        .css_classes(["pill-btn"])
        .build();
    let send_later_list = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(6)
        .margin_end(6)
        .build();
    let send_later_pop = gtk::Popover::builder().child(&send_later_list).build();
    let send_later = gtk::MenuButton::builder()
        .icon_name("alarm-symbolic")
        .tooltip_text("Send later")
        .popover(&send_later_pop)
        .css_classes(["pill-btn"])
        .build();
    send_later.update_property(&[gtk::accessible::Property::Label("Send later")]);

    let header_title = adw::WindowTitle::new(title, "");
    let header = adw::HeaderBar::builder()
        .show_end_title_buttons(false)
        .show_start_title_buttons(false)
        .title_widget(&header_title)
        .build();
    header.add_css_class("hato-compose-header");
    header.pack_start(&cancel);
    header.pack_end(&send);

    let toasts = adw::ToastOverlay::new();
    if from.selected() >= unavailable {
        toasts.add_toast(adw::Toast::new("The original sender is unavailable. Choose a From address"));
    }

    // Bold, italic, underline, bullet list, and links for Compose.
    let formats = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .halign(gtk::Align::Start)
        .margin_start(14)
        .margin_top(6)
        .css_classes(["linked"])
        .visible(false)
        .build();
    let apply_format: Rc<dyn Fn(usize)> = {
        let (text, tags, toasts) = (text.clone(), format_tags.clone(), toasts.clone());
        Rc::new(move |k: usize| {
            let buffer = text.buffer();
            match buffer.selection_bounds() {
                Some((start, end)) => {
                    if start.has_tag(&tags[k]) {
                        buffer.remove_tag(&tags[k], &start, &end);
                    } else {
                        buffer.apply_tag(&tags[k], &start, &end);
                    }
                }
                None => toasts.add_toast(adw::Toast::new("Select the text to format first")),
            }
        })
    };
    for (k, (icon, tip)) in [
        ("format-text-bold-symbolic", "Bold (Ctrl+B)"),
        ("format-text-italic-symbolic", "Italic (Ctrl+I)"),
        ("format-text-underline-symbolic", "Underline (Ctrl+U)"),
    ]
    .into_iter()
    .enumerate()
    {
        let button = gtk::Button::builder().icon_name(icon).tooltip_text(tip).build();
        let apply_format = apply_format.clone();
        button.connect_clicked(move |_| apply_format(k));
        formats.append(&button);
    }
    let bullet_btn = gtk::Button::builder()
        .icon_name("view-list-bullet-symbolic")
        .tooltip_text("Bulleted List (Ctrl+Shift+L)")
        .build();
    {
        let text = text.clone();
        bullet_btn.connect_clicked(move |_| toggle_bullet_list(&text.buffer()));
    }
    formats.append(&bullet_btn);

    let link_btn = gtk::Button::builder()
        .icon_name("insert-link-symbolic")
        .tooltip_text("Insert Link (Ctrl+K)")
        .build();
    formats.append(&link_btn);

    {
        let formats = formats.clone();
        format_toggle.connect_toggled(move |b| formats.set_visible(b.is_active()));
    }

    let footer = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .margin_start(12)
        .margin_end(12)
        .margin_top(8)
        .margin_bottom(12)
        .valign(gtk::Align::Center)
        .css_classes(["hato-compose-footer"])
        .build();
    footer.append(&attach);
    footer.append(&format_toggle);
    footer.append(&send_later);
    footer.append(&draft_status);

    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .css_classes(["hato-compose-card"])
        .margin_start(10)
        .margin_end(10)
        .margin_bottom(10)
        .build();
    body.append(&fields);
    body.append(&text_scroll);
    body.append(&files_scroll);
    body.append(&formats);
    body.append(&footer);
    toasts.set_child(Some(&body));

    let view = adw::ToolbarView::builder().content(&toasts).build();
    view.add_top_bar(&header);

    let window = adw::Window::builder()
        .transient_for(&ui.window)
        .title(title)
        .default_width(720)
        .default_height(700)
        .width_request(360)
        .height_request(420)
        .content(&view)
        .build();
    window.add_css_class("hato");
    crate::style_mail_window(&window);

    let open_insert_link: Rc<dyn Fn()> = {
        let text = text.clone();
        let window = window.clone();
        let toasts = toasts.clone();
        Rc::new(move || {
            let buffer = text.buffer();
            let selected = buffer
                .selection_bounds()
                .map(|(s, e)| buffer.text(&s, &e, false).to_string())
                .unwrap_or_default();
            let fields_box = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(8)
                .margin_top(6)
                .build();
            let label_entry = gtk::Entry::builder()
                .placeholder_text("Link text (optional)")
                .text(&selected)
                .build();
            let url_entry = gtk::Entry::builder()
                .placeholder_text("https://example.com")
                .activates_default(true)
                .build();
            fields_box.append(&url_entry);
            fields_box.append(&label_entry);

            let ask = adw::AlertDialog::builder()
                .heading("Insert Link")
                .body("Add a web (https://) or email (mailto:) link to your message.")
                .extra_child(&fields_box)
                .default_response("insert")
                .close_response("cancel")
                .build();
            ask.add_response("cancel", "Cancel");
            ask.add_response("insert", "Insert");
            ask.set_response_appearance("insert", adw::ResponseAppearance::Suggested);
            ask.set_focus(Some(&url_entry));

            let buffer = buffer.clone();
            let toasts = toasts.clone();
            ask.connect_response(None, move |_, response| {
                if response != "insert" {
                    return;
                }
                let raw_url = url_entry.text().trim().to_string();
                let url = if !raw_url.contains("://") && !raw_url.to_ascii_lowercase().starts_with("mailto:") {
                    format!("https://{raw_url}")
                } else {
                    raw_url
                };
                if !is_safe_link_url(&url) {
                    toasts.add_toast(adw::Toast::new("Enter a valid https://, http://, or mailto: link"));
                    return;
                }
                insert_link(&buffer, &label_entry.text(), &url);
            });
            ask.present(Some(&window));
        })
    };
    {
        let open_insert_link = open_insert_link.clone();
        link_btn.connect_clicked(move |_| open_insert_link());
    }
    {
        let keys = gtk::EventControllerKey::new();
        let apply_format = apply_format.clone();
        let open_insert_link = open_insert_link.clone();
        let text_ref = text.clone();
        let attached = attached.clone();
        let file_revision = file_revision.clone();
        let rebuild_chips = rebuild_chips.clone();
        let toasts = toasts.clone();
        let paste_count = Rc::new(Cell::new(0u32));
        keys.connect_key_pressed(move |_, key, _, state| {
            if !state.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
                return glib::Propagation::Proceed;
            }
            let shift = state.contains(gtk::gdk::ModifierType::SHIFT_MASK);
            match key {
                gtk::gdk::Key::b | gtk::gdk::Key::B if !shift => {
                    apply_format(0);
                    glib::Propagation::Stop
                }
                gtk::gdk::Key::i | gtk::gdk::Key::I if !shift => {
                    apply_format(1);
                    glib::Propagation::Stop
                }
                gtk::gdk::Key::u | gtk::gdk::Key::U if !shift => {
                    apply_format(2);
                    glib::Propagation::Stop
                }
                gtk::gdk::Key::k | gtk::gdk::Key::K if !shift => {
                    open_insert_link();
                    glib::Propagation::Stop
                }
                gtk::gdk::Key::l | gtk::gdk::Key::L if shift => {
                    toggle_bullet_list(&text_ref.buffer());
                    glib::Propagation::Stop
                }
                gtk::gdk::Key::v | gtk::gdk::Key::V if !shift => {
                    let clipboard = text_ref.clipboard();
                    let formats = clipboard.formats();
                    if formats.contains_type(gtk::gdk::Texture::static_type())
                        && !formats.contains_type(glib::Type::STRING)
                    {
                        let attached = attached.clone();
                        let rebuild_chips = rebuild_chips.clone();
                        let toasts = toasts.clone();
                        let paste_count = paste_count.clone();
                        let file_revision = file_revision.clone();
                        clipboard.read_texture_async(gio::Cancellable::NONE, move |res| {
                            let Ok(Some(texture)) = res else { return };
                            let bytes = texture.save_to_png_bytes();
                            let data = bytes.as_ref().to_vec();
                            let total: usize = attached.borrow().iter().map(|a| a.data.len()).sum();
                            if total.saturating_add(data.len()) > MAX_ATTACHED_BYTES {
                                toasts.add_toast(adw::Toast::new("Image was not attached: files can add up to 25 MB"));
                                return;
                            }
                            let n = paste_count.get() + 1;
                            paste_count.set(n);
                            attached.borrow_mut().push(Attachment {
                                name: format!("pasted-image-{n}.png"),
                                mime: "image/png".into(),
                                data,
                            });
                            file_revision.set(file_revision.get() + 1);
                            rebuild_chips();
                            toasts.add_toast(adw::Toast::new("Pasted image attached"));
                        });
                        return glib::Propagation::Stop;
                    }
                    glib::Propagation::Proceed
                }
                _ => glib::Propagation::Proceed,
            }
        });
        text.add_controller(keys);
    }

    // Swap account signatures and account color dot when changing From.
    {
        let previous_from = Rc::new(Cell::new(from.selected()));
        let ui = ui.clone();
        let identities = identities.clone();
        let text = text.clone();
        from.connect_selected_notify(move |drop_down| {
            let next = drop_down.selected();
            update_from_dot(next);
            let prev = previous_from.replace(next);
            if prev == next {
                return;
            }
            let old_name = identities.get(prev as usize).map(|id| id.account.name.as_str()).unwrap_or("");
            let new_name = identities.get(next as usize).map(|id| id.account.name.as_str()).unwrap_or("");
            if old_name == new_name {
                return;
            }
            let old_sig = signature_block(&ui, old_name);
            let new_sig = signature_block(&ui, new_name);
            let buf = text.buffer();
            let full = buf.text(&buf.start_iter(), &buf.end_iter(), false).to_string();
            if let Some((start_c, end_c)) = signature_replacement(&full, &old_sig, &new_sig) {
                buf.begin_user_action();
                let mut start = buf.iter_at_offset(start_c as i32);
                let mut end = buf.iter_at_offset(end_c as i32);
                if start_c < end_c {
                    buf.delete(&mut start, &mut end);
                }
                if !new_sig.is_empty() {
                    let mut at = buf.iter_at_offset(start_c as i32);
                    buf.insert(&mut at, &new_sig);
                }
                buf.end_user_action();
            }
        });
    }

    suggest_addresses(ui, &to);
    suggest_addresses(ui, &cc);
    suggest_addresses(ui, &bcc);

    // What the window holds now, as a draft.
    let snapshot: Rc<dyn Fn() -> Draft> = {
        let (from, to, cc, subject, text) = (from.clone(), to.clone(), cc.clone(), subject.clone(), text.clone());
        let bcc = bcc.clone();
        let format_tags = format_tags.clone();
        let origin = origin.clone();
        let identities = identities.clone();
        let draft_id = draft_id.clone();
        let draft_revision = draft_revision.clone();
        let in_reply_to = in_reply_to.clone();
        let references = references.clone();
        Rc::new(move || {
            let b = text.buffer();
            Draft {
                id: draft_id.get(),
                revision: draft_revision.get(),
                account: identities.get(from.selected() as usize)
                    .map(|id| id.account.name.clone()).unwrap_or_else(|| original_sender.0.clone()),
                from_addr: identities.get(from.selected() as usize)
                    .map(|id| id.from_addr.clone()).or_else(|| original_sender.1.clone()),
                to: to.text().to_string(),
                cc: cc.text().to_string(),
                bcc: bcc.text().to_string(),
                remote_id: None,
                origin_id: origin.clone().filter(|_| identities.get(from.selected() as usize)
                    .is_none_or(|id| id.account.name == original_sender.0)),
                subject: subject.text().to_string(),
                body: b.text(&b.start_iter(), &b.end_iter(), false).to_string(),
                html: buffer_to_html(&b, &format_tags),
                in_reply_to: in_reply_to.clone(),
                references: references.clone(),
                updated: 0,
            }
        })
    };
    let build_outgoing: Rc<dyn Fn() -> Outgoing> = {
        let (from, to, cc, bcc, subject, text) = (
            from.clone(),
            to.clone(),
            cc.clone(),
            bcc.clone(),
            subject.clone(),
            text.clone(),
        );
        let format_tags = format_tags.clone();
        let identities = identities.clone();
        let in_reply_to = in_reply_to.clone();
        let references = references.clone();
        let attached = attached.clone();
        Rc::new(move || {
            let b = text.buffer();
            let mut out = Outgoing {
                to: hato_engine::split_addresses(&to.text()),
                cc: hato_engine::split_addresses(&cc.text()),
                bcc: hato_engine::split_addresses(&bcc.text()),
                html: buffer_to_html(&b, &format_tags),
                subject: subject.text().to_string(),
                body: b.text(&b.start_iter(), &b.end_iter(), false).to_string(),
                in_reply_to: in_reply_to.clone(),
                references: references.clone(),
                attachments: attached.borrow().clone(),
                ..Outgoing::default()
            };
            if let Some(sender) = identities.get(from.selected() as usize) {
                sender.apply_to(&mut out);
            }
            out
        })
    };
    let save = {
        let ui = ui.clone();
        Rc::new(move |d: &Draft, files: &[Attachment], now| {
            let account = ui.store.account(&d.account)?;
            if !accounts.iter().any(|a| account.as_ref().is_some_and(|current| a.id == current.id)) {
                return Err(hato_engine::Error::Other("Account changed. Choose another From address.".into()));
            }
            ui.store.save_draft_with_attachments(d, files, now)
        })
    };
    let initial = snapshot();
    let last_saved = Rc::new(RefCell::new((initial.clone(), file_revision.get())));
    let finished = Rc::new(Cell::new(false));
    // Keep quote/signature dimming updated and clear "Draft saved" when editing.
    {
        let draft_status = draft_status.clone();
        let dim_tag = dim_tag.clone();
        text.buffer().connect_changed(move |buf| {
            draft_status.set_label("");
            apply_quote_dimming(buf, &dim_tag);
        });
    }

    // Auto-save drafts every 30 seconds while editing (not for Outbox items or demo mode).
    if ui.db.is_some() && outbox_id.get() == 0 {
        let ui = ui.clone();
        let weak_window = window.downgrade();
        let snapshot = snapshot.clone();
        let attached = attached.clone();
        let draft_id = draft_id.clone();
        let last_saved = last_saved.clone();
        let file_revision = file_revision.clone();
        let finished = finished.clone();
        let draft_status = draft_status.clone();
        let save = save.clone();
        let initial_body = initial.body.clone();
        let initial_html = initial.html.clone();
        glib::timeout_add_seconds_local(30, move || {
            let Some(win) = weak_window.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if finished.get() || !win.is_visible() {
                return glib::ControlFlow::Break;
            }
            // A close dialog already holds a snapshot. Do not auto-save a
            // second copy (or advance its revision) while awaiting a choice.
            if win.visible_dialog().is_some() {
                return glib::ControlFlow::Continue;
            }
            let now = snapshot();
            let cur_files = file_revision.get();
            let has_content = !now.to.trim().is_empty()
                || !now.cc.trim().is_empty()
                || !now.bcc.trim().is_empty()
                || !now.subject.trim().is_empty()
                || !attached.borrow().is_empty()
                || now.body != initial_body
                || now.html != initial_html;
            let changed = {
                let prev = last_saved.borrow();
                prev.0 != now || prev.1 != cur_files
            };
            if has_content && changed {
                let unix = glib::DateTime::now_local().map(|t| t.to_unix()).unwrap_or(0);
                let files = attached.borrow().clone();
                if let Ok(id) = save(&now, &files, unix) {
                    let was_new = draft_id.get() == 0;
                    ui.editing_drafts.borrow_mut().insert(id);
                    draft_id.set(id);
                    let mut saved_snap = now;
                    saved_snap.id = id;
                    if !was_new {
                        saved_snap.revision += 1;
                        draft_revision.set(saved_snap.revision);
                    }
                    *last_saved.borrow_mut() = (saved_snap, cur_files);
                    draft_status.set_label("✓  Draft saved");
                    if was_new {
                        ui.rebuild_nav();
                    }
                } else {
                    draft_status.set_label("Draft not saved");
                }
            }
            glib::ControlFlow::Continue
        });
    }

    {
        let window = window.clone();
        cancel.connect_clicked(move |_| window.close());
    }
    {
        // Closing with changes asks whether to keep them (in Outbox or Drafts).
        let ui = ui.clone();
        let snapshot = snapshot.clone();
        let build_outgoing = build_outgoing.clone();
        let finished = finished.clone();
        let attached = attached.clone();
        let outbox_id = outbox_id.clone();
        let draft_id = draft_id.clone();
        let last_saved = last_saved.clone();
        let file_revision = file_revision.clone();
        let toasts = toasts.clone();
        let from = from.clone();
        let identities = identities.clone();
        window.connect_close_request(move |window| {
            let release_editor = || {
                ui.editing_drafts.borrow_mut().remove(&draft_id.get());
                ui.editing_outbox.borrow_mut().remove(&outbox_id.get());
                glib::Propagation::Proceed
            };
            if finished.get() || ui.db.is_none() {
                return release_editor();
            }
            let mut now = snapshot();
            let cur_files = file_revision.get();
            let oid = outbox_id.get();
            let unchanged = {
                let prev = last_saved.borrow();
                prev.0 == now && prev.1 == cur_files
            };
            if unchanged && !(unsaved && draft_id.get() == 0) {
                if oid != 0 && paused_here {
                    if let Err(e) = ui.store.resume_outgoing_edit(oid) {
                        ui.toast(&e.to_string());
                    }
                }
                if oid != 0 || draft_id.get() != 0 {
                    ui.rebuild_nav();
                    ui.refresh();
                }
                return release_editor();
            }
            let current = if oid != 0 {
                ui.store.outgoing_edit_is_current(oid)
            } else {
                ui.store.draft_is_current(&now)
            };
            let conflict = match current {
                Ok(current) => !current,
                Err(e) => {
                    toasts.add_toast(adw::Toast::new(&e.to_string()));
                    return glib::Propagation::Stop;
                }
            };
            if oid != 0 && !conflict {
                let dialog = adw::AlertDialog::builder()
                    .heading("Update Queued Message?")
                    .body("Delivery is paused while you edit. Updating resumes delivery at the scheduled time or as soon as possible.")
                    .default_response("update")
                    .close_response("back")
                    .build();
                dialog.add_response("back", "Keep Writing");
                dialog.add_response("remove", "Remove from Outbox");
                dialog.add_response("update", "Update Outbox");
                dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
                dialog.set_response_appearance("update", adw::ResponseAppearance::Suggested);
                let ui = ui.clone();
                let finished = finished.clone();
                let window2 = window.clone();
                let out = build_outgoing();
                let toasts = toasts.clone();
                let from = from.clone();
                let identities = identities.clone();
                dialog.connect_response(None, move |_, response| {
                    match response {
                        "update" => {
                            let Some(id) = identities.get(from.selected() as usize) else {
                                toasts.add_toast(adw::Toast::new("Choose a From address first"));
                                return;
                            };
                            if let Err(e) = check_sender(&ui.store, &id.account, &out) {
                                toasts.add_toast(adw::Toast::new(&e.to_string()));
                                return;
                            }
                            let unix = glib::DateTime::now_local().map(|t| t.to_unix()).unwrap_or(0);
                            match ui.store.replace_outgoing(oid, &now.account, &out, unix) {
                                Ok(_) => ui.toast("Updated in Outbox"),
                                Err(e) => {
                                    toasts.add_toast(adw::Toast::new(&format!("Outbox update failed: {e}")));
                                    return;
                                }
                            }
                        }
                        "remove" => {
                            if let Err(e) = ui.store.remove_outgoing(oid) {
                                toasts.add_toast(adw::Toast::new(&e.to_string()));
                                return;
                            }
                            ui.toast("Removed from Outbox");
                        }
                        _ => return,
                    }
                    finished.set(true);
                    window2.close();
                    ui.rebuild_nav();
                    ui.refresh();
                });
                dialog.present(Some(window));
                return glib::Propagation::Stop;
            }
            if conflict {
                // Neither Save nor Discard may touch the other editor's copy.
                now.id = 0;
                now.revision = 0;
                now.origin_id = None;
                now.remote_id = None;
            }
            let dialog = adw::AlertDialog::builder()
                .heading(if conflict { "Save a Separate Draft?" } else { "Save This Draft?" })
                .body(if conflict {
                    "The original message changed or was removed. You can keep your edits and attachments in a new draft."
                } else if attached.borrow().is_empty() {
                    "You can pick it up again from Drafts."
                } else {
                    "You can pick it up again from Drafts, including attached files."
                })
                .default_response("save")
                .close_response("back")
                .build();
            dialog.add_response("back", "Keep Writing");
            dialog.add_response("discard", if conflict { "Discard My Edits" } else { "Discard" });
            dialog.add_response("save", if conflict { "Save a Copy" } else { "Save" });
            dialog.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
            dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
            let ui = ui.clone();
            let finished = finished.clone();
            let window2 = window.clone();
            let files = attached.borrow().clone();
            let save = save.clone();
            let toasts = toasts.clone();
            dialog.connect_response(None, move |_, response| {
                match response {
                    "save" => {
                        let unix = glib::DateTime::now_local().map(|t| t.to_unix()).unwrap_or(0);
                        match save(&now, &files, unix) {
                            Ok(_) => ui.toast("Saved to Drafts"),
                            Err(e) => {
                                toasts.add_toast(adw::Toast::new(&format!("Draft not saved: {e}")));
                                return;
                            }
                        }
                    }
                    "discard" => {
                        if now.id != 0 {
                            if let Err(e) = ui.store.discard_draft(&now) {
                                toasts.add_toast(adw::Toast::new(&e.to_string()));
                                return;
                            }
                        }
                    }
                    _ => return,
                }
                finished.set(true);
                window2.close();
                ui.refresh();
            });
            dialog.present(Some(window));
            glib::Propagation::Stop
        });
    }
    let add_files: Rc<dyn Fn(Vec<gio::File>)> = {
        let attached = attached.clone();
        let file_revision = file_revision.clone();
        let rebuild_chips = rebuild_chips.clone();
        let toasts = toasts.clone();
        Rc::new(move |files: Vec<gio::File>| {
            let mut added_any = false;
            for file in files {
                let name = file
                    .basename()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "attachment".into());
                if file.query_file_type(gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE)
                    == gio::FileType::Directory
                {
                    toasts.add_toast(adw::Toast::new(&format!("{name} is a folder and cannot be attached")));
                    continue;
                }
                let total: usize = attached.borrow().iter().map(|a| a.data.len()).sum();
                if let Ok(info) =
                    file.query_info("standard::size", gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE)
                {
                    let size = info.size();
                    if size >= 0 && (size as u64).saturating_add(total as u64) > MAX_ATTACHED_BYTES as u64 {
                        toasts.add_toast(adw::Toast::new(&format!(
                            "{name} was not attached: files can add up to 25 MB"
                        )));
                        continue;
                    }
                }
                let data = match file.load_contents(gio::Cancellable::NONE) {
                    Ok((data, _)) => data.to_vec(),
                    Err(e) => {
                        toasts.add_toast(adw::Toast::new(&format!("{name} could not be read: {}", e.message())));
                        continue;
                    }
                };
                if total.saturating_add(data.len()) > MAX_ATTACHED_BYTES {
                    toasts.add_toast(adw::Toast::new(&format!(
                        "{name} was not attached: files can add up to 25 MB"
                    )));
                    continue;
                }
                let (kind, _) = gio::content_type_guess(Some(name.as_str()), &data[..]);
                let mime = gio::content_type_get_mime_type(&kind)
                    .map(|m| m.to_string())
                    .unwrap_or_else(|| "application/octet-stream".into());
                attached.borrow_mut().push(Attachment { name, mime, data });
                added_any = true;
            }
            if added_any {
                file_revision.set(file_revision.get() + 1);
                rebuild_chips();
            }
        })
    };
    {
        let window = window.clone();
        let add_files = add_files.clone();
        attach.connect_clicked(move |_| {
            let dialog = gtk::FileDialog::builder().title("Attach Files").modal(true).build();
            let add_files = add_files.clone();
            dialog.open_multiple(Some(&window), gio::Cancellable::NONE, move |result| {
                let Ok(list) = result else { return };
                let files: Vec<gio::File> = (0..list.n_items())
                    .filter_map(|i| list.item(i).and_downcast::<gio::File>())
                    .collect();
                add_files(files);
            });
        });
    }
    {
        // Support dragging files from GNOME Files onto the compose window.
        let drop_target = gtk::DropTarget::new(gtk::gdk::FileList::static_type(), gtk::gdk::DragAction::COPY);
        {
            let body = body.clone();
            drop_target.connect_enter(move |_, _, _| {
                body.add_css_class("hato-drop-active");
                gtk::gdk::DragAction::COPY
            });
        }
        {
            let body = body.clone();
            drop_target.connect_leave(move |_| {
                body.remove_css_class("hato-drop-active");
            });
        }
        {
            let body = body.clone();
            let add_files = add_files.clone();
            drop_target.connect_drop(move |_, value, _, _| {
                body.remove_css_class("hato-drop-active");
                if let Ok(list) = value.get::<gtk::gdk::FileList>() {
                    let files = list.files();
                    if !files.is_empty() {
                        add_files(files);
                        return true;
                    }
                }
                false
            });
        }
        body.add_controller(drop_target);
    }
    {
        let ui = ui.clone();
        let window = window.clone();
        let toasts = toasts.clone();
        let identities = identities.clone();
        let from = from.clone();
        let build_outgoing = build_outgoing.clone();
        let snapshot = snapshot.clone();
        let finished = finished.clone();
        let outbox_id = outbox_id.clone();
        let send_later_list = send_later_list.clone();
        send_later_pop.connect_show(move |pop| {
            while let Some(child) = send_later_list.first_child() {
                send_later_list.remove(&child);
            }
            for (label, ts) in schedule_presets() {
                let row_label = gtk::Label::builder().label(&label).xalign(0.0).build();
                let btn = gtk::Button::builder()
                    .child(&row_label)
                    .css_classes(["flat"])
                    .build();
                let ui = ui.clone();
                let window = window.clone();
                let toasts = toasts.clone();
                let identities = identities.clone();
                let from = from.clone();
                let build_outgoing = build_outgoing.clone();
                let snapshot = snapshot.clone();
                let finished = finished.clone();
                let outbox_id = outbox_id.clone();
                let pop = pop.clone();
                btn.connect_clicked(move |_| {
                    pop.popdown();
                    let note = |msg: &str| toasts.add_toast(adw::Toast::new(msg));
                    let out = build_outgoing();
                    if out.to.is_empty() && out.cc.is_empty() && out.bcc.is_empty() {
                        note("Add at least one recipient");
                        return;
                    }
                    let Some(account) = identities.get(from.selected() as usize).map(|id| id.account.clone()) else {
                        note("Choose a From address first");
                        return;
                    };
                    if account.smtp.is_none() {
                        note("Sending is not set up for this account yet");
                        return;
                    }
                    if ui.db.is_none() {
                        note("Sample mail cannot be scheduled");
                        return;
                    }
                    if let Err(e) = check_sender(&ui.store, &account, &out) {
                        note(&e.to_string());
                        return;
                    }
                    let as_draft = snapshot();
                    let editing = (outbox_id.get() != 0).then_some(outbox_id.get());
                    match ui.store.queue_composed(&as_draft, &out, editing, crate::unix_now(), Some(ts), false) {
                        Ok(_) => {
                            finished.set(true);
                            window.close();
                            ui.rebuild_nav();
                            ui.refresh();
                            ui.toast(&format!("Scheduled for {}", format_schedule_time(ts)));
                        }
                        Err(e) => note(&e.to_string()),
                    }
                });
                send_later_list.append(&btn);
            }
        });
    }
    {
        let ui = ui.clone();
        let window = window.clone();
        let send_button = send.clone();
        let build_outgoing = build_outgoing.clone();
        let outbox_id = outbox_id.clone();
        send.connect_clicked(move |_| {
            let note = |msg: &str| toasts.add_toast(adw::Toast::new(msg));
            let out = build_outgoing();
            if out.to.is_empty() && out.cc.is_empty() && out.bcc.is_empty() {
                note("Add at least one recipient");
                return;
            }
            let Some(account) = identities.get(from.selected() as usize).map(|id| id.account.clone()) else {
                note("Choose a From address first");
                return;
            };
            if account.smtp.is_none() {
                note("Sending is not set up for this account yet");
                return;
            }
            if ui.db.is_none() {
                note("Sample mail cannot be sent");
                return;
            }

            if let Err(e) = check_sender(&ui.store, &account, &out) {
                note(&e.to_string());
                return;
            }
            let ui2 = ui.clone();
            let window = window.clone();
            let toasts = toasts.clone();
            let send_button = send_button.clone();
            let snapshot = snapshot.clone();
            let finished = finished.clone();
            let editing = (outbox_id.get() != 0).then_some(outbox_id.get());
            let build_outgoing = build_outgoing.clone();
            let over: gtk::Widget = window.clone().upcast();
            let as_draft = snapshot();
            if !send_button.is_sensitive() {
                return;
            }
            set_send_state(&send_button, true);
            ui.credential(&account.clone(), true, Some(over), move |secret| {
                set_send_state(&send_button, false);
                let Some(password) = secret else { return };
                if finished.get() || !window.is_visible() {
                    return;
                }
                if snapshot() != as_draft || build_outgoing() != out {
                    toasts.add_toast(adw::Toast::new("Message changed. Review it before sending"));
                    return;
                }
                match send::submit(&ui2, account, password, &out, &as_draft, editing) {
                    Ok(()) => {
                        finished.set(true);
                        window.close();
                        ui2.rebuild_nav();
                        ui2.refresh();
                    }
                    Err(e) => toasts.add_toast(adw::Toast::new(&format!("Could not queue message: {e}"))),
                }
            });
        });
    }

    if matches!(start, Start::ReplyWithText(_, _)) {
        ui.quick_reply.set_text("");
    }
    window.present();
    if !to.text().is_empty() {
        text.grab_focus();
    } else {
        to.grab_focus();
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    use hato_engine::{Recipients, Security, Store};

    fn identities() -> Vec<SenderIdentity> {
        let store = Store::open_in_memory().unwrap();
        for name in ["personal", "work"] {
            store.add_account(name, "127.0.0.1", 143, name, Security::PlainLocalOnly).unwrap();
        }
        store.add_alias("personal", "club@example.test", "Club", "answers@example.test").unwrap();
        sender_identities(&store, &store.accounts().unwrap()).unwrap()
    }

    #[test]
    fn queued_primary_and_alias_reopen_with_the_exact_saved_sender() {
        let store = Store::open_in_memory().unwrap();
        store.add_account("work", "127.0.0.1", 143, "me", Security::PlainLocalOnly).unwrap();
        let account = store.set_smtp("work", "127.0.0.1", 25, hato_engine::SmtpSecurity::PlainLocalOnly,
            "me@example.test", "Me").unwrap();
        store.add_alias("work", "club@example.test", "Club", "answers@example.test").unwrap();
        let ids = sender_identities(&store, &[account]).unwrap();
        for id in &ids {
            let mut out = Outgoing::default();
            id.apply_to(&mut out);
            store.queue_outgoing("work", &out, 10).unwrap();
        }
        for (i, item) in store.outbox().unwrap().iter().enumerate() {
            let addr = item.message.from_addr.as_deref();
            assert_eq!(addr, Some(ids[i].from_addr.as_str()));
            assert_eq!(saved_sender_index(&ids, "work", addr), Some(i));
        }
        assert_eq!(saved_sender_index(&ids, "work", None), Some(0));
        assert_eq!(saved_sender_index(&ids, "work", Some("removed@example.test")), None);
    }

    #[test]
    fn replies_preserve_the_addressed_alias_and_reply_to() {
        let ids = identities();
        let recipients = Recipients { to: vec!["CLUB@example.test".into()], cc: vec![] };
        let mut out = Outgoing::default();
        reply_identity(&ids, "personal", &recipients).unwrap().apply_to(&mut out);
        assert_eq!(out.from_addr.as_deref(), Some("club@example.test"));
        assert_eq!(out.from_name.as_deref(), Some("Club"));
        assert_eq!(out.reply_to.as_deref(), Some("answers@example.test"));
    }

    #[test]
    fn copied_alias_is_preferred_only_for_its_own_account() {
        let ids = identities();
        let recipients = Recipients { to: vec!["main@example.test".into()], cc: vec!["club@example.test".into()] };
        assert!(reply_identity(&ids, "personal", &recipients).unwrap().is_alias);
        assert!(!reply_identity(&ids, "work", &recipients).unwrap().is_alias);
        assert!(reply_identity(&ids, "removed", &recipients).is_none());
    }

    #[test]
    fn invitation_response_uses_the_addressed_alias_and_queues_only_once() {
        let store = Store::open_in_memory().unwrap();
        store.fill_with_demo_mail(1_800_000_000).unwrap();
        let inbox = store.account("iCloud").unwrap().unwrap();
        let m = store.message(&inbox, 4).unwrap().unwrap();
        let body = store.body_of(&m).unwrap().unwrap();
        let alias = hato_engine::recipients(&body.raw).to.into_iter().next().unwrap();
        let account = store.set_smtp(&m.account, "127.0.0.1", 25, hato_engine::SmtpSecurity::PlainLocalOnly,
            "primary@example.test", "Me").unwrap();
        store.add_alias(&m.account, &alias, "Club", "").unwrap();
        let invite = hato_engine::calendar_invite(&body.raw).unwrap();
        let response = calendar_response(&store, &account, &m, &invite, hato_engine::RsvpStatus::Accepted).unwrap();
        assert_eq!(response.from_addr.as_deref(), Some(alias.as_str()));
        let ics = String::from_utf8_lossy(&response.attachments[0].data);
        assert!(ics.contains(&alias) && !ics.contains("primary@example.test"));
        assert!(response.in_reply_to.is_some());
        store.queue_rsvp(&account, &response, 10).unwrap();
        assert!(store.queue_rsvp(&account, &response, 11).is_err());
        assert_eq!(store.outbox_count().unwrap(), 1);
        store.remove_alias(&m.account, &alias).unwrap();
        assert!(check_sender(&store, &account, &response).is_err());
    }
}
