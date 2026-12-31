//! Adding and removing mail accounts.

use crate::{goa, secrets, worker, Ui};
use adw::prelude::*;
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
    goa: bool,
}

fn is_local(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// Saves the account's settings. Connections are always encrypted, except to
/// a local bridge or test server on this computer.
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
        .and_then(|_| {
            if a.oauth {
                store.set_oauth(&a.name, true)
            } else if a.goa {
                store.set_goa_password(&a.name, true)
            } else {
                store.set_oauth(&a.name, false)
            }
        });
    if r.is_err() {
        let _ = store.remove_account(&a.name);
    }
    r
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderPreset {
    ICloud,
    Fastmail,
    Yahoo,
    ProtonBridge,
    Other,
}

impl ProviderPreset {
    fn title(self) -> &'static str {
        match self {
            Self::ICloud => "iCloud",
            Self::Fastmail => "Fastmail",
            Self::Yahoo => "Yahoo Mail",
            Self::ProtonBridge => "Proton Mail Bridge",
            Self::Other => "Other Account",
        }
    }

    fn password_label(self) -> &'static str {
        match self {
            Self::ICloud => "App-specific password",
            Self::Fastmail | Self::Yahoo => "App password",
            Self::ProtonBridge => "Bridge password",
            Self::Other => "Password",
        }
    }

    fn guidance(self) -> &'static str {
        match self {
            Self::ICloud => {
                "iCloud needs an app-specific password, created in your Apple Account settings under Sign-In and Security. You can also add iCloud under GNOME Settings → Online Accounts so Hato never stores the password."
            }
            Self::Fastmail => {
                "Fastmail needs an app password created under Settings → Privacy & Security → Integrations."
            }
            Self::Yahoo => {
                "Yahoo Mail needs an app password created under Yahoo Account Security → Generate app password."
            }
            Self::ProtonBridge => {
                "Uses your local Proton Mail Bridge on 127.0.0.1 (IMAP 1143, SMTP 1025). Paste the Bridge password shown in the Proton Mail Bridge app."
            }
            Self::Other => {
                "Some providers need an app password when two-step sign-in is on. You can also configure IMAP/SMTP in GNOME Settings → Online Accounts."
            }
        }
    }

    /// Pre-filled `(imap_host, imap_port, imap_starttls, smtp_host, smtp_port, smtp_tls)`.
    fn servers(self) -> Option<(&'static str, u16, bool, &'static str, u16, bool)> {
        match self {
            Self::ICloud => Some(("imap.mail.me.com", 993, false, "smtp.mail.me.com", 587, false)),
            Self::Fastmail => Some(("imap.fastmail.com", 993, false, "smtp.fastmail.com", 465, true)),
            Self::Yahoo => Some(("imap.mail.yahoo.com", 993, false, "smtp.mail.yahoo.com", 465, true)),
            Self::ProtonBridge => Some(("127.0.0.1", 1143, false, "127.0.0.1", 1025, false)),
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

fn open_gnome_online_accounts(toasts: &adw::ToastOverlay) {
    let started = std::process::Command::new("gnome-control-center")
        .arg("online-accounts")
        .spawn();
    if started.is_err() {
        toasts.add_toast(adw::Toast::new("GNOME Settings could not be opened from here"));
    }
}

fn goa_provider_appearance(a: &goa::OnlineAccount) -> (&'static str, &'static str, String) {
    let prov = a.provider.to_ascii_lowercase();
    let host = a.imap_host.to_ascii_lowercase();
    if prov.contains("google") || host.contains("gmail.com") || host.contains("googlemail.com") {
        ("G", "hato-prov-google", "Google".to_string())
    } else if prov.contains("microsoft")
        || prov.contains("exchange")
        || host.contains("office365.com")
        || host.contains("outlook.com")
    {
        ("M", "hato-prov-microsoft", if a.provider.is_empty() { "Microsoft".into() } else { a.provider.clone() })
    } else if prov.contains("icloud") || prov.contains("apple") || host.contains("mail.me.com") {
        ("I", "hato-prov-icloud", "iCloud".to_string())
    } else if prov.contains("fastmail") || host.contains("fastmail.com") {
        ("F", "hato-prov-fastmail", "Fastmail".to_string())
    } else if prov.contains("yahoo") || host.contains("yahoo.com") {
        ("Y", "hato-prov-yahoo", "Yahoo Mail".to_string())
    } else {
        (
            "A",
            "hato-prov-other",
            if a.provider.is_empty() { "Online Account".into() } else { a.provider.clone() },
        )
    }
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
        .content_height(660)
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
                goa: new.goa,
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
            let keep = ui.settings.borrow().keyring && !probe.goa;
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
                        None => goa::secret(&probe.host, &probe.username, probe.oauth)?,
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
                                if !new.goa {
                                    ui.passwords.borrow_mut().insert(name.clone(), secret);
                                }
                                dialog.close();
                                ui.rebuild_nav();
                                ui.toast(&if new.goa || kept || !keep {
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
                            goa: false,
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
                            goa: false,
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

    // ----- Page 1: GNOME Online Accounts first, then direct provider cards -----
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
                "Sign in once through GNOME Online Accounts so Hato never handles your passwords, or pick a provider directly below."
            } else {
                "Accounts you add appear together in All Inboxes, each with its own folder list."
            })
            .xalign(0.0)
            .wrap(true)
            .css_classes(["dim-label"])
            .build(),
    );
    content.append(&intro);

    // Always-visible "GNOME Online Accounts" section with Refresh and Open Settings.
    let goa_section = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .build();
    let goa_header = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .valign(gtk::Align::Center)
        .build();
    goa_header.append(
        &gtk::Label::builder()
            .label("GNOME Online Accounts")
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["heading"])
            .build(),
    );
    let goa_refresh = gtk::Button::builder()
        .icon_name("view-refresh-symbolic")
        .tooltip_text("Refresh accounts from GNOME Settings")
        .css_classes(["flat", "circular"])
        .build();
    let goa_open_settings = gtk::Button::builder()
        .label("Open Settings")
        .css_classes(["flat"])
        .build();
    {
        let toasts = toasts.clone();
        goa_open_settings.connect_clicked(move |_| open_gnome_online_accounts(&toasts));
    }
    goa_header.append(&goa_refresh);
    goa_header.append(&goa_open_settings);
    goa_section.append(&goa_header);

    let goa_cards = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .build();
    goa_section.append(&goa_cards);
    content.append(&goa_section);

    // "Or sign in directly" provider card list.
    let sign_in_section = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .build();
    let sign_in_heading = gtk::Label::builder()
        .label("Or sign in directly")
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
        let toasts = toasts.clone();
        add_provider_row(
            "G",
            "hato-prov-google",
            "Google / Gmail",
            Some("Opens Settings"),
            "Sign in through GNOME Online Accounts — no password in Hato",
            Box::new(move || open_gnome_online_accounts(&toasts)),
        );
    }
    {
        let toasts = toasts.clone();
        add_provider_row(
            "M",
            "hato-prov-microsoft",
            "Microsoft / Outlook",
            Some("Opens Settings"),
            "Outlook.com and Microsoft 365 via GNOME Online Accounts",
            Box::new(move || open_gnome_online_accounts(&toasts)),
        );
    }
    {
        let push = push_preset.clone();
        add_provider_row(
            "I",
            "hato-prov-icloud",
            "iCloud",
            None,
            "App-specific password, or add IMAP in GNOME Settings",
            Box::new(move || push(ProviderPreset::ICloud)),
        );
    }
    {
        let push = push_preset.clone();
        add_provider_row(
            "F",
            "hato-prov-fastmail",
            "Fastmail",
            None,
            "App password, or add IMAP in GNOME Settings",
            Box::new(move || push(ProviderPreset::Fastmail)),
        );
    }
    {
        let push = push_preset.clone();
        add_provider_row(
            "Y",
            "hato-prov-yahoo",
            "Yahoo Mail",
            None,
            "App password from Yahoo Account Security",
            Box::new(move || push(ProviderPreset::Yahoo)),
        );
    }
    {
        let push = push_preset.clone();
        add_provider_row(
            "P",
            "hato-prov-proton",
            "Proton Mail Bridge",
            None,
            "Local Bridge on 127.0.0.1 (IMAP 1143, SMTP 1025)",
            Box::new(move || push(ProviderPreset::ProtonBridge)),
        );
    }
    {
        let push = push_preset.clone();
        add_provider_row(
            "O",
            "hato-prov-other",
            "Other",
            None,
            "Any custom IMAP / SMTP server",
            Box::new(move || push(ProviderPreset::Other)),
        );
    }

    sign_in_section.append(&provider_list);
    content.append(&sign_in_section);

    // Privacy footer note matching Board 2.
    let privacy = gtk::Label::builder()
        .label("Accounts from GNOME Online Accounts keep passwords and tokens inside GNOME Settings, away from Hato. Direct sign-ins store passwords in your GNOME keyring, never in Hato's own files.")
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

    // Populate (and allow refreshing) GNOME Online Accounts asynchronously.
    let reload_goa: Rc<dyn Fn()> = {
        let ui = ui.clone();
        let goa_cards = goa_cards.clone();
        let toasts = toasts.clone();
        let finish = finish.clone();
        Rc::new(move || {
            let existing: Vec<String> = ui
                .store
                .accounts()
                .unwrap_or_default()
                .into_iter()
                .map(|a| a.username.to_lowercase())
                .collect();
            let goa_cards = goa_cards.clone();
            let toasts = toasts.clone();
            let finish = finish.clone();
            worker::run_plain(
                |_rt| goa::accounts(),
                move |found| {
                    while let Some(child) = goa_cards.first_child() {
                        goa_cards.remove(&child);
                    }
                    let accounts = found.unwrap_or_default();
                    if accounts.is_empty() {
                        let card = gtk::Box::builder()
                            .orientation(gtk::Orientation::Horizontal)
                            .spacing(12)
                            .valign(gtk::Align::Center)
                            .css_classes(["hato-goa-card"])
                            .build();
                        let labels = gtk::Box::builder()
                            .orientation(gtk::Orientation::Vertical)
                            .spacing(2)
                            .hexpand(true)
                            .build();
                        labels.append(
                            &gtk::Label::builder()
                                .label("Recommended — Keep passwords out of Hato")
                                .xalign(0.0)
                                .css_classes(["heading"])
                                .build(),
                        );
                        labels.append(
                            &gtk::Label::builder()
                                .label("Add Google, Microsoft, iCloud, or any IMAP account in GNOME Settings, then press Refresh to connect it in one click.")
                                .xalign(0.0)
                                .wrap(true)
                                .css_classes(["dim-label"])
                                .build(),
                        );
                        let btn = gtk::Button::builder()
                            .label("Open Settings")
                            .valign(gtk::Align::Center)
                            .css_classes(["suggested-action", "pill"])
                            .build();
                        let toasts = toasts.clone();
                        btn.connect_clicked(move |_| open_gnome_online_accounts(&toasts));
                        card.append(&labels);
                        card.append(&btn);
                        goa_cards.append(&card);
                        return;
                    }
                    for a in accounts {
                        let card = gtk::Box::builder()
                            .orientation(gtk::Orientation::Horizontal)
                            .spacing(12)
                            .valign(gtk::Align::Center)
                            .css_classes(["hato-goa-card"])
                            .build();
                        let (letter, color, title) = goa_provider_appearance(&a);
                        card.append(&provider_badge(letter, color));

                        let labels = gtk::Box::builder()
                            .orientation(gtk::Orientation::Vertical)
                            .spacing(1)
                            .hexpand(true)
                            .valign(gtk::Align::Center)
                            .build();
                        labels.append(
                            &gtk::Label::builder()
                                .label(&title)
                                .xalign(0.0)
                                .css_classes(["heading"])
                                .build(),
                        );
                        let subtitle = if a.oauth {
                            format!("{}  ·  OAuth2 via GNOME", a.email)
                        } else {
                            format!("{}  ·  IMAP via GNOME", a.email)
                        };
                        labels.append(
                            &gtk::Label::builder()
                                .label(&subtitle)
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
                                        oauth: a.oauth,
                                        goa: true,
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
        })
    };
    {
        let reload_goa = reload_goa.clone();
        goa_refresh.connect_clicked(move |_| reload_goa());
    }
    reload_goa();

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
            ProviderPreset::Fastmail.servers(),
            Some(("imap.fastmail.com", 993, false, "smtp.fastmail.com", 465, true))
        );
        assert_eq!(
            ProviderPreset::Yahoo.servers(),
            Some(("imap.mail.yahoo.com", 993, false, "smtp.mail.yahoo.com", 465, true))
        );
        assert_eq!(
            ProviderPreset::ProtonBridge.servers(),
            Some(("127.0.0.1", 1143, false, "127.0.0.1", 1025, false))
        );
        assert_eq!(ProviderPreset::Other.servers(), None);
    }
}

