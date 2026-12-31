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
            .subtitle(glib::markup_escape_text(&if a.oauth {
                format!("{} · signed in through GNOME Settings", a.host)
            } else {
                a.host.clone()
            }))
            .build();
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
            let ask = adw::AlertDialog::builder()
                .heading(format!("Remove {}?", a.name))
                .body("Its mail is removed from this computer. Nothing is deleted from the mail server.")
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
                match ui.store.remove_account(&a.name) {
                    Ok(()) => {
                        ui.passwords.borrow_mut().remove(&a.name);
                        ui.unwatch(&a.name);
                        hato_engine::close_pooled_sessions(&a);
                        if !a.oauth {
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

    page.add(&accounts);

    dialog.add(&page);
    dialog.present(Some(&ui.window));
}

