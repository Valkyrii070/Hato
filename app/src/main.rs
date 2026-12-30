//! Hato: mail for GNOME.
//!
//! The window shows what the engine has in its local store. Marking read,
//! flagging, archiving and deleting are done locally at once and queued for
//! the server; the next sync carries them out.
//!
//!   hato            opens your mail (the store the engine keeps)
//!   hato --demo     opens made-up sample mail, with no account needed

mod compose;
mod worker;

use adw::prelude::*;
use gtk::{gdk, glib, pango};
use hato_engine::{sync_inbox, Account, Action, MessageSummary, Store};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

const APP_ID: &str = "io.github.valkyrii070.Hato";

/// What the message list is showing.
#[derive(Clone, PartialEq)]
enum View {
    AllInboxes,
    Unread,
    Flagged,
    Account(String),
}

struct Ui {
    store: Store,
    /// Where the mail store is on disk. `None` for the sample mail.
    db: Option<PathBuf>,
    /// Passwords typed this session, by account name. Never written to disk.
    passwords: RefCell<HashMap<String, String>>,
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    sync_button: gtk::Button,
    view: RefCell<View>,
    search: RefCell<String>,
    messages: RefCell<Vec<MessageSummary>>,
    current: RefCell<Option<MessageSummary>>,
    /// Set while the list is being rebuilt, so selection signals are ignored.
    busy: Cell<bool>,

    nav: gtk::ListBox,
    nav_views: RefCell<Vec<Option<View>>>,
    nav_counts: RefCell<Vec<(View, gtk::Label)>>,
    list: gtk::ListBox,
    list_title: adw::WindowTitle,
    split: adw::NavigationSplitView,
    stack: gtk::Stack,
    subject: gtk::Label,
    avatar: adw::Avatar,
    from: gtk::Label,
    meta: gtk::Label,
    body: gtk::Label,
    flag_button: gtk::Button,
    actions: gtk::Box,
}

/// A short, plain explanation of an engine error for a toast.
pub(crate) fn plain(e: &hato_engine::Error) -> String {
    use hato_engine::Error;
    match e {
        Error::SignIn(_) => "The user name or password was not accepted".into(),
        Error::Connect(_) => "Could not reach the mail server".into(),
        Error::Send(_) => "The mail server did not accept the message".into(),
        other => other.to_string(),
    }
}

fn db_path() -> PathBuf {
    if let Ok(p) = std::env::var("HATO_DB") {
        return PathBuf::from(p);
    }
    glib::user_data_dir().join("hato").join("hato.db")
}

fn clock(ts: i64, now: &glib::DateTime) -> String {
    let Ok(t) = glib::DateTime::from_unix_local(ts) else { return String::new() };
    let same_day = t.year() == now.year() && t.day_of_year() == now.day_of_year();
    let days = now.difference(&t).as_days();
    let fmt = if same_day {
        "%H:%M"
    } else if (0..6).contains(&days) {
        "%a"
    } else {
        "%b %-e"
    };
    t.format(fmt).map(|s| s.to_string()).unwrap_or_default()
}

fn long_date(ts: i64) -> String {
    glib::DateTime::from_unix_local(ts)
        .and_then(|t| t.format("%A, %B %-e, %Y at %H:%M"))
        .map(|s| s.to_string())
        .unwrap_or_default()
}

fn who(m: &MessageSummary) -> &str {
    if m.from_name.is_empty() {
        &m.from_addr
    } else {
        &m.from_name
    }
}

impl Ui {
    fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    /// Calls `then` with the account's password, asking for it the first
    /// time. It is kept in memory until Hato closes and never written down.
    fn with_password(self: &Rc<Self>, account: &Account, then: impl FnOnce(String) + 'static) {
        if let Some(p) = self.passwords.borrow().get(&account.name).cloned() {
            then(p);
            return;
        }
        let entry = gtk::PasswordEntry::builder()
            .show_peek_icon(true)
            .activates_default(true)
            .build();
        entry.update_property(&[gtk::accessible::Property::Label("Password")]);
        let dialog = adw::AlertDialog::builder()
            .heading(format!("Password for {}", account.name))
            .body(format!(
                "Signing in as {} on {}. Hato keeps the password until you close it, and never writes it to disk.",
                account.username, account.host
            ))
            .extra_child(&entry)
            .default_response("connect")
            .close_response("cancel")
            .build();
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("connect", "Sign In");
        dialog.set_response_appearance("connect", adw::ResponseAppearance::Suggested);
        // Sign In is available once something has been typed.
        dialog.set_response_enabled("connect", false);
        {
            let dialog = dialog.clone();
            entry.connect_changed(move |e| {
                dialog.set_response_enabled("connect", !e.text().is_empty());
            });
        }
        dialog.set_focus(Some(&entry));
        let ui = self.clone();
        let name = account.name.clone();
        let then = RefCell::new(Some(then));
        dialog.connect_response(None, move |_, response| {
            if response != "connect" {
                return;
            }
            let password = entry.text().to_string();
            if password.is_empty() {
                return;
            }
            ui.passwords.borrow_mut().insert(name.clone(), password.clone());
            if let Some(then) = then.borrow_mut().take() {
                then(password);
            }
        });
        dialog.present(Some(&self.window));
    }

    /// Asks for the passwords of `accounts` one at a time, then calls `then`.
    fn with_passwords(
        self: &Rc<Self>,
        mut accounts: Vec<Account>,
        mut have: Vec<(Account, String)>,
        then: Box<dyn FnOnce(Vec<(Account, String)>)>,
    ) {
        if accounts.is_empty() {
            then(have);
            return;
        }
        let account = accounts.remove(0);
        let ui = self.clone();
        let this = account.clone();
        self.with_password(&account, move |password| {
            have.push((this, password));
            ui.with_passwords(accounts, have, then);
        });
    }

    /// Syncs the accounts in view with their servers. Queued actions go out first.
    fn sync(self: &Rc<Self>) {
        let Some(db) = self.db.clone() else {
            self.toast("Sample mail cannot be synced");
            return;
        };
        let mut accounts = self.store.accounts().unwrap_or_default();
        if let View::Account(name) = &*self.view.borrow() {
            accounts.retain(|a| &a.name == name);
        }
        if accounts.is_empty() {
            self.toast("There are no accounts to sync yet");
            return;
        }
        let ui = self.clone();
        self.with_passwords(
            accounts,
            Vec::new(),
            Box::new(move |signed_in| {
                ui.sync_button.set_sensitive(false);
                ui.list_title.set_subtitle("Checking for mail…");
                let ui2 = ui.clone();
                worker::run(
                    db,
                    move |store, rt| {
                        signed_in
                            .into_iter()
                            .map(|(account, password)| {
                                let r = rt
                                    .block_on(sync_inbox(store, &account, &password))
                                    .map_err(|e| (matches!(e, hato_engine::Error::SignIn(_)), plain(&e)));
                                (account.name, r)
                            })
                            .collect::<Vec<_>>()
                    },
                    move |results| {
                        ui2.sync_button.set_sensitive(true);
                        let mut new = 0;
                        let mut undone = 0;
                        let mut problems: Vec<String> = Vec::new();
                        match results {
                            Ok(results) => {
                                for (name, r) in results {
                                    match r {
                                        Ok(r) => {
                                            new += r.added;
                                            undone += r.actions_failed;
                                        }
                                        Err((sign_in, why)) => {
                                            if sign_in {
                                                // Ask again next time instead of repeating a wrong password.
                                                ui2.passwords.borrow_mut().remove(&name);
                                            }
                                            problems.push(format!("{name}: {why}"));
                                        }
                                    }
                                }
                            }
                            Err(why) => problems.push(why),
                        }
                        ui2.refresh();
                        if let Some(p) = problems.first() {
                            ui2.toast(p);
                        } else if undone > 0 {
                            ui2.toast(&format!("{undone} changes were refused by the server and undone"));
                        } else if new == 1 {
                            ui2.toast("1 new message");
                        } else if new > 1 {
                            ui2.toast(&format!("{new} new messages"));
                        } else {
                            ui2.toast("Up to date");
                        }
                    },
                );
            }),
        );
    }

    fn reply(self: &Rc<Self>) {
        let Some(m) = self.current.borrow().clone() else { return };
        let text = self
            .store
            .account(&m.account)
            .ok()
            .flatten()
            .and_then(|a| self.store.body(&a, m.uid).ok().flatten())
            .map(|b| b.text)
            .unwrap_or_default();
        compose::open(self, Some((m, text)));
    }

    fn now(&self) -> glib::DateTime {
        glib::DateTime::now_local().expect("the system clock is readable")
    }

    fn load(&self) -> Vec<MessageSummary> {
        let search = self.search.borrow().clone();
        let all = if search.trim().is_empty() {
            self.store.all_inboxes(500)
        } else {
            self.store.search(&search, 200)
        }
        .unwrap_or_default();
        let view = self.view.borrow().clone();
        all.into_iter()
            .filter(|m| match &view {
                View::AllInboxes => true,
                View::Unread => !m.seen,
                View::Flagged => m.flagged,
                View::Account(name) => &m.account == name,
            })
            .collect()
    }

    fn row(&self, m: &MessageSummary, now: &glib::DateTime) -> gtk::Box {
        let dot = gtk::Box::builder()
            .valign(gtk::Align::Start)
            .margin_top(6)
            .css_classes(["hato-dot"])
            .build();
        dot.set_opacity(if m.seen { 0.0 } else { 1.0 });

        let sender = gtk::Label::builder()
            .label(who(m))
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(if m.seen { vec!["hato-sender", "read"] } else { vec!["hato-sender"] })
            .build();
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        top.append(&sender);
        if m.flagged {
            let star = gtk::Image::from_icon_name("starred-symbolic");
            star.add_css_class("hato-star");
            star.set_tooltip_text(Some("Flagged"));
            top.append(&star);
        }
        top.append(&gtk::Label::builder().label(clock(m.date, now)).css_classes(["hato-time"]).build());

        let subject = gtk::Label::builder()
            .label(&m.subject)
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        let preview = gtk::Label::builder()
            .label(&m.preview)
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .lines(2)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["hato-dim"])
            .build();

        let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        text.append(&top);
        text.append(&subject);
        text.append(&preview);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(&dot);
        row.append(&text);
        row
    }

    /// Rebuilds the list and the counts from the store. Keeps the open
    /// message selected when it is still in the list.
    fn refresh(&self) {
        self.busy.set(true);
        let messages = self.load();
        self.list.remove_all();
        let now = self.now();
        for m in &messages {
            self.list.append(&self.row(m, &now));
        }
        let keep = self.current.borrow().as_ref().and_then(|c| {
            messages.iter().position(|m| m.uid == c.uid && m.account == c.account)
        });
        *self.messages.borrow_mut() = messages;
        match keep {
            Some(i) => self.list.select_row(self.list.row_at_index(i as i32).as_ref()),
            None => {
                *self.current.borrow_mut() = None;
                self.show_current();
            }
        }
        self.busy.set(false);
        self.update_titles();
    }

    fn update_titles(&self) {
        let unread_total = self.store.unread_total().unwrap_or(0);
        let all = self.store.all_inboxes(5000).unwrap_or_default();
        for (view, label) in self.nav_counts.borrow().iter() {
            let n = match view {
                View::AllInboxes | View::Unread => unread_total as usize,
                View::Flagged => all.iter().filter(|m| m.flagged).count(),
                View::Account(name) => all.iter().filter(|m| &m.account == name && !m.seen).count(),
            };
            label.set_label(&if n > 0 { n.to_string() } else { String::new() });
        }
        let title = match &*self.view.borrow() {
            View::AllInboxes => "All Inboxes".to_string(),
            View::Unread => "Unread".to_string(),
            View::Flagged => "Flagged".to_string(),
            View::Account(name) => name.clone(),
        };
        let shown = self.messages.borrow().len();
        let unread_shown = self.messages.borrow().iter().filter(|m| !m.seen).count();
        let sub = if !self.search.borrow().trim().is_empty() {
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

    /// Fills the reading pane from `current`.
    fn show_current(&self) {
        let current = self.current.borrow().clone();
        self.actions.set_sensitive(current.is_some());
        let Some(m) = current else {
            self.stack.set_visible_child_name("empty");
            return;
        };
        self.subject.set_label(&m.subject);
        self.avatar.set_text(Some(who(&m)));
        self.from.set_label(who(&m));
        self.meta.set_label(&format!("{}  ·  {}", m.from_addr, long_date(m.date)));
        let text = self
            .store
            .account(&m.account)
            .ok()
            .flatten()
            .and_then(|a| self.store.body(&a, m.uid).ok().flatten())
            .map(|b| b.text)
            .unwrap_or_else(|| "This message has not been downloaded yet.".to_string());
        self.body.set_label(text.trim_end());
        self.set_flag_icon(m.flagged);
        self.stack.set_visible_child_name("message");
    }

    fn set_flag_icon(&self, flagged: bool) {
        self.flag_button
            .set_icon_name(if flagged { "starred-symbolic" } else { "non-starred-symbolic" });
        self.flag_button
            .set_tooltip_text(Some(if flagged { "Remove Flag" } else { "Flag" }));
    }

    /// Does an action on the open message: locally now, on the server at the next sync.
    fn act(&self, make: impl Fn(&MessageSummary) -> Action) {
        let Some(m) = self.current.borrow().clone() else { return };
        let Ok(Some(account)) = self.store.account(&m.account) else { return };
        if let Err(e) = self.store.queue(&account, make(&m)) {
            eprintln!("hato: {e}");
        }
    }

    fn open(ui: &Rc<Ui>, index: usize) {
        let Some(m) = ui.messages.borrow().get(index).cloned() else { return };
        let was_unread = !m.seen;
        *ui.current.borrow_mut() = Some(m);
        ui.show_current();
        ui.split.set_show_content(true);
        if was_unread {
            ui.act(|m| Action::SetSeen { uid: m.uid, seen: true });
            if let Some(c) = ui.current.borrow_mut().as_mut() {
                c.seen = true;
            }
            // Rebuild the list once GTK has finished handling the click:
            // removing the clicked row from inside its own signal is unsafe.
            let ui = ui.clone();
            glib::idle_add_local_once(move || ui.refresh());
        }
    }

    /// Archives or deletes the open message, then opens the next one.
    fn remove_current(&self, archive: bool) {
        let index = self.list.selected_row().map(|r| r.index()).unwrap_or(0);
        self.act(|m| {
            if archive {
                Action::Archive { uid: m.uid }
            } else {
                Action::Delete { uid: m.uid }
            }
        });
        *self.current.borrow_mut() = None;
        self.refresh();
        let count = self.messages.borrow().len() as i32;
        if count > 0 {
            let next = index.min(count - 1);
            self.list.select_row(self.list.row_at_index(next).as_ref());
        } else {
            self.split.set_show_content(false);
        }
    }

    fn toggle_flag(&self) {
        let Some(flagged) = self.current.borrow().as_ref().map(|m| m.flagged) else { return };
        self.act(|m| Action::SetFlagged { uid: m.uid, flagged: !flagged });
        if let Some(c) = self.current.borrow_mut().as_mut() {
            c.flagged = !flagged;
        }
        self.set_flag_icon(!flagged);
        self.refresh();
    }
}

fn nav_row(icon: &str, name: &str) -> (gtk::Box, gtk::Label) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.append(&gtk::Image::from_icon_name(icon));
    row.append(&gtk::Label::builder().label(name).xalign(0.0).hexpand(true).build());
    let count = gtk::Label::builder().css_classes(["hato-count", "numeric"]).build();
    row.append(&count);
    (row, count)
}

fn icon_button(icon: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::from_icon_name(icon);
    b.set_tooltip_text(Some(tip));
    b
}

fn build(app: &adw::Application, demo: bool, open_first: bool) {
    let (store, db) = if demo {
        let s = Store::open_in_memory().expect("an in-memory store opens");
        let now = glib::DateTime::now_local().map(|t| t.to_unix()).unwrap_or(0);
        s.fill_with_demo_mail(now).expect("sample mail loads");
        (s, None)
    } else {
        let path = db_path();
        match Store::open(&path) {
            Ok(s) => (s, Some(path)),
            Err(e) => {
                eprintln!("hato: could not open the mail store: {e}");
                return;
            }
        }
    };
    let accounts = store.accounts().unwrap_or_default();

    // ----- sidebar -----
    let brand = gtk::Label::builder().label("Hato").css_classes(["hato-brand"]).build();
    let side_header = adw::HeaderBar::builder()
        .show_title(false)
        .show_end_title_buttons(false)
        .show_start_title_buttons(false)
        .build();
    side_header.pack_start(&brand);
    let menu = icon_button("open-menu-symbolic", "Main Menu");
    menu.set_sensitive(false);
    side_header.pack_end(&menu);

    let new_inner = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    new_inner.append(&gtk::Image::from_icon_name("document-edit-symbolic"));
    new_inner.append(&gtk::Label::new(Some("New Message")));
    let new_message = gtk::Button::builder()
        .child(&new_inner)
        .css_classes(["hato-new", "flat"])
        .margin_start(10)
        .margin_end(10)
        .margin_top(2)
        .margin_bottom(8)
        .build();

    let nav = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .css_classes(["hato-nav"])
        .build();
    let mut nav_views: Vec<Option<View>> = Vec::new();
    let mut nav_counts: Vec<(View, gtk::Label)> = Vec::new();
    let mut add_nav = |icon: &str, name: &str, view: View| {
        let (row, count) = nav_row(icon, name);
        nav.append(&row);
        nav_views.push(Some(view.clone()));
        nav_counts.push((view, count));
    };
    add_nav("mail-read-symbolic", "All Inboxes", View::AllInboxes);
    add_nav("mail-unread-symbolic", "Unread", View::Unread);
    add_nav("starred-symbolic", "Flagged", View::Flagged);
    if !accounts.is_empty() {
        let head = gtk::Label::builder().label("Accounts").xalign(0.0).css_classes(["hato-section"]).build();
        let row = gtk::ListBoxRow::builder().child(&head).selectable(false).activatable(false).build();
        nav.append(&row);
        nav_views.push(None);
    }
    for a in &accounts {
        let (row, count) = nav_row("avatar-default-symbolic", &a.name);
        nav.append(&row);
        nav_views.push(Some(View::Account(a.name.clone())));
        nav_counts.push((View::Account(a.name.clone()), count));
    }

    let side_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&nav)
        .build();
    let sidebar = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .css_classes(["hato-sidebar"])
        .width_request(232)
        .build();
    sidebar.append(&side_header);
    sidebar.append(&new_message);
    sidebar.append(&side_scroll);

    // ----- message list -----
    let list_title = adw::WindowTitle::new("All Inboxes", "");
    let list_header = adw::HeaderBar::builder()
        .title_widget(&list_title)
        .show_end_title_buttons(false)
        .show_start_title_buttons(false)
        .build();
    let sidebar_toggle = gtk::ToggleButton::builder()
        .icon_name("sidebar-show-symbolic")
        .tooltip_text("Show Mailboxes")
        .active(true)
        .build();
    list_header.pack_start(&sidebar_toggle);
    let sync_button = icon_button("view-refresh-symbolic", "Check for Mail");
    list_header.pack_end(&sync_button);

    let search = gtk::SearchEntry::builder()
        .placeholder_text("Search mail")
        .margin_start(10)
        .margin_end(10)
        .margin_bottom(6)
        .css_classes(["hato-search"])
        .build();
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .css_classes(["hato-list"])
        .build();
    list.set_placeholder(Some(
        &adw::StatusPage::builder()
            .icon_name("mail-read-symbolic")
            .title("No Mail")
            .description("Nothing here matches.")
            .css_classes(["compact"])
            .build(),
    ));
    let list_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&list)
        .build();
    let list_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    list_box.append(&search);
    list_box.append(&list_scroll);
    let list_view = adw::ToolbarView::builder().content(&list_box).build();
    list_view.add_top_bar(&list_header);

    // ----- reading pane -----
    let reply = icon_button("mail-reply-sender-symbolic", "Reply");
    let archive = icon_button("folder-symbolic", "Archive");
    let delete = icon_button("user-trash-symbolic", "Move to Trash");
    let flag_button = icon_button("non-starred-symbolic", "Flag");
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    actions.append(&reply);
    actions.append(&archive);
    actions.append(&delete);
    actions.append(&flag_button);
    let read_header = adw::HeaderBar::builder().show_title(false).build();
    read_header.pack_start(&actions);

    let subject = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .css_classes(["hato-subject"])
        .build();
    let avatar = adw::Avatar::new(40, None, true);
    let from = gtk::Label::builder().xalign(0.0).css_classes(["hato-sender"]).build();
    let meta = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .css_classes(["hato-dim"])
        .build();
    let names = gtk::Box::builder().orientation(gtk::Orientation::Vertical).valign(gtk::Align::Center).build();
    names.append(&from);
    names.append(&meta);
    let sender_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    sender_row.append(&avatar);
    sender_row.append(&names);
    let body = gtk::Label::builder()
        .xalign(0.0)
        .yalign(0.0)
        .wrap(true)
        .wrap_mode(pango::WrapMode::WordChar)
        .selectable(true)
        .vexpand(true)
        .css_classes(["hato-body"])
        .build();
    let card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .css_classes(["hato-reader"])
        .margin_start(6)
        .margin_end(12)
        .margin_bottom(12)
        .build();
    card.append(&subject);
    card.append(&sender_row);
    card.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    card.append(&body);
    let read_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&adw::Clamp::builder().maximum_size(900).child(&card).build())
        .build();
    let stack = gtk::Stack::new();
    stack.add_named(
        &adw::StatusPage::builder()
            .icon_name("mail-read-symbolic")
            .title("No Message Selected")
            .build(),
        Some("empty"),
    );
    stack.add_named(&read_scroll, Some("message"));
    let read_view = adw::ToolbarView::builder().content(&stack).build();
    read_view.add_top_bar(&read_header);

    // ----- panes -----
    let split = adw::NavigationSplitView::builder()
        .sidebar(&adw::NavigationPage::builder().title("Mail").tag("list").child(&list_view).build())
        .content(&adw::NavigationPage::builder().title("Message").tag("message").child(&read_view).build())
        .min_sidebar_width(300.0)
        .max_sidebar_width(400.0)
        .sidebar_width_fraction(0.36)
        .build();
    let outer = adw::OverlaySplitView::builder()
        .sidebar(&sidebar)
        .content(&split)
        .min_sidebar_width(232.0)
        .max_sidebar_width(232.0)
        .build();
    sidebar_toggle
        .bind_property("active", &outer, "show-sidebar")
        .bidirectional()
        .sync_create()
        .build();

    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&outer));
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Hato")
        .default_width(1280)
        .default_height(800)
        .width_request(360)
        .height_request(480)
        .content(&toasts)
        .build();
    // Added, not set: setting the list would drop the window's own classes.
    window.add_css_class("hato");

    // Narrow windows: the mailboxes slide over, then list and message take turns.
    let medium = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        1000.0,
        adw::LengthUnit::Sp,
    ));
    medium.add_setter(&outer, "collapsed", Some(&true.to_value()));
    window.add_breakpoint(medium);
    let narrow = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        680.0,
        adw::LengthUnit::Sp,
    ));
    narrow.add_setter(&outer, "collapsed", Some(&true.to_value()));
    narrow.add_setter(&split, "collapsed", Some(&true.to_value()));
    window.add_breakpoint(narrow);

    let ui = Rc::new(Ui {
        store,
        db,
        passwords: RefCell::new(HashMap::new()),
        window: window.clone(),
        toasts,
        sync_button: sync_button.clone(),
        view: RefCell::new(View::AllInboxes),
        search: RefCell::new(String::new()),
        messages: RefCell::new(Vec::new()),
        current: RefCell::new(None),
        busy: Cell::new(false),
        nav: nav.clone(),
        nav_views: RefCell::new(nav_views),
        nav_counts: RefCell::new(nav_counts),
        list: list.clone(),
        list_title,
        split: split.clone(),
        stack,
        subject,
        avatar,
        from,
        meta,
        body,
        flag_button: flag_button.clone(),
        actions,
    });

    // ----- behaviour -----
    {
        let ui = ui.clone();
        let outer = outer.clone();
        nav.connect_row_selected(move |_, row| {
            let Some(row) = row else { return };
            let Some(Some(view)) = ui.nav_views.borrow().get(row.index() as usize).cloned() else { return };
            if *ui.view.borrow() != view {
                *ui.view.borrow_mut() = view;
                *ui.current.borrow_mut() = None;
                ui.refresh();
            }
            if outer.is_collapsed() {
                outer.set_show_sidebar(false);
            }
        });
    }
    {
        let ui = ui.clone();
        list.connect_row_selected(move |_, row| {
            if ui.busy.get() {
                return;
            }
            if let Some(row) = row {
                Ui::open(&ui, row.index() as usize);
            }
        });
    }
    {
        // Clicking the message that is already selected opens it again,
        // which matters on a narrow window after going back to the list.
        let ui = ui.clone();
        list.connect_row_activated(move |_, row| {
            let same = ui
                .messages
                .borrow()
                .get(row.index() as usize)
                .zip(ui.current.borrow().as_ref())
                .map(|(m, c)| m.uid == c.uid && m.account == c.account)
                .unwrap_or(false);
            if same {
                ui.split.set_show_content(true);
            }
        });
    }
    {
        let ui = ui.clone();
        search.connect_search_changed(move |e| {
            *ui.search.borrow_mut() = e.text().to_string();
            ui.refresh();
        });
    }
    {
        let ui = ui.clone();
        sync_button.connect_clicked(move |_| ui.sync());
    }
    {
        let ui = ui.clone();
        new_message.connect_clicked(move |_| compose::open(&ui, None));
    }
    {
        let ui = ui.clone();
        reply.connect_clicked(move |_| ui.reply());
    }
    {
        let ui = ui.clone();
        archive.connect_clicked(move |_| ui.remove_current(true));
    }
    {
        let ui = ui.clone();
        delete.connect_clicked(move |_| ui.remove_current(false));
    }
    {
        let ui = ui.clone();
        flag_button.connect_clicked(move |_| ui.toggle_flag());
    }

    ui.nav.select_row(ui.nav.row_at_index(0).as_ref());
    ui.refresh();
    // Nothing is opened unasked: opening a message marks it read.
    if open_first {
        if let Some(first) = ui.list.row_at_index(0) {
            ui.list.select_row(Some(&first));
        }
    }
    window.present();
    ui.list.grab_focus();
}

fn main() -> glib::ExitCode {
    let demo = std::env::args().any(|a| a == "--demo");
    // For screenshots of the sample mail: start with the newest message open.
    let open_first = demo && std::env::args().any(|a| a == "--open-first");
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_startup(|_| {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(include_str!("style.css"));
        if let Some(display) = gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
    });
    app.connect_activate(move |app| build(app, demo, open_first));
    // Our own flags are read above; GTK gets none.
    app.run_with_args::<&str>(&[])
}
