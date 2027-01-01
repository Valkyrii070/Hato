//! Application preferences dialog and per-account signature editor.

use crate::{accounts, secrets, worker, Ui};
use adw::prelude::*;
use gtk::glib;
use std::rc::Rc;

/// A small window for writing an account's signature.
fn edit_signature(ui: &Rc<Ui>, account: &str, over: &adw::PreferencesDialog) {
    let current = ui.store.account(account).ok().flatten().map(|a| a.signature).unwrap_or_default();
    let text = gtk::TextView::builder()
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(12)
        .bottom_margin(12)
        .left_margin(14)
        .right_margin(14)
        .build();
    text.update_property(&[gtk::accessible::Property::Label("Signature")]);
    text.buffer().set_text(&current);
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .min_content_height(140)
        .child(&text)
        .css_classes(["card"])
        .build();
    let dialog = adw::AlertDialog::builder()
        .heading("Signature")
        .body(format!("Added to the end of new messages and replies from {account}. Leave it empty for none."))
        .extra_child(&scroll)
        .default_response("save")
        .close_response("cancel")
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("save", "Save");
    dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
    dialog.set_focus(Some(&text));
    let ui = ui.clone();
    let account = account.to_string();
    dialog.connect_response(None, move |_, response| {
        if response != "save" {
            return;
        }
        let b = text.buffer();
        let new = b.text(&b.start_iter(), &b.end_iter(), false).to_string();
        match ui.store.set_signature(&account, &new) {
            Ok(()) => ui.toast("Signature saved"),
            Err(e) => ui.toast(&e.to_string()),
        }
    });
    dialog.present(Some(over));
}

/// Dialog for managing per-account From aliases (iCloud aliases, Hide My Email, Gmail "Send mail as")
/// and optional Reply-To addresses.
fn edit_aliases(ui: &Rc<Ui>, account: &str, over: &adw::PreferencesDialog) {
    let toasts = adw::ToastOverlay::new();
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(16)
        .margin_top(16)
        .margin_bottom(20)
        .margin_start(16)
        .margin_end(16)
        .build();

    let list_group = adw::PreferencesGroup::builder()
        .title("Sender Aliases")
        .description("Alternate From addresses for this account (such as iCloud aliases, Hide My Email, or Gmail \"Send mail as\").")
        .build();
    let list_box = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    list_group.add(&list_box);
    content.append(&list_group);

    let add_group = adw::PreferencesGroup::builder().title("Add Alias").build();
    let addr_row = adw::EntryRow::builder().title("Alias Email Address").build();
    let name_row = adw::EntryRow::builder().title("Display Name (optional)").build();
    let reply_row = adw::EntryRow::builder().title("Reply-To Address (optional)").build();
    add_group.add(&addr_row);
    add_group.add(&name_row);
    add_group.add(&reply_row);
    content.append(&add_group);

    let add_btn = gtk::Button::builder()
        .label("Add Alias")
        .halign(gtk::Align::End)
        .css_classes(["suggested-action", "pill"])
        .build();
    content.append(&add_btn);

    let clamp = adw::Clamp::builder().maximum_size(460).child(&content).build();
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&clamp)
        .build();
    let header = adw::HeaderBar::new();
    let view = adw::ToolbarView::builder().content(&scroll).build();
    view.add_top_bar(&header);
    toasts.set_child(Some(&view));

    let dialog = adw::Dialog::builder()
        .title(format!("Aliases — {account}"))
        .content_width(480)
        .content_height(520)
        .child(&toasts)
        .build();
    dialog.add_css_class("hato");

    let rebuild: Rc<dyn Fn()> = {
        let ui = ui.clone();
        let list_box = list_box.clone();
        let toasts = toasts.clone();
        let account = account.to_string();
        type WeakRebuild = std::rc::Weak<dyn Fn()>;
        let again: Rc<std::cell::RefCell<Option<WeakRebuild>>> = Rc::new(std::cell::RefCell::new(None));
        let again2 = again.clone();
        let f: Rc<dyn Fn()> = Rc::new(move || {
            list_box.remove_all();
            let aliases = ui.store.aliases(&account).unwrap_or_default();
            if aliases.is_empty() {
                list_box.append(
                    &adw::ActionRow::builder()
                        .title("No aliases configured")
                        .subtitle("Add an alias below to pick it from the From menu in Compose")
                        .build(),
                );
                return;
            }
            for alias in aliases {
                let mut sub = alias.address.clone();
                if !alias.reply_to.is_empty() {
                    sub.push_str(&format!("  ·  Reply-To: {}", alias.reply_to));
                }
                let title = if alias.name.is_empty() { &alias.address } else { &alias.name };
                let row = adw::ActionRow::builder()
                    .title(glib::markup_escape_text(title))
                    .subtitle(glib::markup_escape_text(&sub))
                    .build();
                let remove = gtk::Button::builder()
                    .icon_name("user-trash-symbolic")
                    .tooltip_text(format!("Remove {}", alias.address))
                    .valign(gtk::Align::Center)
                    .css_classes(["flat"])
                    .build();
                let ui = ui.clone();
                let toasts = toasts.clone();
                let account = account.clone();
                let addr = alias.address.clone();
                let again = again2.clone();
                remove.connect_clicked(move |_| {
                    if let Err(e) = ui.store.remove_alias(&account, &addr) {
                        toasts.add_toast(adw::Toast::new(&e.to_string()));
                        return;
                    }
                    toasts.add_toast(adw::Toast::new("Alias removed"));
                    if let Some(f) = again.borrow().as_ref().and_then(std::rc::Weak::upgrade) {
                        f();
                    }
                });
                row.add_suffix(&remove);
                list_box.append(&row);
            }
        });
        *again.borrow_mut() = Some(Rc::downgrade(&f));
        f
    };
    rebuild();

    {
        let ui = ui.clone();
        let toasts = toasts.clone();
        let account = account.to_string();
        let addr_row = addr_row.clone();
        let name_row = name_row.clone();
        let reply_row = reply_row.clone();
        let rebuild = rebuild.clone();
        add_btn.connect_clicked(move |_| {
            let addr = addr_row.text().trim().to_string();
            let name = name_row.text().trim().to_string();
            let reply = reply_row.text().trim().to_string();
            if !addr.contains('@') || addr.contains(' ') {
                toasts.add_toast(adw::Toast::new("Enter a valid email address"));
                return;
            }
            if !reply.is_empty() && (!reply.contains('@') || reply.contains(' ')) {
                toasts.add_toast(adw::Toast::new("Enter a valid Reply-To address or leave it blank"));
                return;
            }
            match ui.store.add_alias(&account, &addr, &name, &reply) {
                Ok(()) => {
                    addr_row.set_text("");
                    name_row.set_text("");
                    reply_row.set_text("");
                    rebuild();
                    toasts.add_toast(adw::Toast::new("Alias saved"));
                }
                Err(e) => toasts.add_toast(adw::Toast::new(&e.to_string())),
            }
        });
    }

    dialog.present(Some(over));
}

/// Preferences, including the list of accounts.
pub fn open_preferences(ui: &Rc<Ui>) {
    let dialog = adw::PreferencesDialog::new();
    let page = adw::PreferencesPage::builder().title("General").icon_name("preferences-system-symbolic").build();

    let switch = |title: &str, subtitle: &str, on: bool, set: fn(&mut crate::settings::Settings, bool)| {
        let row = adw::SwitchRow::builder().title(title).subtitle(subtitle).active(on).build();
        let ui = ui.clone();
        row.connect_active_notify(move |r| {
            set(&mut ui.settings.borrow_mut(), r.is_active());
            ui.settings.borrow().save();
            ui.refresh();
        });
        row
    };
    let s = ui.settings.borrow().clone();

    let reading = adw::PreferencesGroup::builder().title("Reading").build();
    reading.add(&switch(
        "Organise by conversation",
        "Show a message and its replies as one row",
        s.conversations,
        |s, on| s.conversations = on,
    ));
    reading.add(&switch(
        "Load remote pictures",
        "Senders can tell when a message is opened. Off, you can still load them per message",
        s.remote_images,
        |s, on| s.remote_images = on,
    ));
    page.add(&reading);

    let writing = adw::PreferencesGroup::builder().title("Writing").build();
    const UNDO_CHOICES: [(u32, &str); 4] =
        [(0, "Send immediately"), (5, "5 seconds"), (10, "10 seconds"), (20, "20 seconds")];
    let undo_delay = adw::ComboRow::builder()
        .title("Undo send delay")
        .subtitle("Hold outgoing messages briefly so you can cancel before they are sent")
        .model(&gtk::StringList::new(&UNDO_CHOICES.map(|c| c.1)))
        .selected(UNDO_CHOICES.iter().position(|c| c.0 == s.undo_send_seconds).unwrap_or(1) as u32)
        .build();
    {
        let ui = ui.clone();
        undo_delay.connect_selected_notify(move |r| {
            ui.settings.borrow_mut().undo_send_seconds = UNDO_CHOICES[r.selected() as usize].0;
            ui.settings.borrow().save();
        });
    }
    writing.add(&undo_delay);
    page.add(&writing);

    let checking = adw::PreferencesGroup::builder().title("New Mail").build();
    const CHOICES: [(u32, &str); 5] =
        [(0, "Only when I ask"), (5, "Every 5 minutes"), (10, "Every 10 minutes"), (30, "Every 30 minutes"), (60, "Every hour")];
    let every = adw::ComboRow::builder()
        .title("Check for mail")
        .model(&gtk::StringList::new(&CHOICES.map(|c| c.1)))
        .selected(CHOICES.iter().position(|c| c.0 == s.check_minutes).unwrap_or(2) as u32)
        .build();
    {
        let ui = ui.clone();
        every.connect_selected_notify(move |r| {
            ui.settings.borrow_mut().check_minutes = CHOICES[r.selected() as usize].0;
            ui.settings.borrow().save();
        });
    }
    checking.add(&every);
    checking.add(&switch(
        "Notify about new mail",
        "When Hato is not the window in front",
        s.notify,
        |s, on| s.notify = on,
    ));
    page.add(&checking);

    let security = adw::PreferencesGroup::builder().title("Passwords").build();
    security.add(&switch(
        "Keep passwords in the keyring",
        "Off, Hato asks once each time it is opened",
        s.keyring,
        |s, on| s.keyring = on,
    ));
    page.add(&security);

    let accounts = adw::PreferencesGroup::builder().title("Accounts").build();
    for a in ui.store.accounts().unwrap_or_default() {
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&a.name))
            .subtitle(glib::markup_escape_text(&if a.goa {
                format!("{} · signed in through GNOME Settings", a.host)
            } else {
                a.host.clone()
            }))
            .build();
        let aliases_btn = gtk::Button::builder()
            .label("Aliases")
            .tooltip_text(format!("Manage From aliases and Reply-To for {}", a.name))
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        {
            let ui = ui.clone();
            let name = a.name.clone();
            let over = dialog.clone();
            aliases_btn.connect_clicked(move |_| edit_aliases(&ui, &name, &over));
        }
        row.add_suffix(&aliases_btn);
        let sign = gtk::Button::builder()
            .label("Signature")
            .tooltip_text(format!("Edit the signature for {}", a.name))
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        {
            let ui = ui.clone();
            let name = a.name.clone();
            let over = dialog.clone();
            sign.connect_clicked(move |_| edit_signature(&ui, &name, &over));
        }
        row.add_suffix(&sign);
        let remove = gtk::Button::builder()
            .icon_name("user-trash-symbolic")
            .tooltip_text(format!("Remove {}", a.name))
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        let ui = ui.clone();
        let dialog2 = dialog.clone();
        let row2 = row.clone();
        remove.connect_clicked(move |_| {
            let unsent = match ui.store.has_unsent_mail(&a.name) {
                Ok(saved) => saved || ui.unsent_replies().iter().any(|r| r.account_id == a.id),
                Err(e) => {
                    ui.toast(&format!("Could not check unsent mail. {e}"));
                    return;
                }
            };
            let ask = adw::AlertDialog::builder()
                .heading(format!("Remove {}?", a.name))
                .body(if unsent {
                    "This will discard unsent replies, local drafts and queued messages for this account, including scheduled mail. Mail already on the server will remain there."
                } else {
                    "Its mail is removed from this computer. Nothing is deleted from the mail server."
                })
                .default_response("cancel")
                .close_response("cancel")
                .build();
            ask.add_response("cancel", "Cancel");
            ask.add_response("remove", "Remove");
            ask.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
            let ui = ui.clone();
            let a = a.clone();
            let row2 = row2.clone();
            ask.connect_response(None, move |_, response| {
                if response != "remove" {
                    return;
                }
                match ui.store.remove_account_checked(&a, unsent) {
                    Ok(()) => {
                        ui.quick_drafts.borrow_mut().retain(|_, r| r.account_id != a.id);
                        if ui.quick_message.borrow().as_ref().is_some_and(|r| r.account_id == a.id) {
                            ui.quick_reply.set_text("");
                            ui.quick_message.take();
                        }
                        ui.rejected.borrow_mut().remove(&a.name);
                        ui.passwords.borrow_mut().remove(&a.name);
                        ui.unwatch(&a.name);
                        hato_engine::close_pooled_sessions(&a);
                        if !a.goa {
                            let a = a.clone();
                            worker::run_plain(move |rt| rt.block_on(secrets::forget(&a)), |_| {});
                        }
                        row2.set_visible(false);
                        *ui.view.borrow_mut() = crate::View::AllInboxes;
                        ui.rebuild_nav();
                        ui.toast(&format!("{} removed", a.name));
                    }
                    Err(e) => ui.toast(&e.to_string()),
                }
            });
            ask.present(Some(&dialog2));
        });
        row.add_suffix(&remove);
        accounts.add(&row);
    }
    let add = adw::ActionRow::builder().title("Add Account…").activatable(true).build();
    add.add_suffix(&gtk::Image::from_icon_name("list-add-symbolic"));
    {
        let ui = ui.clone();
        let dialog = dialog.clone();
        add.connect_activated(move |_| {
            dialog.close();
            accounts::open_add(&ui);
        });
    }
    accounts.add(&add);
    let vips_group = adw::PreferencesGroup::builder()
        .title("VIP Senders")
        .description("Messages from VIPs appear in the VIPs mailbox. Add or remove VIPs from any message's More menu.")
        .build();
    let vips = ui.store.vips().unwrap_or_default();
    if vips.is_empty() {
        vips_group.add(
            &adw::ActionRow::builder()
                .title("No VIP senders yet")
                .subtitle("Open a message and choose Add to VIPs from the More menu")
                .build(),
        );
    } else {
        for vip in vips {
            let title = if vip.name.is_empty() { &vip.address } else { &vip.name };
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(title))
                .subtitle(glib::markup_escape_text(&vip.address))
                .build();
            let remove = gtk::Button::builder()
                .label("Remove")
                .valign(gtk::Align::Center)
                .css_classes(["flat"])
                .build();
            let ui = ui.clone();
            let addr = vip.address.clone();
            let row2 = row.clone();
            remove.connect_clicked(move |_| {
                if let Err(e) = ui.store.remove_vip(&addr) {
                    ui.toast(&e.to_string());
                    return;
                }
                row2.set_visible(false);
                ui.refresh();
                ui.show_current();
                ui.toast("Removed from VIPs");
            });
            row.add_suffix(&remove);
            vips_group.add(&row);
        }
    }
    page.add(&vips_group);

    let trusted_group = adw::PreferencesGroup::builder()
        .title("Trusted Image Senders")
        .description("Senders whose remote pictures load automatically, even when remote pictures are blocked globally.")
        .build();
    let trusted = ui.store.trusted_image_senders().unwrap_or_default();
    if trusted.is_empty() {
        trusted_group.add(
            &adw::ActionRow::builder()
                .title("No trusted senders yet")
                .subtitle("Click Always for Sender on any blocked-images banner to add one")
                .build(),
        );
    } else {
        for addr in trusted {
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&addr))
                .build();
            let remove = gtk::Button::builder()
                .label("Remove")
                .valign(gtk::Align::Center)
                .css_classes(["flat"])
                .build();
            let ui = ui.clone();
            let addr_copy = addr.clone();
            let row2 = row.clone();
            remove.connect_clicked(move |_| {
                if let Err(e) = ui.store.untrust_sender_images(&addr_copy) {
                    ui.toast(&e.to_string());
                    return;
                }
                row2.set_visible(false);
                ui.show_current();
                ui.toast("Removed from trusted image senders");
            });
            row.add_suffix(&remove);
            trusted_group.add(&row);
        }
    }
    page.add(&trusted_group);

    page.add(&accounts);

    dialog.add(&page);
    dialog.present(Some(&ui.window));
}

