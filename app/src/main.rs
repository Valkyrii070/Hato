//! Hato: mail for GNOME.
//!
//! The window shows what the engine has in its local store. Marking read,
//! flagging, archiving and deleting are done locally at once and queued for
//! the server; the next sync carries them out.
//!
//!   hato            opens your mail (the store the engine keeps)
//!   hato --demo     opens made-up sample mail, with no account needed

mod accounts;
mod compose;
mod goa;
mod html;
mod invite;
mod list;
mod preferences;
mod reader;
mod secrets;
mod settings;
mod sync;
mod watch;
mod worker;

use adw::prelude::*;
use gtk::{gdk, gio, glib, pango};
use hato_engine::{Draft, MessageBody, MessageSummary, OutboxItem, Store};
use settings::Settings;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use webkit::prelude::*;

const APP_ID: &str = "io.github.valkyrii070.Hato";

/// What the message list is showing.
#[derive(Clone, PartialEq)]
pub(crate) enum View {
    AllInboxes,
    Vips,
    RemindMe,
    Today,
    Unread,
    Flagged,
    Drafts,
    /// Mail written offline, waiting to be sent.
    Outbox,
    Account(String),
    /// A folder other than the inbox: account name, then folder name.
    Folder(String, String),
}

/// What one row of the list stands for beyond its newest message.
#[derive(Clone, Copy)]
pub(crate) struct Group {
    pub(crate) count: usize,
    pub(crate) unread: bool,
    pub(crate) flagged: bool,
    pub(crate) has_attachments: bool,
}

/// A mailbox reset can reuse the same UID for a different message.
/// Use the same stable fields as the store's check before applying edits.
pub(crate) type MsgKey = (String, String, u32, Option<String>, String, i64, String, u32);

pub(crate) fn msg_key(m: &MessageSummary) -> MsgKey {
    (
        m.account.clone(), m.folder.clone(), m.uid, m.message_id.clone(),
        m.from_addr.clone(), m.date, m.subject.clone(), m.size,
    )
}

pub(crate) use msg_key as quick_key;
pub(crate) type QuickKey = MsgKey;

#[derive(Clone, Copy, PartialEq, Eq)]

pub(crate) enum ListFilter {
    All,
    Unread,
    Flagged,
    Attachments,
}

/// Deterministic CSS class giving each account a subtle signature dot colour.
/// iCloud always gets Hato's sky blue and Gmail gets teal/green.
pub(crate) fn account_color_class(name: &str) -> &'static str {
    let lower = name.trim().to_ascii_lowercase();
    if lower.contains("icloud") || lower.contains("apple") || lower.contains("me.com") {
        return "hato-acct-0";
    }
    if lower.contains("gmail") || lower.contains("google") {
        return "hato-acct-1";
    }
    const CLASSES: [&str; 6] = [
        "hato-acct-0",
        "hato-acct-1",
        "hato-acct-2",
        "hato-acct-3",
        "hato-acct-4",
        "hato-acct-5",
    ];
    let h = lower
        .bytes()
        .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
    CLASSES[h % CLASSES.len()]
}

pub(crate) fn account_dot(name: &str) -> gtk::Box {
    gtk::Box::builder()
        .valign(gtk::Align::Center)
        .tooltip_text(name)
        .css_classes(["hato-acct-dot", account_color_class(name)])
        .build()
}

pub(crate) struct Ui {
    pub(crate) store: Store,
    /// Where the mail store is on disk. `None` for the sample mail.
    pub(crate) db: Option<PathBuf>,
    pub(crate) app: adw::Application,
    pub(crate) settings: RefCell<Settings>,
    /// Passwords typed this session, by account name.
    pub(crate) passwords: RefCell<HashMap<String, String>>,
    /// Accounts whose saved password the server has refused.
    pub(crate) rejected: RefCell<HashSet<String>>,
    pub(crate) window: adw::ApplicationWindow,
    pub(crate) toasts: adw::ToastOverlay,
    pub(crate) sync_button: gtk::Button,
    pub(crate) view: RefCell<View>,
    pub(crate) search: RefCell<String>,
    pub(crate) filter: Cell<ListFilter>,
    pub(crate) filter_bar: gtk::Box,
    pub(crate) filter_all_btn: gtk::ToggleButton,
    /// One entry per row: the newest message of each conversation.
    pub(crate) messages: RefCell<Vec<MessageSummary>>,
    pub(crate) groups: RefCell<Vec<Group>>,
    pub(crate) drafts: RefCell<Vec<Draft>>,
    pub(crate) server_drafts: RefCell<Vec<MessageSummary>>,
    pub(crate) outbox: RefCell<Vec<OutboxItem>>,
    /// The folder the open conversation was opened from.
    pub(crate) thread_base: RefCell<String>,
    pub(crate) older_button: gtk::Button,
    pub(crate) server_search_button: gtk::Button,
    pub(crate) remote_results: RefCell<(String, Vec<MessageSummary>)>,
    /// Accounts whose inbox is being watched for instant delivery.
    pub(crate) watching: RefCell<HashMap<String, watch::Watcher>>,
    pub(crate) changed: async_channel::Sender<String>,
    pub(crate) move_button: gtk::MenuButton,
    pub(crate) move_list: gtk::ListBox,
    /// The message in the reading pane, and the conversation it belongs to.
    pub(crate) current: RefCell<Option<MessageSummary>>,
    pub(crate) thread: RefCell<Vec<MessageSummary>>,
    /// Set while lists are being rebuilt, so selection signals are ignored.
    pub(crate) busy: Cell<bool>,
    pub(crate) syncing: Cell<bool>,
    pub(crate) sync_requested: Cell<bool>,
    pub(crate) folder_sync_requested: Cell<bool>,
    /// Maximum messages loaded into the list view; grows as Load Older Mail fetches more.
    pub(crate) list_limit: Cell<u32>,
    pub(crate) last_check: Cell<i64>,
    /// Remote pictures were allowed for the message being shown.
    pub(crate) pictures_allowed: Cell<bool>,
    /// Multi-select mode for bulk conversation actions.
    pub(crate) select_mode: Cell<bool>,
    pub(crate) selected: RefCell<HashSet<MsgKey>>,
    pub(crate) select_button: gtk::ToggleButton,
    pub(crate) select_bar: gtk::ActionBar,
    pub(crate) select_count: gtk::Label,
    pub(crate) select_actions: gtk::Box,
    /// Monotonic token counter for pending sends and print operations.
    pub(crate) next_token: Cell<u64>,
    /// Persisted Outbox rows temporarily held by a live window or Undo toast.
    pub(crate) pending_sends: RefCell<HashSet<i64>>,
    pub(crate) editing_drafts: RefCell<HashSet<i64>>,
    pub(crate) editing_outbox: RefCell<HashSet<i64>>,
    /// Offscreen WebViews kept alive while PrintOperations run.
    pub(crate) print_webs: RefCell<HashMap<u64, webkit::WebView>>,
    /// Session-local RSVP choices sent for calendar invitations.
    pub(crate) rsvp_states: RefCell<HashMap<QuickKey, hato_engine::RsvpStatus>>,
    pub(crate) sending_rsvps: RefCell<HashSet<QuickKey>>,

    pub(crate) nav: gtk::ListBox,
    pub(crate) nav_views: RefCell<Vec<Option<View>>>,
    pub(crate) nav_counts: RefCell<Vec<(View, gtk::Label)>>,
    pub(crate) search_entry: gtk::SearchEntry,
    pub(crate) list: gtk::ListBox,
    pub(crate) list_title: adw::WindowTitle,
    pub(crate) split: adw::NavigationSplitView,
    pub(crate) stack: gtk::Stack,
    pub(crate) subject: gtk::Label,
    pub(crate) thread_meta: gtk::Label,
    pub(crate) thread_before_scroll: gtk::ScrolledWindow,
    pub(crate) thread_before: gtk::Box,
    pub(crate) thread_after_scroll: gtk::ScrolledWindow,
    pub(crate) thread_after: gtk::Box,
    pub(crate) avatar: adw::Avatar,
    pub(crate) from: gtk::Label,
    pub(crate) msg_star: gtk::Image,
    pub(crate) meta: gtk::Label,
    pub(crate) msg_date: gtk::Label,
    pub(crate) invite_box: gtk::Box,
    pub(crate) reader_bin: adw::BreakpointBin,
    pub(crate) unsubscribe_bar: gtk::Box,
    pub(crate) reminder_bar: gtk::Box,
    pub(crate) files: gtk::FlowBox,
    pub(crate) pictures_bar: gtk::Box,
    pub(crate) body_stack: gtk::Stack,
    pub(crate) body: gtk::Label,
    pub(crate) web: webkit::WebView,
    pub(crate) quick_reply: gtk::Entry,
    pub(crate) quick_recipient: gtk::Label,
    pub(crate) quick_message: RefCell<Option<compose::InlineReply>>,
    pub(crate) quick_drafts: RefCell<HashMap<QuickKey, compose::InlineReply>>,
    pub(crate) quick_sending: Cell<bool>,
    pub(crate) read_menu: gio::Menu,
    pub(crate) flag_button: gtk::Button,
    pub(crate) actions: gtk::Box,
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

pub(crate) fn human_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} KB", (bytes + 512) / 1024)
    } else {
        format!("{bytes} bytes")
    }
}

pub(crate) fn db_path() -> PathBuf {
    if let Ok(p) = std::env::var("HATO_DB") {
        return PathBuf::from(p);
    }
    glib::user_data_dir().join("hato").join("hato.db")
}

pub(crate) fn unix_now() -> i64 {
    glib::DateTime::now_local().map(|t| t.to_unix()).unwrap_or(0)
}

/// Start of today (`00:00:00`) in the user's local timezone as a Unix timestamp.
pub(crate) fn today_start_unix() -> i64 {
    glib::DateTime::now_local()
        .ok()
        .and_then(|now| {
            glib::DateTime::from_local(now.year(), now.month(), now.day_of_month(), 0, 0, 0.0).ok()
        })
        .map(|midnight| midnight.to_unix())
        .unwrap_or_else(|| unix_now().saturating_sub(86_400))
}

/// Quick future timestamps used by both Remind Me and Send Later pickers.
pub(crate) fn schedule_presets() -> Vec<(String, i64)> {
    let Ok(now) = glib::DateTime::now_local() else {
        let base = unix_now();
        return vec![
            ("In 1 hour".into(), base + 3600),
            ("Tomorrow morning".into(), base + 86_400),
        ];
    };
    let mut out = Vec::new();
    if let Ok(in_hour) = now.add_hours(1) {
        out.push(("In 1 hour".into(), in_hour.to_unix()));
    }
    if now.hour() < 17 {
        if let Ok(tonight) = glib::DateTime::from_local(now.year(), now.month(), now.day_of_month(), 18, 0, 0.0) {
            out.push(("Tonight (6:00 PM)".into(), tonight.to_unix()));
        }
    }
    if let Ok(tomorrow) = now.add_days(1) {
        if let Ok(morning) =
            glib::DateTime::from_local(tomorrow.year(), tomorrow.month(), tomorrow.day_of_month(), 9, 0, 0.0)
        {
            out.push(("Tomorrow morning (9:00 AM)".into(), morning.to_unix()));
        }
    }
    // Next Monday at 9:00 AM (day_of_week: 1 = Monday .. 7 = Sunday).
    let days_to_mon = 8 - now.day_of_week();
    if let Ok(mon) = now.add_days(days_to_mon) {
        if let Ok(next_mon) = glib::DateTime::from_local(mon.year(), mon.month(), mon.day_of_month(), 9, 0, 0.0) {
            out.push(("Next Monday (9:00 AM)".into(), next_mon.to_unix()));
        }
    }
    out
}

/// Formats a scheduled Unix timestamp in human-friendly form ("Today at 18:00", "Tomorrow at 09:00", etc.).
pub(crate) fn format_schedule_time(ts: i64) -> String {
    let Ok(t) = glib::DateTime::from_unix_local(ts) else { return String::new() };
    let Ok(now) = glib::DateTime::now_local() else {
        return t.format("%b %-e at %H:%M").map(|s| s.to_string()).unwrap_or_default();
    };
    let time = t.format("%H:%M").map(|s| s.to_string()).unwrap_or_default();
    if t.year() == now.year() && t.day_of_year() == now.day_of_year() {
        return format!("Today at {time}");
    }
    if let Ok(tomorrow) = now.add_days(1) {
        if t.year() == tomorrow.year() && t.day_of_year() == tomorrow.day_of_year() {
            return format!("Tomorrow at {time}");
        }
    }
    t.format("%a, %b %-e at %H:%M").map(|s| s.to_string()).unwrap_or_default()
}

pub(crate) fn clock(ts: i64, now: &glib::DateTime) -> String {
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

pub(crate) fn long_date(ts: i64) -> String {
    glib::DateTime::from_unix_local(ts)
        .and_then(|t| t.format("%A, %B %-e, %Y at %H:%M"))
        .map(|s| s.to_string())
        .unwrap_or_default()
}


pub(crate) fn who(m: &MessageSummary) -> &str {
    if m.from_name.is_empty() {
        &m.from_addr
    } else {
        &m.from_name
    }
}


impl Ui {
    pub(crate) fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    pub(crate) fn add_toast(&self, toast: adw::Toast) {
        self.toasts.add_toast(toast);
    }

    pub(crate) fn take_token(&self) -> u64 {
        let token = self.next_token.get().wrapping_add(1);
        self.next_token.set(token);
        token
    }

    pub(crate) fn flush_pending_sends(&self) {
        for id in self.pending_sends.borrow_mut().drain() {
            // A failed release still leaves the full message paused on disk.
            if let Err(e) = self.store.finish_send_delay(id) {
                eprintln!("Hato: Outbox item {id} remains paused: {e}");
            }
        }
    }

    pub(crate) fn body_of(&self, m: &MessageSummary) -> Option<MessageBody> {
        self.store.body_of(m).ok().flatten()
    }

}


fn icon_button(icon: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::from_icon_name(icon);
    b.set_tooltip_text(Some(tip));
    b
}

// GTK 4.14 does not yet support CSS colour-scheme media queries. Keep the
// custom paper colours out of dark mode and GNOME's high-contrast themes.
fn style_mail_window(window: &impl IsA<gtk::Window>) {
    let window = window.upcast_ref::<gtk::Window>();
    let style = adw::StyleManager::for_display(&gtk::prelude::WidgetExt::display(window));
    let weak_window = window.downgrade();
    let update = move |style: &adw::StyleManager| {
        let Some(window) = weak_window.upgrade() else { return };
        window.remove_css_class("hato-light");
        window.remove_css_class("hato-contrast");
        if style.is_high_contrast() {
            window.add_css_class("hato-contrast");
        } else if !style.is_dark() {
            window.add_css_class("hato-light");
        }
    };
    update(&style);
    let dark = style.connect_dark_notify(update.clone());
    let contrast = style.connect_high_contrast_notify(update);
    window.add_weak_ref_notify_local(move || {
        style.disconnect(dark);
        style.disconnect(contrast);
    });
}

pub(crate) fn attachment_icon(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".pdf") || lower.ends_with(".doc") || lower.ends_with(".docx") || lower.ends_with(".odt") {
        "x-office-document-symbolic"
    } else if lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".gif")
        || lower.ends_with(".webp")
        || lower.ends_with(".svg")
    {
        "image-x-generic-symbolic"
    } else {
        "mail-attachment-symbolic"
    }
}

// Keep the active filter legible at phone widths. The other pills retain
// both a tooltip and a spoken name even when their text is hidden.
fn filter_pill(button: &gtk::ToggleButton, icon: &str, title: &str, tooltip: &str) {
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    content.set_halign(gtk::Align::Center);
    content.append(&gtk::Image::from_icon_name(icon));
    let label = gtk::Label::new(Some(title));
    label.set_ellipsize(pango::EllipsizeMode::End);
    content.append(&label);
    button.set_child(Some(&content));
    button.set_tooltip_text(Some(tooltip));
    button.update_property(&[gtk::accessible::Property::Label(title)]);
    button.bind_property("active", &label, "visible").sync_create().build();
    button.bind_property("active", button, "hexpand").sync_create().build();
}

fn build(app: &adw::Application, demo: bool, open_first: bool) -> Option<Rc<Ui>> {
    let (store, db, settings) = if demo {
        let s = Store::open_in_memory().expect("an in-memory store opens");
        s.fill_with_demo_mail(unix_now()).expect("sample mail loads");
        (s, None, Settings::temporary())
    } else {
        let path = db_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match Store::open(&path) {
            Ok(s) => (s, Some(path), Settings::load()),
            Err(e) => {
                eprintln!("hato: could not open the mail store: {e}");
                let status = adw::StatusPage::builder()
                    .icon_name("dialog-error-symbolic")
                    .title("Could Not Open Mail Store")
                    .description(format!("{e}"))
                    .build();
                let header = adw::HeaderBar::new();
                let view = adw::ToolbarView::builder().content(&status).build();
                view.add_top_bar(&header);
                let win = adw::ApplicationWindow::builder()
                    .application(app)
                    .title("Hato")
                    .default_width(480)
                    .default_height(320)
                    .content(&view)
                    .build();
                win.present();
                return None;
            }
        }
    };

    // ----- sidebar -----
    let brand = gtk::Box::new(gtk::Orientation::Horizontal, 7);
    // Embed the unframed dove so source builds and installed builds match.
    let mark = gtk::Image::from_gicon(&gio::BytesIcon::new(&glib::Bytes::from_static(
        include_bytes!("../data/hato-mark.svg"),
    )));
    mark.set_pixel_size(32);
    mark.set_accessible_role(gtk::AccessibleRole::Presentation);
    brand.append(&mark);
    brand.append(&gtk::Label::builder().label("Hato").css_classes(["hato-brand"]).build());
    let side_header = adw::HeaderBar::builder()
        .show_title(false)
        .show_end_title_buttons(false)
        .show_start_title_buttons(false)
        .build();
    side_header.pack_start(&brand);
    let menu_model = gio::Menu::new();
    menu_model.append(Some("Add Account…"), Some("win.add-account"));
    menu_model.append(Some("Preferences"), Some("win.preferences"));
    menu_model.append(Some("Keyboard Shortcuts"), Some("win.shortcuts"));
    menu_model.append(Some("About Hato"), Some("win.about"));
    let menu = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .tooltip_text("Main Menu")
        .menu_model(&menu_model)
        .primary(true)
        .build();
    side_header.pack_end(&menu);

    let new_inner = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    new_inner.append(&gtk::Image::from_icon_name("document-edit-symbolic"));
    new_inner.append(&gtk::Label::new(Some("New Message")));
    let new_message = gtk::Button::builder()
        .child(&new_inner)
        .halign(gtk::Align::Start)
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
    list_title.add_css_class("hato-list-title");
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
    let select_button = gtk::ToggleButton::builder()
        .icon_name("object-select-symbolic")
        .tooltip_text("Select Conversations")
        .build();
    list_header.pack_start(&select_button);
    let sync_button = icon_button("view-refresh-symbolic", "Check for Mail");
    list_header.pack_end(&sync_button);
    let list_menu = gio::Menu::new();
    list_menu.append(Some("Mark All as Read"), Some("win.mark-all-read"));
    let folder_menu = gio::Menu::new();
    folder_menu.append(Some("New Folder…"), Some("win.new-folder"));
    folder_menu.append(Some("Rename Folder…"), Some("win.rename-folder"));
    folder_menu.append(Some("Delete Folder…"), Some("win.delete-folder"));
    list_menu.append_section(None, &folder_menu);
    let empty_menu = gio::Menu::new();
    empty_menu.append(Some("Empty Trash or Junk…"), Some("win.empty-folder"));
    list_menu.append_section(None, &empty_menu);
    list_header.pack_end(
        &gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text("Mailbox Actions")
            .menu_model(&list_menu)
            .build(),
    );

    let search = gtk::SearchEntry::builder()
        .placeholder_text("Search mail")
        .margin_start(10)
        .margin_end(10)
        .margin_bottom(6)
        .css_classes(["hato-search"])
        .build();
    let filter_all = gtk::ToggleButton::builder()
        .active(true)
        .css_classes(["hato-filter-pill"])
        .build();
    let filter_unread = gtk::ToggleButton::builder()
        .group(&filter_all)
        .css_classes(["hato-filter-pill"])
        .build();
    let filter_flagged = gtk::ToggleButton::builder()
        .group(&filter_all)
        .css_classes(["hato-filter-pill"])
        .build();
    let filter_files = gtk::ToggleButton::builder()
        .group(&filter_all)
        .css_classes(["hato-filter-pill"])
        .build();
    let filter_bar = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .margin_start(10)
        .margin_end(10)
        .margin_bottom(6)
        .build();
    for (pill, icon, title, tooltip) in [
        (&filter_all, "mail-read-symbolic", "All", "All messages"),
        (&filter_unread, "mail-unread-symbolic", "Unread", "Unread messages"),
        (&filter_flagged, "starred-symbolic", "Flagged", "Flagged messages"),
        (&filter_files, "mail-attachment-symbolic", "Files", "Messages with attachments"),
    ] {
        filter_pill(pill, icon, title, tooltip);
        filter_bar.append(pill);
    }

    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .css_classes(["hato-list"])
        .build();
    list.set_placeholder(Some(
        &adw::StatusPage::builder()
            .icon_name("mail-read-symbolic")
            .title("Nothing Here")
            .css_classes(["compact"])
            .build(),
    ));
    let list_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&list)
        .build();
    let older_button = gtk::Button::builder()
        .label("Load Older Mail")
        .tooltip_text("Only the newest mail has been brought in so far")
        .margin_start(10)
        .margin_end(10)
        .margin_top(6)
        .margin_bottom(8)
        .visible(false)
        .css_classes(["pill"])
        .build();
    let server_search_button = gtk::Button::builder()
        .label("Search Server")
        .tooltip_text("Search older mail on the server beyond what is saved locally")
        .margin_start(10)
        .margin_end(10)
        .margin_top(6)
        .margin_bottom(8)
        .visible(false)
        .css_classes(["pill"])
        .build();
    let list_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    list_box.append(&search);
    list_box.append(&filter_bar);
    list_box.append(&list_scroll);
    list_box.append(&older_button);
    list_box.append(&server_search_button);

    let select_all_button = icon_button("edit-select-all-symbolic", "Select All or Clear Selection");
    select_all_button.add_css_class("flat");
    let select_count = gtk::Label::builder().css_classes(["hato-dim", "numeric"]).build();
    let bulk_read = icon_button("mail-read-symbolic", "Mark Selected as Read");
    let bulk_unread = icon_button("mail-unread-symbolic", "Mark Selected as Unread");
    let bulk_archive = icon_button("folder-symbolic", "Archive Selected");
    let bulk_junk = icon_button("dialog-warning-symbolic", "Mark Selected as Junk");
    let bulk_delete = icon_button("user-trash-symbolic", "Delete Selected");
    let select_actions = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    for b in [&bulk_read, &bulk_unread, &bulk_archive, &bulk_junk, &bulk_delete] {
        b.add_css_class("flat");
        select_actions.append(b);
    }
    select_actions.set_sensitive(false);
    let select_bar = gtk::ActionBar::builder().revealed(false).build();
    select_bar.pack_start(&select_all_button);
    select_bar.pack_start(&select_count);
    select_bar.pack_end(&select_actions);

    let list_view = adw::ToolbarView::builder().content(&list_box).build();
    list_view.add_top_bar(&list_header);
    list_view.add_bottom_bar(&select_bar);

    // ----- reading pane -----
    let archive = icon_button("folder-symbolic", "Archive (Ctrl+E)");
    let delete = icon_button("user-trash-symbolic", "Move to Trash");
    let flag_button = icon_button("non-starred-symbolic", "Flag");
    let organize_pill = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(2)
        .css_classes(["hato-toolbar-pill"])
        .build();
    for b in [&archive, &delete, &flag_button] {
        b.add_css_class("flat");
        organize_pill.append(b);
    }

    let reply = icon_button("mail-reply-sender-symbolic", "Reply (Ctrl+R)");
    let reply_all = icon_button("mail-reply-all-symbolic", "Reply to All (Ctrl+Shift+R)");
    let forward = icon_button("mail-forward-symbolic", "Forward (Ctrl+Shift+F)");
    let reply_pill = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(2)
        .css_classes(["hato-toolbar-pill"])
        .build();
    for b in [&reply, &reply_all, &forward] {
        b.add_css_class("flat");
        reply_pill.append(b);
    }

    let move_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).build();
    let move_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(360)
        .min_content_width(200)
        .child(&move_list)
        .build();
    let move_button = gtk::MenuButton::builder()
        .icon_name("folder-open-symbolic")
        .tooltip_text("Move to Folder")
        .popover(&gtk::Popover::builder().child(&move_scroll).build())
        .css_classes(["flat"])
        .build();
    let read_menu = gio::Menu::new();
    read_menu.append(Some("Mark as Unread"), Some("win.toggle-unread"));
    read_menu.append(Some("Mark as Junk"), Some("win.junk"));
    read_menu.append(Some("Print…"), Some("win.print"));
    let read_more = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .tooltip_text("More Message Actions")
        .menu_model(&read_menu)
        .css_classes(["flat"])
        .build();
    let extra_pill = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(2)
        .css_classes(["hato-toolbar-pill"])
        .build();
    extra_pill.append(&move_button);
    extra_pill.append(&read_more);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.append(&organize_pill);
    actions.append(&reply_pill);
    actions.append(&extra_pill);
    let read_header = adw::HeaderBar::builder().show_title(false).build();
    read_header.pack_start(&actions);

    let subject = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .css_classes(["hato-subject"])
        .build();
    let thread_meta = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .css_classes(["hato-dim"])
        .build();
    let subject_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    subject_box.append(&subject);
    subject_box.append(&thread_meta);

    let thread_before = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let thread_before_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(190)
        .visible(false)
        .child(&thread_before)
        .build();
    let thread_after = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let thread_after_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(150)
        .visible(false)
        .child(&thread_after)
        .build();

    let avatar = adw::Avatar::new(38, None, true);
    let from = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .css_classes(["hato-sender"])
        .build();
    let msg_star = gtk::Image::from_icon_name("starred-symbolic");
    msg_star.add_css_class("hato-star");
    msg_star.set_visible(false);
    let from_line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    from_line.append(&from);
    from_line.append(&msg_star);
    let meta = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .css_classes(["hato-dim"])
        .build();
    let names = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .valign(gtk::Align::Center)
        .hexpand(true)
        .build();
    names.append(&from_line);
    names.append(&meta);
    let msg_date = gtk::Label::builder()
        .valign(gtk::Align::Center)
        .ellipsize(pango::EllipsizeMode::End)
        .css_classes(["hato-time"])
        .build();
    let sender_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    sender_row.append(&avatar);
    sender_row.append(&names);
    sender_row.append(&msg_date);

    let files = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .min_children_per_line(1)
        .css_classes(["hato-files"])
        .max_children_per_line(4)
        .column_spacing(8)
        .row_spacing(6)
        .visible(false)
        .build();
    let pictures_bar = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .visible(false)
        .css_classes(["hato-note"])
        .build();
    pictures_bar.append(
        &gtk::Label::builder()
            .label("Pictures from the internet are hidden, so the sender cannot tell you opened this.")
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .build(),
    );
    let trust_sender_pictures = gtk::Button::builder()
        .label("Always for Sender")
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    let show_pictures = gtk::Button::builder()
        .label("Load Images")
        .valign(gtk::Align::Center)
        .css_classes(["pill"])
        .build();
    pictures_bar.append(&trust_sender_pictures);
    pictures_bar.append(&show_pictures);

    let body = gtk::Label::builder()
        .xalign(0.0)
        .yalign(0.0)
        .wrap(true)
        .wrap_mode(pango::WrapMode::WordChar)
        .selectable(true)
        .css_classes(["hato-body"])
        .build();
    let body_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&body)
        .build();
    let web_session = webkit::NetworkSession::new_ephemeral();
    let web = webkit::WebView::builder().network_session(&web_session).build();
    if let Some(s) = webkit::prelude::WebViewExt::settings(&web) {
        // Mail never needs scripts, DNS prefetch, link pings, storage, or media.
        s.set_enable_javascript(false);
        s.set_enable_javascript_markup(false);
        s.set_enable_html5_database(false);
        s.set_enable_html5_local_storage(false);
        s.set_enable_page_cache(false);
        s.set_enable_dns_prefetching(false);
        s.set_enable_webgl(false);
        s.set_enable_webaudio(false);
        s.set_enable_media(false);
        s.set_enable_mediasource(false);
        s.set_enable_media_stream(false);
        s.set_enable_webrtc(false);
        s.set_allow_file_access_from_file_urls(false);
        s.set_allow_universal_access_from_file_urls(false);
    }
    let web_frame = gtk::Box::builder()
        .css_classes(["hato-web"])
        .overflow(gtk::Overflow::Hidden)
        .vexpand(true)
        .hexpand(true)
        .build();
    web.set_hexpand(true);
    web.set_vexpand(true);
    web_frame.append(&web);
    let body_stack = gtk::Stack::builder().vexpand(true).build();
    body_stack.add_named(&body_scroll, Some("text"));
    body_stack.add_named(&web_frame, Some("html"));

    let invite_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .visible(false)
        .build();
    let unsubscribe_bar = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .css_classes(["hato-note"])
        .visible(false)
        .build();
    let reminder_bar = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .css_classes(["hato-note"])
        .visible(false)
        .build();

    let message_card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .css_classes(["hato-message-card"])
        .vexpand(true)
        .build();
    message_card.append(&unsubscribe_bar);
    message_card.append(&reminder_bar);
    message_card.append(&pictures_bar);
    message_card.append(&sender_row);
    message_card.append(&invite_box);
    message_card.append(&body_stack);
    message_card.append(&files);

    let quick_reply = gtk::Entry::builder()
        .placeholder_text("Reply…")
        .hexpand(true)
        .css_classes(["hato-quick-entry"])
        .build();
    let quick_reply_expand = icon_button("document-edit-symbolic", "Open Full Reply Composer");
    quick_reply_expand.add_css_class("flat");
    let quick_reply_send = gtk::Button::builder()
        .icon_name("go-up-symbolic")
        .tooltip_text("Send Quick Reply")
        .css_classes(["suggested-action", "circular"])
        .build();
    let quick_recipient = gtk::Label::builder()
        .ellipsize(pango::EllipsizeMode::Middle)
        .xalign(0.0)
        .css_classes(["hato-reply-target"])
        .visible(false)
        .build();
    let quick_reply_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .css_classes(["hato-quick-reply"])
        .build();
    quick_reply_box.append(&quick_recipient);
    let quick_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let reply_icon = gtk::Image::from_icon_name("mail-reply-sender-symbolic");
    reply_icon.add_css_class("accent");
    quick_row.append(&reply_icon);
    quick_row.append(&quick_reply);
    quick_row.append(&quick_reply_expand);
    quick_row.append(&quick_reply_send);
    quick_reply_box.append(&quick_row);
    {
        let target = quick_recipient.clone();
        let container = quick_reply_box.downgrade();
        quick_reply.connect_changed(move |entry| {
            let Some(container) = container.upgrade() else { return };
            let writing = !entry.text().is_empty();
            target.set_visible(writing);
            if writing {
                container.add_css_class("writing");
            } else {
                container.remove_css_class("writing");
            }
        });
    }

    let card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .css_classes(["hato-reader"])
        .margin_start(6)
        .margin_end(12)
        .margin_bottom(12)
        .vexpand(true)
        .build();
    card.append(&subject_box);
    card.append(&thread_before_scroll);
    card.append(&message_card);
    card.append(&thread_after_scroll);
    card.append(&quick_reply_box);
    let stack = gtk::Stack::new();
    stack.add_named(
        &adw::StatusPage::builder()
            .icon_name("mail-read-symbolic")
            .title("No Message Selected")
            .build(),
        Some("empty"),
    );
    let add_first = gtk::Button::builder()
        .label("Add Account")
        .halign(gtk::Align::Center)
        .action_name("win.add-account")
        .css_classes(["suggested-action", "pill"])
        .build();
    stack.add_named(
        &adw::StatusPage::builder()
            .icon_name(APP_ID)
            .title("Welcome to Hato")
            .description("Add a mail account to get started.")
            .child(&add_first)
            .build(),
        Some("welcome"),
    );
    stack.add_named(&adw::Clamp::builder().maximum_size(900).tightening_threshold(760).child(&card).build(), Some("message"));
    let read_view = adw::ToolbarView::builder().content(&stack).build();
    read_view.add_top_bar(&read_header);

    // Use the actual reader width: a split desktop reader can be narrower
    // than a single-pane window. Keep the same actions in the More menu.
    let reader_bin = adw::BreakpointBin::builder()
        .child(&read_view)
        .width_request(320)
        .height_request(360)
        .build();
    reader_bin.connect_current_breakpoint_notify(|bin| {
        if bin.current_breakpoint().is_some() {
            bin.add_css_class("hato-compact");
        } else {
            bin.remove_css_class("hato-compact");
        }
    });
    let compact = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        480.0,
        adw::LengthUnit::Sp,
    ));
    for button in [&delete, &flag_button, &reply_all, &forward] {
        compact.add_setter(button, "visible", Some(&false.to_value()));
    }
    let compact_menu = gio::Menu::new();
    compact_menu.append(Some("Reply to All"), Some("win.reply-all"));
    compact_menu.append(Some("Forward"), Some("win.forward"));
    compact_menu.append(Some("Toggle Flag"), Some("win.toggle-flag"));
    compact_menu.append(Some("Move to Trash"), Some("win.delete-current"));
    compact_menu.append_section(None, &read_menu);
    compact.add_setter(&read_more, "menu-model", Some(&compact_menu.to_value()));
    reader_bin.add_breakpoint(compact);

    // ----- panes -----
    let split = adw::NavigationSplitView::builder()
        .sidebar(&adw::NavigationPage::builder().title("Mail").tag("list").child(&list_view).build())
        .content(&adw::NavigationPage::builder().title("Message").tag("message").child(&reader_bin).build())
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
        .icon_name(APP_ID)
        .default_width(1280)
        .default_height(800)
        .width_request(360)
        .height_request(480)
        .content(&toasts)
        .build();
    // Added, not set: setting the list would drop the window's own classes.
    window.add_css_class("hato");
    style_mail_window(&window);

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

    let (changed_tx, changed_rx) = async_channel::unbounded::<String>();
    let ui = Rc::new(Ui {
        store,
        db,
        app: app.clone(),
        settings: RefCell::new(settings),
        passwords: RefCell::new(HashMap::new()),
        rejected: RefCell::new(HashSet::new()),
        window: window.clone(),
        toasts,
        sync_button: sync_button.clone(),
        view: RefCell::new(View::AllInboxes),
        search: RefCell::new(String::new()),
        filter: Cell::new(ListFilter::All),
        filter_bar,
        filter_all_btn: filter_all.clone(),
        messages: RefCell::new(Vec::new()),
        groups: RefCell::new(Vec::new()),
        drafts: RefCell::new(Vec::new()),
        server_drafts: RefCell::new(Vec::new()),
        outbox: RefCell::new(Vec::new()),
        thread_base: RefCell::new(String::from("INBOX")),
        older_button: older_button.clone(),
        server_search_button: server_search_button.clone(),
        remote_results: RefCell::new((String::new(), Vec::new())),
        watching: RefCell::new(HashMap::new()),
        changed: changed_tx,
        move_button: move_button.clone(),
        move_list,
        current: RefCell::new(None),
        thread: RefCell::new(Vec::new()),
        busy: Cell::new(false),
        syncing: Cell::new(false),
        sync_requested: Cell::new(false),
        folder_sync_requested: Cell::new(false),
        list_limit: Cell::new(1000),
        last_check: Cell::new(0),
        pictures_allowed: Cell::new(false),
        select_mode: Cell::new(false),
        selected: RefCell::new(HashSet::new()),
        select_button: select_button.clone(),
        select_bar,
        select_count,
        select_actions,
        next_token: Cell::new(0),
        pending_sends: RefCell::new(HashSet::new()),
        editing_drafts: RefCell::new(HashSet::new()),
        editing_outbox: RefCell::new(HashSet::new()),
        print_webs: RefCell::new(HashMap::new()),
        rsvp_states: RefCell::new(HashMap::new()),
        sending_rsvps: RefCell::new(HashSet::new()),
        nav: nav.clone(),
        nav_views: RefCell::new(Vec::new()),
        nav_counts: RefCell::new(Vec::new()),
        search_entry: search.clone(),
        list: list.clone(),
        list_title,
        split: split.clone(),
        stack,
        subject,
        thread_meta,
        thread_before_scroll,
        thread_before,
        thread_after_scroll,
        thread_after,
        avatar,
        from,
        msg_star,
        meta,
        msg_date,
        invite_box,
        reader_bin,
        unsubscribe_bar,
        reminder_bar,
        files,
        pictures_bar,
        body_stack,
        body,
        web: web.clone(),
        quick_reply: quick_reply.clone(),
        quick_recipient,
        quick_message: RefCell::new(None),
        quick_drafts: RefCell::new(HashMap::new()),
        quick_sending: Cell::new(false),
        read_menu,
        flag_button: flag_button.clone(),
        actions,
    });

    // ----- behaviour -----
    {
        let ui = ui.clone();
        let outer = outer.clone();
        nav.connect_row_selected(move |_, row| {
            if ui.busy.get() {
                return;
            }
            let Some(row) = row else { return };
            let Some(Some(view)) = ui.nav_views.borrow().get(row.index() as usize).cloned() else { return };
            if *ui.view.borrow() != view {
                if ui.select_mode.get() {
                    ui.select_mode.set(false);
                    ui.selected.borrow_mut().clear();
                    ui.select_button.set_active(false);
                    ui.list.set_selection_mode(gtk::SelectionMode::Single);
                    ui.select_bar.set_revealed(false);
                }
                if ui.filter.get() != ListFilter::All {
                    ui.filter.set(ListFilter::All);
                    ui.busy.set(true);
                    ui.filter_all_btn.set_active(true);
                    ui.busy.set(false);
                }
                let folder = matches!(view, View::Folder(..));
                *ui.view.borrow_mut() = view;
                *ui.current.borrow_mut() = None;
                ui.list_limit.set(1000);
                ui.refresh();
                if folder {
                    ui.sync_open_folder();
                }
            }
            if outer.is_collapsed() {
                outer.set_show_sidebar(false);
            }
        });
    }
    for (pill, kind) in [
        (&filter_all, ListFilter::All),
        (&filter_unread, ListFilter::Unread),
        (&filter_flagged, ListFilter::Flagged),
        (&filter_files, ListFilter::Attachments),
    ] {
        let ui = ui.clone();
        pill.connect_toggled(move |b| {
            if !ui.busy.get() && b.is_active() && ui.filter.get() != kind {
                ui.filter.set(kind);
                ui.refresh();
            }
        });
    }
    {
        let ui = ui.clone();
        list.connect_row_selected(move |_, row| {
            if ui.busy.get() || ui.select_mode.get() || matches!(*ui.view.borrow(), View::Drafts | View::Outbox) {
                return;
            }
            if let Some(row) = row {
                Ui::open(&ui, row.index() as usize);
            }
        });
    }
    {
        let ui = ui.clone();
        list.connect_row_activated(move |list, row| {
            if ui.select_mode.get() {
                if let Some(hbox) = row.child().and_downcast::<gtk::Box>() {
                    if let Some(check) = hbox.first_child().and_downcast::<gtk::CheckButton>() {
                        check.set_active(!check.is_active());
                    }
                }
                return;
            }
            if *ui.view.borrow() == View::Outbox {
                // Open the waiting message for editing without deleting it
                // until the user sends, saves changes, or explicitly removes it.
                let item = ui.outbox.borrow().get(row.index() as usize).cloned();
                list.unselect_all();
                if let Some(item) = item {
                    compose::open(&ui, compose::Start::Outbox(item));
                }
                return;
            }
            if *ui.view.borrow() == View::Drafts {
                // A draft opens in the compose window.
                let at = row.index() as usize;
                let local = ui.drafts.borrow().len();
                let draft = ui.drafts.borrow().get(at).cloned();
                let elsewhere = at.checked_sub(local).and_then(|i| ui.server_drafts.borrow().get(i).cloned());
                list.unselect_all();
                if let Some(d) = draft {
                    match ui.store.draft_files_for_edit(&d) {
                        Ok(files) => compose::open(&ui, compose::Start::Draft(d, files)),
                        Err(e) => ui.toast(&format!("Could not open the draft attachments: {e}")),
                    }
                } else if let Some(m) = elsewhere {
                    // Started on another device: open it with its files.
                    match ui.body_of(&m) {
                        Some(body) => {
                            match compose::original_files(&ui.store, &m, &body.raw) {
                                Ok(files) => compose::open(&ui, compose::Start::Draft(hato_engine::draft_from_message(&m, &body), files)),
                                Err(e) => ui.toast(&e.to_string()),
                            }
                        }
                        None => ui.toast("This draft has not been downloaded yet. Check for mail, then open it again"),
                    }
                }
                return;
            }
            // Clicking the conversation that is already selected opens it
            // again, which matters on a narrow window after going back.
            let same = ui
                .messages
                .borrow()
                .get(row.index() as usize)
                .zip(ui.current.borrow().as_ref())
                .map(|(m, c)| m.account == c.account && ((m.uid == c.uid && m.folder == c.folder) || m.thread_key == c.thread_key))
                .unwrap_or(false);
            if same {
                ui.split.set_show_content(true);
            }
        });
    }
    {
        let ui = ui.clone();
        select_button.connect_toggled(move |b| ui.set_select_mode(b.is_active()));
    }
    {
        let ui = ui.clone();
        select_all_button.connect_clicked(move |_| ui.toggle_select_all());
    }
    for (button, kind) in [
        (&bulk_read, list::BulkAction::MarkRead),
        (&bulk_unread, list::BulkAction::MarkUnread),
        (&bulk_archive, list::BulkAction::Archive),
        (&bulk_junk, list::BulkAction::Junk),
        (&bulk_delete, list::BulkAction::Delete),
    ] {
        let ui = ui.clone();
        button.connect_clicked(move |_| ui.bulk_act(kind, None));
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
        older_button.connect_clicked(move |_| ui.load_older());
    }
    {
        let ui = ui.clone();
        server_search_button.connect_clicked(move |_| ui.search_on_server());
    }
    {
        let ui = ui.clone();
        new_message.connect_clicked(move |_| compose::open(&ui, compose::Start::New));
    }
    let starter = |button: &gtk::Button, make: fn(MessageSummary) -> compose::Start| {
        let ui = ui.clone();
        button.connect_clicked(move |_| {
            if let Some(m) = ui.current.borrow().clone() {
                compose::open(&ui, make(m));
            }
        });
    };
    starter(&reply, compose::Start::Reply);
    starter(&reply_all, compose::Start::ReplyAll);
    starter(&forward, compose::Start::Forward);
    {
        let ui = ui.clone();
        quick_reply_expand.connect_clicked(move |_| {
            if let Some(m) = ui.current.borrow().clone() {
                let draft_text = ui.quick_reply.text().to_string();
                if draft_text.trim().is_empty() {
                    compose::open(&ui, compose::Start::Reply(m));
                } else {
                    compose::open(&ui, compose::Start::ReplyWithText(m, draft_text));
                }
            }
        });
    }
    {
        let ui = ui.clone();
        quick_reply.connect_activate(move |_| ui.submit_quick_reply());
    }
    {
        let ui = ui.clone();
        quick_reply_send.connect_clicked(move |_| ui.submit_quick_reply());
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
    {
        let ui = ui.clone();
        move_button.connect_active_notify(move |b| {
            if b.is_active() {
                ui.fill_move_menu();
            }
        });
    }
    {
        // Instant delivery: a watcher saw a change on the server.
        let ui = ui.clone();
        glib::spawn_future_local(async move {
            while let Ok(name) = changed_rx.recv().await {
                match name.strip_prefix("\u{0}stopped:") {
                    Some(stopped) => ui.unwatch(stopped),
                    None => ui.sync_with(false),
                }
            }
        });
    }
    {
        // Sleep/wake or Wi-Fi roaming: drop half-open pooled sockets right away,
        // and sync + flush the Outbox automatically when connectivity returns.
        let ui = ui.clone();
        let monitor = gio::NetworkMonitor::default();
        monitor.connect_network_changed(move |_, available| {
            hato_engine::close_all_pooled_sessions();
            if available && ui.db.is_some() {
                ui.sync_with(false);
            }
        });
    }
    {
        let ui = ui.clone();
        trust_sender_pictures.connect_clicked(move |_| ui.trust_current_sender_images());
    }
    {
        let ui = ui.clone();
        show_pictures.connect_clicked(move |_| {
            ui.pictures_allowed.set(true);
            let body = ui.current.borrow().as_ref().and_then(|m| ui.body_of(m));
            ui.show_body(body);
        });
    }
    {
        // A link in a message never opens inside Hato. Its real address is
        // shown first, because the text of a link can say anything.
        let ui = ui.clone();
        web.connect_decide_policy(move |_, decision, kind| {
            if kind == webkit::PolicyDecisionType::Response {
                return false;
            }
            let Some(nav) = decision.downcast_ref::<webkit::NavigationPolicyDecision>() else {
                decision.ignore();
                return true;
            };
            let Some(mut action) = nav.navigation_action() else {
                decision.ignore();
                return true;
            };
            let uri = action.request().and_then(|r| r.uri()).map(|u| u.to_string()).unwrap_or_default();
            if kind == webkit::PolicyDecisionType::NavigationAction
                && action.navigation_type() == webkit::NavigationType::Other
            {
                // Only allow the internal `load_html` about:blank load; block
                // programmatic redirects such as `<meta http-equiv="refresh">`.
                if html::is_allowed_internal_navigation(&uri) {
                    return false;
                }
                decision.ignore();
                return true;
            }
            decision.ignore();
            if action.navigation_type() != webkit::NavigationType::LinkClicked || !html::is_allowed_external_uri(&uri) {
                return true;
            }
            if let Some(mailto) = html::parse_mailto(&uri) {
                compose::open(&ui, mailto);
                return true;
            }
            let ask = adw::AlertDialog::builder()
                .heading("Open This Link?")
                .body(&uri)
                .default_response("cancel")
                .close_response("cancel")
                .build();
            ask.add_response("cancel", "Cancel");
            ask.add_response("open", "Open in Browser");
            let window = ui.window.clone();
            ask.connect_response(None, move |_, response| {
                if response == "open" {
                    gtk::UriLauncher::new(&uri).launch(Some(&window), gio::Cancellable::NONE, |_| {});
                }
            });
            ask.present(Some(&ui.window));
            true
        });
    }

    // ----- menu -----
    let add_action = |name: &str, run: fn(&Rc<Ui>)| {
        let action = gio::SimpleAction::new(name, None);
        let ui = ui.clone();
        action.connect_activate(move |_, _| run(&ui));
        window.add_action(&action);
    };
    add_action("add-account", accounts::open_add);
    add_action("preferences", preferences::open_preferences);
    add_action("shortcuts", |ui| ui.show_shortcuts());
    add_action("about", |ui| ui.about());
    add_action("print", |ui| ui.print_current());
    add_action("view-source", |ui| ui.view_source());
    add_action("search", |ui| ui.focus_search());
    add_action("mark-all-read", |ui| ui.mark_all_read());
    add_action("empty-folder", |ui| ui.empty_folder());
    add_action("new-folder", |ui| ui.new_folder());
    add_action("rename-folder", |ui| ui.rename_folder());
    add_action("delete-folder", |ui| ui.delete_folder());
    add_action("compose", |ui| compose::open(ui, compose::Start::New));
    add_action("reply", |ui| {
        if let Some(m) = ui.current.borrow().clone() {
            compose::open(ui, compose::Start::Reply(m));
        }
    });
    add_action("reply-all", |ui| {
        if let Some(m) = ui.current.borrow().clone() {
            compose::open(ui, compose::Start::ReplyAll(m));
        }
    });
    add_action("forward", |ui| {
        if let Some(m) = ui.current.borrow().clone() {
            compose::open(ui, compose::Start::Forward(m));
        }
    });
    add_action("archive", |ui| {
        if ui.select_mode.get() && !ui.selected.borrow().is_empty() {
            ui.bulk_act(list::BulkAction::Archive, None);
        } else {
            ui.remove_current(true);
        }
    });
    // A reader action always targets the displayed message, even during list selection.
    add_action("delete-current", |ui| ui.remove_current(false));
    add_action("delete", |ui| {
        if ui.select_mode.get() && !ui.selected.borrow().is_empty() {
            ui.bulk_act(list::BulkAction::Delete, None);
        } else {
            ui.remove_current(false);
        }
    });
    add_action("junk", |ui| {
        if ui.select_mode.get() && !ui.selected.borrow().is_empty() {
            ui.bulk_act(list::BulkAction::Junk, None);
        } else {
            ui.junk_current();
        }
    });
    add_action("toggle-unread", |ui| {
        if ui.select_mode.get() && !ui.selected.borrow().is_empty() {
            let sel = ui.selected.borrow();
            let any_unread = ui
                .messages
                .borrow()
                .iter()
                .zip(ui.groups.borrow().iter())
                .any(|(m, g)| sel.contains(&msg_key(m)) && g.unread);
            drop(sel);
            ui.bulk_act(
                if any_unread { list::BulkAction::MarkRead } else { list::BulkAction::MarkUnread },
                None,
            );
        } else {
            ui.toggle_unread();
        }
    });
    add_action("toggle-flag", |ui| ui.toggle_flag());
    add_action("toggle-vip", |ui| ui.toggle_vip());
    add_action("remind-me", |ui| ui.open_remind_me());
    add_action("prev-in-thread", |ui| ui.step_thread(-1));
    add_action("next-in-thread", |ui| ui.step_thread(1));
    {
        let show = gio::SimpleAction::new("show", None);
        let window = window.clone();
        show.connect_activate(move |_, _| window.present());
        app.add_action(&show);
    }
    app.set_accels_for_action("win.preferences", &["<Control>comma"]);
    app.set_accels_for_action("win.shortcuts", &["<Control>question"]);
    app.set_accels_for_action("win.print", &["<Control>p"]);
    app.set_accels_for_action("win.search", &["<Control>f"]);
    app.set_accels_for_action("win.compose", &["<Control>n"]);
    app.set_accels_for_action("win.reply", &["<Control>r"]);
    app.set_accels_for_action("win.reply-all", &["<Control><Shift>r"]);
    app.set_accels_for_action("win.forward", &["<Control><Shift>f"]);
    app.set_accels_for_action("win.archive", &["<Control>e"]);
    app.set_accels_for_action("win.junk", &["<Control><Shift>j"]);
    app.set_accels_for_action("win.toggle-unread", &["<Control><Shift>u"]);
    app.set_accels_for_action("win.prev-in-thread", &["<Alt>Up"]);
    app.set_accels_for_action("win.next-in-thread", &["<Alt>Down"]);

    // Escape + guarded power-user single-key navigation (J/K, S, A, Delete, R, F) when not typing.
    {
        let keys = gtk::EventControllerKey::new();
        let ui = ui.clone();
        keys.connect_key_pressed(move |_, key, _, state| {
            if key == gdk::Key::Escape {
                if ui.select_mode.get() {
                    ui.set_select_mode(false);
                    return glib::Propagation::Stop;
                }
                if ui.quick_reply.has_focus() && !ui.quick_reply.text().is_empty() {
                    ui.quick_reply.set_text("");
                    return glib::Propagation::Stop;
                }
                if !ui.search_entry.text().is_empty() {
                    ui.search_entry.set_text("");
                    ui.list.grab_focus();
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }
            let has_mod = state.intersects(
                gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SUPER_MASK
                    | gdk::ModifierType::META_MASK,
            );
            if has_mod {
                return glib::Propagation::Proceed;
            }
            let typing = gtk::prelude::GtkWindowExt::focus(&ui.window).is_some_and(|w| {
                w.is::<gtk::Editable>()
                    || w.is::<gtk::TextView>()
                    || w.ancestor(gtk::Editable::static_type()).is_some()
                    || w.ancestor(gtk::TextView::static_type()).is_some()
            });
            if typing {
                return glib::Propagation::Proceed;
            }
            let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
            match key {
                gdk::Key::j if !shift => {
                    ui.step_list(1);
                    glib::Propagation::Stop
                }
                gdk::Key::k if !shift => {
                    ui.step_list(-1);
                    glib::Propagation::Stop
                }
                gdk::Key::s if !shift => {
                    ui.toggle_flag();
                    glib::Propagation::Stop
                }
                gdk::Key::a if !shift => {
                    if ui.select_mode.get() && !ui.selected.borrow().is_empty() {
                        ui.bulk_act(list::BulkAction::Archive, None);
                    } else {
                        ui.remove_current(true);
                    }
                    glib::Propagation::Stop
                }
                gdk::Key::Delete | gdk::Key::KP_Delete if !shift => {
                    if ui.select_mode.get() && !ui.selected.borrow().is_empty() {
                        ui.bulk_act(list::BulkAction::Delete, None);
                    } else {
                        ui.remove_current(false);
                    }
                    glib::Propagation::Stop
                }
                gdk::Key::r if !shift => {
                    if let Some(m) = ui.current.borrow().clone() {
                        compose::open(&ui, compose::Start::Reply(m));
                        return glib::Propagation::Stop;
                    }
                    glib::Propagation::Proceed
                }
                gdk::Key::R if shift => {
                    if let Some(m) = ui.current.borrow().clone() {
                        compose::open(&ui, compose::Start::ReplyAll(m));
                        return glib::Propagation::Stop;
                    }
                    glib::Propagation::Proceed
                }
                gdk::Key::f if !shift => {
                    if let Some(m) = ui.current.borrow().clone() {
                        compose::open(&ui, compose::Start::Forward(m));
                        return glib::Propagation::Stop;
                    }
                    glib::Propagation::Proceed
                }
                _ => glib::Propagation::Proceed,
            }
        });
        window.add_controller(keys);
    }
    // Release queued Undo Send holds on normal shutdown. Interrupted holds require review.
    {
        let ui = ui.clone();
        window.connect_close_request(move |_| {
            if !ui.confirm_quick_close() {
                return glib::Propagation::Stop;
            }
            ui.flush_pending_sends();
            glib::Propagation::Proceed
        });
    }

    // ----- checking for mail on its own -----
    {
        let ui = ui.clone();
        glib::timeout_add_seconds_local(30, move || {
            ui.check_due_reminders();
            let now = unix_now();
            let due_send = ui.db.is_some() && ui.store.due_outbox_count(now).unwrap_or(0) > 0;
            let minutes = ui.settings.borrow().check_minutes as i64;
            if due_send || (minutes > 0 && now - ui.last_check.get() >= minutes * 60) {
                ui.sync_with(false);
            }
            glib::ControlFlow::Continue
        });
    }
    {
        // Once at start, quietly: only accounts that can sign in without asking.
        let ui = ui.clone();
        glib::timeout_add_seconds_local_once(1, move || {
            if ui.settings.borrow().check_minutes > 0 {
                ui.sync_with(false);
            }
        });
    }

    ui.rebuild_nav();
    // Nothing is opened unasked: opening a message marks it read.
    if open_first {
        if let Some(first) = ui.list.row_at_index(0) {
            ui.list.select_row(Some(&first));
        }
    }
    window.present();
    ui.list.grab_focus();
    Some(ui)
}

/// Filters Hato's custom CLI flags (`--demo`, `--open-first`) while keeping
/// `argv[0]` and any `mailto:` URIs for GTK's `HANDLES_OPEN` dispatch.
fn collect_gtk_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(bin) = args.first() {
        out.push(bin.clone());
    }
    for arg in args.iter().skip(1) {
        if arg.len() >= 7 && arg[..7].eq_ignore_ascii_case("mailto:") {
            out.push(arg.clone());
        }
    }
    out
}

fn main() -> glib::ExitCode {
    let raw_args: Vec<String> = std::env::args().collect();
    let demo = raw_args.iter().any(|a| a == "--demo");
    // For screenshots of the sample mail: start with the newest message open.
    let open_first = demo && raw_args.iter().any(|a| a == "--open-first");
    let gtk_args = collect_gtk_args(&raw_args);

    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    app.connect_startup(|_| {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(include_str!("style.css"));
        if let Some(display) = gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            #[cfg(debug_assertions)]
            {
                // Lets the icon be found when running from the source folder.
                let icons = gtk::IconTheme::for_display(&display);
                icons.add_search_path(concat!(env!("CARGO_MANIFEST_DIR"), "/data/icons"));
            }
        }
    });

    let active_ui: Rc<RefCell<Option<Rc<Ui>>>> = Rc::new(RefCell::new(None));
    let ensure_ui = move |app: &adw::Application, slot: &Rc<RefCell<Option<Rc<Ui>>>>| -> Option<Rc<Ui>> {
        if let Some(ui) = slot.borrow().clone() {
            if app.active_window().is_some() {
                ui.window.present();
                return Some(ui);
            }
        }
        let built = build(app, demo, open_first);
        *slot.borrow_mut() = built.clone();
        built
    };

    {
        let active_ui = active_ui.clone();
        app.connect_activate(move |app| {
            let _ = ensure_ui(app, &active_ui);
        });
    }
    {
        let active_ui = active_ui.clone();
        app.connect_open(move |app, files, _| {
            let Some(ui) = ensure_ui(app, &active_ui) else { return };
            for file in files {
                let uri = file.uri();
                if let Some(start) = html::parse_mailto(&uri) {
                    compose::open(&ui, start);
                }
            }
        });
    }

    app.run_with_args(&gtk_args)
}


#[cfg(test)]
mod tests {
    use super::{account_color_class, attachment_icon, collect_gtk_args, goa};

    #[test]
    fn attachment_icon_maps_documents_images_and_other_files() {
        assert_eq!(attachment_icon("report.PDF"), "x-office-document-symbolic");
        assert_eq!(attachment_icon("notes.docx"), "x-office-document-symbolic");
        assert_eq!(attachment_icon("photo.JPG"), "image-x-generic-symbolic");
        assert_eq!(attachment_icon("screenshot.png"), "image-x-generic-symbolic");
        assert_eq!(attachment_icon("archive.zip"), "mail-attachment-symbolic");
    }

    #[test]
    fn goa_host_and_port_handles_ipv6_literals() {
        assert_eq!(goa::host_and_port("[::1]:993", 143), ("::1".to_string(), 993));
        assert_eq!(goa::host_and_port("[2001:db8::1]", 993), ("2001:db8::1".to_string(), 993));
        assert_eq!(goa::host_and_port("imap.gmail.com:993", 143), ("imap.gmail.com".to_string(), 993));
        assert_eq!(goa::host_and_port("imap.gmail.com", 993), ("imap.gmail.com".to_string(), 993));
    }

    #[test]
    fn account_color_class_assigns_icloud_blue_and_gmail_green() {
        assert_eq!(account_color_class("iCloud"), "hato-acct-0");
        assert_eq!(account_color_class("you@icloud.com"), "hato-acct-0");
        assert_eq!(account_color_class("Gmail"), "hato-acct-1");
        assert_eq!(account_color_class("Work"), account_color_class("work"));
    }

    #[test]
    fn collect_gtk_args_strips_demo_flags_and_preserves_mailto_uris() {
        let args: Vec<String> = vec![
            "hato".into(),
            "--demo".into(),
            "--open-first".into(),
            "MAILTO:alex@icloud.com?subject=Hello".into(),
            "https://ignored.example".into(),
        ];
        assert_eq!(
            collect_gtk_args(&args),
            vec!["hato", "MAILTO:alex@icloud.com?subject=Hello"]
        );
    }
}
