//! Adding and removing mail accounts.

use crate::{goa, secrets, worker, Ui};
use adw::prelude::*;
use gtk::glib;
use hato_engine::{check_sign_in, Security, SmtpSecurity, Store};
use std::rc::Rc;

/// Everything needed to add one account.
#[derive(Debug, Clone)]
struct NewAccount {
    name: String,
    imap_host: String,
    imap_port: u16,
    imap_starttls: bool,
    username: String,
    smtp_host: String,
    smtp_port: u16,
    smtp_tls: bool,
    address: String,
    display_name: String,
    oauth: bool,
}

fn is_local(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// Saves the account's settings. Connections are always encrypted, except to
/// a test server on this computer.
fn save(store: &Store, a: &NewAccount) -> hato_engine::Result<hato_engine::Account> {
    let security = if is_local(&a.imap_host) {
        Security::PlainLocalOnly
    } else if a.imap_starttls {
        Security::StartTls
    } else {
        Security::Tls
    };
    let smtp_security = if is_local(&a.smtp_host) {
        SmtpSecurity::PlainLocalOnly
    } else if a.smtp_tls {
        SmtpSecurity::Tls
    } else {
        SmtpSecurity::StartTls
    };
    store.add_account(&a.name, &a.imap_host, a.imap_port, &a.username, security)?;
    let r = store
        .set_smtp(&a.name, &a.smtp_host, a.smtp_port, smtp_security, &a.address, &a.display_name)
        .and_then(|_| store.set_oauth(&a.name, a.oauth));
    if r.is_err() {
        let _ = store.remove_account(&a.name);
    }
    r
}

pub fn open_add(ui: &Rc<Ui>) {
    let Some(db) = ui.db.clone() else {
        ui.toast("Accounts cannot be added to the sample mail");
        return;
    };

    let toasts = adw::ToastOverlay::new();
    let dialog = adw::Dialog::builder()
        .title("Add Account")
        .content_width(520)
        .content_height(640)
        .build();

    // ----- accounts from GNOME Settings -----
    let online = adw::PreferencesGroup::builder()
        .title("From GNOME Settings")
        .description("Google accounts are signed in to under Online Accounts in GNOME Settings, then used here. Hato never sees that password.")
        .build();
    let open_settings = adw::ActionRow::builder()
        .title("Open Online Accounts")
        .subtitle("Add a Google account there, then come back")
        .activatable(true)
        .build();
    open_settings.add_suffix(&gtk::Image::from_icon_name("adw-external-link-symbolic"));
    {
        let toasts = toasts.clone();
        open_settings.connect_activated(move |_| {
            let started = std::process::Command::new("gnome-control-center")
                .arg("online-accounts")
                .spawn();
            if started.is_err() {
                toasts.add_toast(adw::Toast::new("GNOME Settings could not be opened from here"));
            }
        });
    }
    online.add(&open_settings);

    // ----- an account with a password -----
    let provider = adw::ComboRow::builder()
        .title("Provider")
        .model(&gtk::StringList::new(&["iCloud", "Other"]))
        .build();
    let display_name = adw::EntryRow::builder().title("Your name").build();
    let address = adw::EntryRow::builder()
        .title("Email address")
        .input_purpose(gtk::InputPurpose::Email)
        .build();
    let password = adw::PasswordEntryRow::builder().title("App-specific password").build();
    let basics = adw::PreferencesGroup::builder()
        .title("Mail Account")
        .description("iCloud needs an app-specific password, made in your Apple Account settings under Sign-In and Security.")
        .build();
    basics.add(&provider);
    basics.add(&display_name);
    basics.add(&address);
    basics.add(&password);

    let username = adw::EntryRow::builder().title("User name (if not the email address)").build();
    let imap_host = adw::EntryRow::builder().title("Incoming server (IMAP)").build();
    let imap_port = adw::SpinRow::with_range(1.0, 65535.0, 1.0);
    imap_port.set_title("Incoming port");
    imap_port.set_value(993.0);
    let imap_security = adw::ComboRow::builder()
        .title("Incoming encryption")
        .model(&gtk::StringList::new(&["TLS (usually port 993)", "STARTTLS (usually port 143)"]))
        .build();
    {
        let imap_port = imap_port.clone();
        imap_security.connect_selected_notify(move |row| {
            let port = imap_port.value() as u16;
            if row.selected() == 1 && port == 993 {
                imap_port.set_value(143.0);
            } else if row.selected() == 0 && port == 143 {
                imap_port.set_value(993.0);
            }
        });
    }
    let smtp_host = adw::EntryRow::builder().title("Outgoing server (SMTP)").build();
    let smtp_port = adw::SpinRow::with_range(1.0, 65535.0, 1.0);
    smtp_port.set_title("Outgoing port");
    smtp_port.set_value(587.0);
    let smtp_security = adw::ComboRow::builder()
        .title("Outgoing encryption")
        .model(&gtk::StringList::new(&["STARTTLS (usually port 587)", "TLS (usually port 465)"]))
        .build();
    let servers = adw::PreferencesGroup::builder()
        .title("Servers")
        .description("Connections are always encrypted.")
        .visible(false)
        .build();
    servers.add(&username);
    servers.add(&imap_host);
    servers.add(&imap_port);
    servers.add(&imap_security);
    servers.add(&smtp_host);
    servers.add(&smtp_port);
    servers.add(&smtp_security);
    {
        let (servers, password, basics) = (servers.clone(), password.clone(), basics.clone());
        provider.connect_selected_notify(move |p| {
            let icloud = p.selected() == 0;
            servers.set_visible(!icloud);
            password.set_title(if icloud { "App-specific password" } else { "Password" });
            basics.set_description(Some(if icloud {
                "iCloud needs an app-specific password, made in your Apple Account settings under Sign-In and Security."
            } else {
                "Some providers need an app password when two-step sign-in is on."
            }));
        });
    }

    let page = adw::PreferencesPage::new();
    page.add(&online);
    page.add(&basics);
    page.add(&servers);
    toasts.set_child(Some(&page));

    let cancel = gtk::Button::with_label("Cancel");
    let add = gtk::Button::builder().label("Add").css_classes(["suggested-action"]).build();
    let header = adw::HeaderBar::builder()
        .show_end_title_buttons(false)
        .show_start_title_buttons(false)
        .build();
    header.pack_start(&cancel);
    header.pack_end(&add);
    let view = adw::ToolbarView::builder().content(&toasts).build();
    view.add_top_bar(&header);
    dialog.set_child(Some(&view));
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| {
            dialog.close();
        });
    }

    // Checks the sign-in, and keeps the account only if it works.
    let checking = std::rc::Rc::new(std::cell::Cell::new(false));
    let finish: Rc<dyn Fn(NewAccount, Option<String>)> = {
        let ui = ui.clone();
        let dialog = dialog.clone();
        let toasts = toasts.clone();
        let add = add.clone();
        let checking = checking.clone();
        Rc::new(move |new: NewAccount, typed: Option<String>| {
            if checking.get() {
                return;
            }
            if ui.store.account(&new.name).ok().flatten().is_some() {
                toasts.add_toast(adw::Toast::new(&format!("{} has already been added", new.name)));
                return;
            }
            let security = if is_local(&new.imap_host) {
                Security::PlainLocalOnly
            } else if new.imap_starttls {
                Security::StartTls
            } else {
                Security::Tls
            };
            let smtp_security = if is_local(&new.smtp_host) {
                SmtpSecurity::PlainLocalOnly
            } else if new.smtp_tls {
                SmtpSecurity::Tls
            } else {
                SmtpSecurity::StartTls
            };
            let probe = hato_engine::Account {
                id: 0,
                name: new.name.clone(),
                host: new.imap_host.clone(),
                port: new.imap_port,
                username: new.username.clone(),
                security,
                smtp: Some(hato_engine::Smtp {
                    host: new.smtp_host.clone(),
                    port: new.smtp_port,
                    security: smtp_security,
                    from_addr: new.address.clone(),
                    from_name: new.display_name.clone(),
                }),
                oauth: new.oauth,
                signature: String::new(),
                save_sent: true,
            };
            checking.set(true);
            add.set_sensitive(false);
            add.set_label("Checking…");
            let keep = ui.settings.borrow().keyring && !probe.oauth;
            let (ui, dialog, toasts, add, checking) =
                (ui.clone(), dialog.clone(), toasts.clone(), add.clone(), checking.clone());
            let name = new.name.clone();
            worker::run(
                db.clone(),
                move |_store, rt| {
                    let secret = match typed {
                        Some(p) => p,
                        None => goa::token(&probe.host, &probe.username)?,
                    };
                    rt.block_on(check_sign_in(&probe, &secret)).map_err(|e| crate::plain(&e))?;
                    let kept = if keep { rt.block_on(secrets::save(&probe, &secret)).is_ok() } else { false };
                    Ok::<_, String>((secret, kept))
                },
                move |result| {
                    checking.set(false);
                    match result.and_then(|r| r) {
                        Ok((secret, kept)) => match save(&ui.store, &new) {
                            Ok(_) => {
                                if !new.oauth {
                                    ui.passwords.borrow_mut().insert(name.clone(), secret);
                                }
                                dialog.close();
                                ui.rebuild_nav();
                                ui.toast(&if new.oauth || kept || !keep {
                                    format!("{name} added")
                                } else {
                                    format!("{name} added. The password could not be saved in the keyring")
                                });
                                ui.sync();
                            }
                            Err(e) => {
                                add.set_sensitive(true);
                                add.set_label("Add");
                                let text = e.to_string();
                                toasts.add_toast(adw::Toast::new(&if text.contains("UNIQUE") {
                                    format!("{name} has already been added")
                                } else {
                                    text
                                }));
                            }
                        },
                        Err(why) => {
                            add.set_sensitive(true);
                            add.set_label("Add");
                            toasts.add_toast(adw::Toast::new(&why));
                        }
                    }
                },
            );
        })
    };

    {
        let finish = finish.clone();
        let toasts = toasts.clone();
        let imap_security = imap_security.clone();
        add.connect_clicked(move |_| {
            let mail = address.text().trim().to_string();
            let secret = password.text().to_string();
            if !mail.contains('@') || mail.contains(' ') {
                toasts.add_toast(adw::Toast::new("Enter your full email address"));
                return;
            }
            if secret.is_empty() {
                toasts.add_toast(adw::Toast::new("Enter the password"));
                return;
            }
            let new = if provider.selected() == 0 {
                NewAccount {
                    name: mail.clone(),
                    imap_host: "imap.mail.me.com".into(),
                    imap_port: 993,
                    imap_starttls: false,
                    username: mail.clone(),
                    smtp_host: "smtp.mail.me.com".into(),
                    smtp_port: 587,
                    smtp_tls: false,
                    address: mail,
                    display_name: display_name.text().trim().to_string(),
                    oauth: false,
                }
            } else {
                let (imap, smtp) = (imap_host.text().trim().to_string(), smtp_host.text().trim().to_string());
                if imap.is_empty() || smtp.is_empty() {
                    toasts.add_toast(adw::Toast::new("Enter the incoming and outgoing servers"));
                    return;
                }
                let user = username.text().trim().to_string();
                NewAccount {
                    name: mail.clone(),
                    imap_host: imap,
                    imap_port: imap_port.value() as u16,
                    imap_starttls: imap_security.selected() == 1,
                    username: if user.is_empty() { mail.clone() } else { user },
                    smtp_host: smtp,
                    smtp_port: smtp_port.value() as u16,
                    smtp_tls: smtp_security.selected() == 1,
                    address: mail,
                    display_name: display_name.text().trim().to_string(),
                    oauth: false,
                }
            };
            finish(new, Some(secret));
        });
    }

    // Fill in the GNOME Settings accounts once they have been looked up.
    {
        let existing: Vec<String> = ui
            .store
            .accounts()
            .unwrap_or_default()
            .into_iter()
            .map(|a| a.username.to_lowercase())
            .collect();
        worker::run_plain(
            |_rt| goa::accounts(),
            move |found| {
                for a in found.unwrap_or_default() {
                    let row = adw::ActionRow::builder()
                        .title(glib::markup_escape_text(&a.email))
                        .subtitle(glib::markup_escape_text(&a.provider))
                        .build();
                    if existing.contains(&a.imap_user.to_lowercase()) {
                        row.add_suffix(&gtk::Label::builder().label("Added").css_classes(["dim-label"]).build());
                    } else {
                        let button = gtk::Button::builder()
                            .label("Add")
                            .valign(gtk::Align::Center)
                            .tooltip_text(format!("Add {}", a.email))
                            .build();
                        let finish = finish.clone();
                        button.connect_clicked(move |_| {
                            let (imap_host, imap_port) = goa::host_and_port(
                                &a.imap_host,
                                if a.imap_starttls { 143 } else { 993 },
                            );
                            let (smtp_host, smtp_port) =
                                goa::host_and_port(&a.smtp_host, if a.smtp_tls { 465 } else { 587 });
                            finish(
                                NewAccount {
                                    name: a.email.clone(),
                                    imap_host,
                                    imap_port,
                                    imap_starttls: a.imap_starttls,
                                    username: a.imap_user.clone(),
                                    smtp_host,
                                    smtp_port,
                                    smtp_tls: a.smtp_tls,
                                    address: a.email.clone(),
                                    display_name: a.display_name.clone(),
                                    oauth: true,
                                },
                                None,
                            );
                        });
                        row.add_suffix(&button);
                    }
                    online.add(&row);
                }
            },
        );
    }

    dialog.present(Some(&ui.window));
}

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
            open_add(&ui);
        });
    }
    accounts.add(&add);
    page.add(&accounts);

    dialog.add(&page);
    dialog.present(Some(&ui.window));
}
