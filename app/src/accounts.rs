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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderPreset {
    ICloud,
    Microsoft,
    Fastmail,
    Other,
}

impl ProviderPreset {
    fn title(self) -> &'static str {
        match self {
            Self::ICloud => "iCloud",
            Self::Microsoft => "Microsoft",
            Self::Fastmail => "Fastmail",
            Self::Other => "Other Account",
        }
    }

    fn password_label(self) -> &'static str {
        match self {
            Self::ICloud => "App-specific password",
            Self::Fastmail => "App password",
            Self::Microsoft | Self::Other => "Password",
        }
    }

    fn guidance(self) -> &'static str {
        match self {
            Self::ICloud => {
                "iCloud needs an app-specific password, created in your Apple Account settings under Sign-In and Security."
            }
            Self::Microsoft => {
                "Uses outlook.office365.com (IMAP) and smtp.office365.com (SMTP). Create an app password if two-step sign-in is on."
            }
            Self::Fastmail => {
                "Fastmail needs an app password created under Settings → Privacy & Security → Integrations."
            }
            Self::Other => "Some providers need an app password when two-step sign-in is on.",
        }
    }

    /// Pre-filled `(imap_host, imap_port, imap_starttls, smtp_host, smtp_port, smtp_tls)`.
    fn servers(self) -> Option<(&'static str, u16, bool, &'static str, u16, bool)> {
        match self {
            Self::ICloud => Some(("imap.mail.me.com", 993, false, "smtp.mail.me.com", 587, false)),
            Self::Microsoft => Some(("outlook.office365.com", 993, false, "smtp.office365.com", 587, false)),
            Self::Fastmail => Some(("imap.fastmail.com", 993, false, "smtp.fastmail.com", 465, true)),
            Self::Other => None,
        }
    }
}

fn provider_badge(letter: &str, color_class: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(letter)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .css_classes(["hato-provider-badge", color_class])
        .build()
}

pub fn open_add(ui: &Rc<Ui>) {
    let Some(db) = ui.db.clone() else {
        ui.toast("Accounts cannot be added to the sample mail");
        return;
    };

    let toasts = adw::ToastOverlay::new();
    let nav = adw::NavigationView::new();
    toasts.set_child(Some(&nav));

    let dialog = adw::Dialog::builder()
        .title("Add an Account")
        .content_width(520)
        .content_height(640)
        .child(&toasts)
        .build();
    dialog.add_css_class("hato");

    // Shared sign-in verification and account persistence closure.
    type FinishAccountFn = Rc<dyn Fn(NewAccount, Option<String>, Option<gtk::Button>)>;
    let checking = Rc::new(std::cell::Cell::new(false));
    let active_submit: Rc<std::cell::RefCell<Option<(gtk::Button, String)>>> =
        Rc::new(std::cell::RefCell::new(None));
    let finish: FinishAccountFn = {
        let ui = ui.clone();
        let dialog = dialog.clone();
        let toasts = toasts.clone();
        let checking = checking.clone();
        let active_submit = active_submit.clone();
        Rc::new(move |new: NewAccount, typed: Option<String>, button: Option<gtk::Button>| {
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
            if let Some(btn) = button {
                let prev = btn.label().map(|s| s.to_string()).unwrap_or_else(|| "Add".into());
                btn.set_sensitive(false);
                btn.set_label("Checking…");
                *active_submit.borrow_mut() = Some((btn, prev));
            }
            let keep = ui.settings.borrow().keyring && !probe.oauth;
            let (ui, dialog, toasts, checking, active_submit) = (
                ui.clone(),
                dialog.clone(),
                toasts.clone(),
                checking.clone(),
                active_submit.clone(),
            );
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
                    let restore_btn = || {
                        if let Some((btn, prev)) = active_submit.borrow_mut().take() {
                            btn.set_sensitive(true);
                            btn.set_label(&prev);
                        }
                    };
                    match result.and_then(|r| r) {
                        Ok((secret, kept)) => match save(&ui.store, &new) {
                            Ok(_) => {
                                active_submit.borrow_mut().take();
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
                                restore_btn();
                                let text = e.to_string();
                                toasts.add_toast(adw::Toast::new(&if text.contains("UNIQUE") {
                                    format!("{name} has already been added")
                                } else {
                                    text
                                }));
                            }
                        },
                        Err(why) => {
                            restore_btn();
                            toasts.add_toast(adw::Toast::new(&why));
                        }
                    }
                },
            );
        })
    };

    // Builds and pushes Page 2 for a chosen password-based provider preset.
    let push_preset = {
        let nav = nav.clone();
        let finish = finish.clone();
        let toasts = toasts.clone();
        move |preset: ProviderPreset| {
            let display_name = adw::EntryRow::builder().title("Your name").build();
            let address = adw::EntryRow::builder()
                .title("Email address")
                .input_purpose(gtk::InputPurpose::Email)
                .build();
            let password = adw::PasswordEntryRow::builder()
                .title(preset.password_label())
                .build();
            let basics = adw::PreferencesGroup::builder()
                .title(preset.title())
                .description(preset.guidance())
                .build();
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
            {
                let smtp_port = smtp_port.clone();
                smtp_security.connect_selected_notify(move |row| {
                    let port = smtp_port.value() as u16;
                    if row.selected() == 1 && port == 587 {
                        smtp_port.set_value(465.0);
                    } else if row.selected() == 0 && port == 465 {
                        smtp_port.set_value(587.0);
                    }
                });
            }
            let servers = adw::PreferencesGroup::builder()
                .title("Servers")
                .description("Connections are always encrypted.")
                .visible(preset.servers().is_none())
                .build();
            servers.add(&username);
            servers.add(&imap_host);
            servers.add(&imap_port);
            servers.add(&imap_security);
            servers.add(&smtp_host);
            servers.add(&smtp_port);
            servers.add(&smtp_security);

            let page = adw::PreferencesPage::new();
            page.add(&basics);
            page.add(&servers);

            let add = gtk::Button::builder()
                .label("Add")
                .css_classes(["suggested-action", "pill"])
                .build();
            let header = adw::HeaderBar::new();
            header.pack_end(&add);
            let view = adw::ToolbarView::builder().content(&page).build();
            view.add_top_bar(&header);

            let submit = {
                let finish = finish.clone();
                let toasts = toasts.clone();
                let add = add.clone();
                let display_name = display_name.clone();
                let address = address.clone();
                let password = password.clone();
                let username = username.clone();
                let imap_host = imap_host.clone();
                let imap_port = imap_port.clone();
                let imap_security = imap_security.clone();
                let smtp_host = smtp_host.clone();
                let smtp_port = smtp_port.clone();
                let smtp_security = smtp_security.clone();
                Rc::new(move || {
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
                    let new = if let Some((ih, ip, is_st, sh, sp, s_tls)) = preset.servers() {
                        NewAccount {
                            name: mail.clone(),
                            imap_host: ih.into(),
                            imap_port: ip,
                            imap_starttls: is_st,
                            username: mail.clone(),
                            smtp_host: sh.into(),
                            smtp_port: sp,
                            smtp_tls: s_tls,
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
                    finish(new, Some(secret), Some(add.clone()));
                })
            };
            {
                let submit = submit.clone();
                add.connect_clicked(move |_| submit());
            }
            {
                let submit = submit.clone();
                password.connect_entry_activated(move |_| submit());
            }

            let nav_page = adw::NavigationPage::builder()
                .title(preset.title())
                .child(&view)
                .build();
            nav.push(&nav_page);
            address.grab_focus();
        }
    };

    // ----- Page 1: Provider cards (Board 2) -----
    let first_time = ui.store.accounts().map(|a| a.is_empty()).unwrap_or(false);
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .margin_top(20)
        .margin_bottom(24)
        .margin_start(20)
        .margin_end(20)
        .build();

    let intro = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .build();
    intro.append(
        &gtk::Label::builder()
            .label(if first_time { "Welcome to Hato" } else { "Add an Account" })
            .xalign(0.0)
            .css_classes(["title-1"])
            .build(),
    );
    intro.append(
        &gtk::Label::builder()
            .label(if first_time {
                "Add one account to start. You can add more later, and they all show up together in All Inboxes."
            } else {
                "Accounts you add appear together in All Inboxes, each with its own folder list."
            })
            .xalign(0.0)
            .wrap(true)
            .css_classes(["dim-label"])
            .build(),
    );
    content.append(&intro);

    // Dynamic "Found in GNOME Settings" section, populated asynchronously.
    let goa_section = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .visible(false)
        .build();
    goa_section.append(
        &gtk::Label::builder()
            .label("Found in GNOME Settings")
            .xalign(0.0)
            .css_classes(["heading"])
            .build(),
    );
    let goa_cards = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .build();
    goa_section.append(&goa_cards);
    content.append(&goa_section);

    // "Or sign in" provider card list.
    let sign_in_section = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .build();
    let sign_in_heading = gtk::Label::builder()
        .label("Sign in with a provider")
        .xalign(0.0)
        .css_classes(["heading"])
        .build();
    sign_in_section.append(&sign_in_heading);

    let provider_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();

    let add_provider_row = |letter: &str,
                            color_class: &str,
                            title: &str,
                            badge_tag: Option<&str>,
                            subtitle: &str,
                            on_click: Box<dyn Fn()>| {
        let row = adw::ActionRow::builder()
            .title(title)
            .subtitle(subtitle)
            .activatable(true)
            .build();
        if let Some(tag) = badge_tag {
            row.add_suffix(
                &gtk::Label::builder()
                    .label(tag)
                    .valign(gtk::Align::Center)
                    .css_classes(["hato-provider-tag"])
                    .build(),
            );
        }
        row.add_prefix(&provider_badge(letter, color_class));
        row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        row.connect_activated(move |_| on_click());
        provider_list.append(&row);
    };

    {
        let push = push_preset.clone();
        add_provider_row(
            "I",
            "hato-prov-icloud",
            "iCloud",
            None,
            "Uses an app-specific password from your Apple Account",
            Box::new(move || push(ProviderPreset::ICloud)),
        );
    }
    {
        let toasts = toasts.clone();
        add_provider_row(
            "G",
            "hato-prov-google",
            "Google",
            Some("Opens Settings"),
            "Add a Google account in GNOME Settings, then use it here",
            Box::new(move || {
                let started = std::process::Command::new("gnome-control-center")
                    .arg("online-accounts")
                    .spawn();
                if started.is_err() {
                    toasts.add_toast(adw::Toast::new("GNOME Settings could not be opened from here"));
                }
            }),
        );
    }
    {
        let push = push_preset.clone();
        add_provider_row(
            "M",
            "hato-prov-microsoft",
            "Microsoft",
            None,
            "Outlook.com and Microsoft 365",
            Box::new(move || push(ProviderPreset::Microsoft)),
        );
    }
    {
        let push = push_preset.clone();
        add_provider_row(
            "F",
            "hato-prov-fastmail",
            "Fastmail",
            None,
            "Uses an app password",
            Box::new(move || push(ProviderPreset::Fastmail)),
        );
    }
    {
        let push = push_preset.clone();
        add_provider_row(
            "O",
            "hato-prov-other",
            "Other",
            None,
            "Any IMAP server",
            Box::new(move || push(ProviderPreset::Other)),
        );
    }

    sign_in_section.append(&provider_list);
    content.append(&sign_in_section);

    // Privacy footer note matching Board 2.
    let privacy = gtk::Label::builder()
        .label("Passwords are kept in your GNOME keyring, never in the app's own files. Google accounts sign in through GNOME Settings, so Hato never sees your Google password.")
        .xalign(0.0)
        .wrap(true)
        .css_classes(["hato-privacy-note"])
        .build();
    content.append(&privacy);

    let clamp = adw::Clamp::builder().maximum_size(480).child(&content).build();
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&clamp)
        .build();
    let root_header = adw::HeaderBar::new();
    let root_view = adw::ToolbarView::builder().content(&scroll).build();
    root_view.add_top_bar(&root_header);
    let root_page = adw::NavigationPage::builder()
        .title("Add an Account")
        .child(&root_view)
        .build();
    nav.add(&root_page);

    // Fill in any GNOME Online Accounts asynchronously.
    {
        let existing: Vec<String> = ui
            .store
            .accounts()
            .unwrap_or_default()
            .into_iter()
            .map(|a| a.username.to_lowercase())
            .collect();
        let goa_section = goa_section.clone();
        let goa_cards = goa_cards.clone();
        let sign_in_heading = sign_in_heading.clone();
        let finish = finish.clone();
        worker::run_plain(
            |_rt| goa::accounts(),
            move |found| {
                let accounts = found.unwrap_or_default();
                if accounts.is_empty() {
                    return;
                }
                goa_section.set_visible(true);
                sign_in_heading.set_label("Or sign in");
                for a in accounts {
                    let card = gtk::Box::builder()
                        .orientation(gtk::Orientation::Horizontal)
                        .spacing(12)
                        .valign(gtk::Align::Center)
                        .css_classes(["hato-goa-card"])
                        .build();
                    let lower_prov = a.provider.to_ascii_lowercase();
                    let (letter, color) = if lower_prov.contains("google") {
                        ("G", "hato-prov-google")
                    } else if lower_prov.contains("microsoft") || lower_prov.contains("exchange") {
                        ("M", "hato-prov-microsoft")
                    } else {
                        ("A", "hato-prov-other")
                    };
                    card.append(&provider_badge(letter, color));

                    let labels = gtk::Box::builder()
                        .orientation(gtk::Orientation::Vertical)
                        .spacing(1)
                        .hexpand(true)
                        .valign(gtk::Align::Center)
                        .build();
                    labels.append(
                        &gtk::Label::builder()
                            .label(&a.provider)
                            .xalign(0.0)
                            .css_classes(["heading"])
                            .build(),
                    );
                    labels.append(
                        &gtk::Label::builder()
                            .label(&a.email)
                            .xalign(0.0)
                            .ellipsize(gtk::pango::EllipsizeMode::End)
                            .css_classes(["dim-label"])
                            .build(),
                    );
                    card.append(&labels);

                    if existing.contains(&a.imap_user.to_lowercase()) {
                        card.append(
                            &gtk::Label::builder()
                                .label("Added")
                                .valign(gtk::Align::Center)
                                .css_classes(["dim-label"])
                                .build(),
                        );
                    } else {
                        let use_btn = gtk::Button::builder()
                            .label("Use")
                            .valign(gtk::Align::Center)
                            .tooltip_text(format!("Use {}", a.email))
                            .css_classes(["suggested-action", "pill"])
                            .build();
                        let finish = finish.clone();
                        let btn_clone = use_btn.clone();
                        use_btn.connect_clicked(move |_| {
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
                                Some(btn_clone.clone()),
                            );
                        });
                        card.append(&use_btn);
                    }
                    goa_cards.append(&card);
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

#[cfg(test)]
mod tests {
    use super::ProviderPreset;

    #[test]
    fn provider_presets_fill_expected_encrypted_servers() {
        assert_eq!(
            ProviderPreset::ICloud.servers(),
            Some(("imap.mail.me.com", 993, false, "smtp.mail.me.com", 587, false))
        );
        assert_eq!(
            ProviderPreset::Microsoft.servers(),
            Some(("outlook.office365.com", 993, false, "smtp.office365.com", 587, false))
        );
        assert_eq!(
            ProviderPreset::Fastmail.servers(),
            Some(("imap.fastmail.com", 993, false, "smtp.fastmail.com", 465, true))
        );
        assert_eq!(ProviderPreset::Other.servers(), None);
    }
}

