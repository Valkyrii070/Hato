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
mod secrets;
mod settings;
mod watch;
mod worker;

use adw::prelude::*;
use gtk::{gdk, gio, glib, pango};
use hato_engine::{
    flush_outbox, sync_folder, sync_inbox, Account, Action, Draft, MessageBody, MessageSummary, OutboxItem, Role,
    Store,
};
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
struct Group {
    count: usize,
    unread: bool,
    flagged: bool,
    has_attachments: bool,
}

/// Unique key for a message row in the list (`account`, `folder`, `uid`).
type MsgKey = (String, String, u32);

fn msg_key(m: &MessageSummary) -> MsgKey {
    (m.account.clone(), m.folder.clone(), m.uid)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BulkAction {
    MarkRead,
    MarkUnread,
    Archive,
    Junk,
    Delete,
}

fn bulk_undo_label(kind: BulkAction, conversations: usize, permanent: bool) -> String {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListFilter {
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
    app: adw::Application,
    pub(crate) settings: RefCell<Settings>,
    /// Passwords typed this session, by account name.
    pub(crate) passwords: RefCell<HashMap<String, String>>,
    /// Accounts whose saved password the server has refused.
    rejected: RefCell<HashSet<String>>,
    pub(crate) window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    sync_button: gtk::Button,
    pub(crate) view: RefCell<View>,
    search: RefCell<String>,
    filter: Cell<ListFilter>,
    filter_bar: gtk::Box,
    filter_all_btn: gtk::ToggleButton,
    /// One entry per row: the newest message of each conversation.
    messages: RefCell<Vec<MessageSummary>>,
    groups: RefCell<Vec<Group>>,
    drafts: RefCell<Vec<Draft>>,
    server_drafts: RefCell<Vec<MessageSummary>>,
    outbox: RefCell<Vec<OutboxItem>>,
    /// The folder the open conversation was opened from.
    thread_base: RefCell<String>,
    /// Set once the user has agreed to delete from the Trash for good.
    confirmed_forever: Cell<bool>,
    older_button: gtk::Button,
    server_search_button: gtk::Button,
    remote_results: RefCell<(String, Vec<MessageSummary>)>,
    /// Accounts whose inbox is being watched for instant delivery.
    watching: RefCell<HashMap<String, watch::Watcher>>,
    changed: async_channel::Sender<String>,
    move_button: gtk::MenuButton,
    move_list: gtk::ListBox,
    /// The message in the reading pane, and the conversation it belongs to.
    current: RefCell<Option<MessageSummary>>,
    thread: RefCell<Vec<MessageSummary>>,
    /// Set while lists are being rebuilt, so selection signals are ignored.
    busy: Cell<bool>,
    syncing: Cell<bool>,
    /// Maximum messages loaded into the list view; grows as Load Older Mail fetches more.
    list_limit: Cell<u32>,
    last_check: Cell<i64>,
    /// Remote pictures were allowed for the message being shown.
    pictures_allowed: Cell<bool>,
    /// Multi-select mode for bulk conversation actions.
    select_mode: Cell<bool>,
    selected: RefCell<HashSet<MsgKey>>,
    select_button: gtk::ToggleButton,
    select_bar: gtk::ActionBar,
    select_count: gtk::Label,
    select_actions: gtk::Box,
    /// Monotonic token counter for pending sends and print operations.
    next_token: Cell<u64>,
    /// Pending Undo-Send flush hooks so closing Hato saves them to Outbox.
    pending_sends: RefCell<HashMap<u64, Rc<dyn Fn()>>>,
    /// Offscreen WebViews kept alive while PrintOperations run.
    print_webs: RefCell<HashMap<u64, webkit::WebView>>,
    /// Session-local RSVP choices sent for calendar invitations.
    rsvp_states: RefCell<HashMap<MsgKey, hato_engine::RsvpStatus>>,

    nav: gtk::ListBox,
    nav_views: RefCell<Vec<Option<View>>>,
    nav_counts: RefCell<Vec<(View, gtk::Label)>>,
    search_entry: gtk::SearchEntry,
    list: gtk::ListBox,
    list_title: adw::WindowTitle,
    split: adw::NavigationSplitView,
    stack: gtk::Stack,
    subject: gtk::Label,
    thread_meta: gtk::Label,
    thread_before_scroll: gtk::ScrolledWindow,
    thread_before: gtk::Box,
    thread_after_scroll: gtk::ScrolledWindow,
    thread_after: gtk::Box,
    avatar: adw::Avatar,
    from: gtk::Label,
    msg_star: gtk::Image,
    meta: gtk::Label,
    msg_date: gtk::Label,
    invite_box: gtk::Box,
    files: gtk::FlowBox,
    pictures_bar: gtk::Box,
    body_stack: gtk::Stack,
    body: gtk::Label,
    web: webkit::WebView,
    quick_reply: gtk::Entry,
    read_menu: gio::Menu,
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

pub(crate) fn human_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} KB", (bytes + 512) / 1024)
    } else {
        format!("{bytes} bytes")
    }
}

fn db_path() -> PathBuf {
    if let Ok(p) = std::env::var("HATO_DB") {
        return PathBuf::from(p);
    }
    glib::user_data_dir().join("hato").join("hato.db")
}

fn unix_now() -> i64 {
    glib::DateTime::now_local().map(|t| t.to_unix()).unwrap_or(0)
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

fn kotori_installed() -> bool {
    static FOUND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FOUND.get_or_init(|| {
        if glib::find_program_in_path("kotori").is_some() {
            return true;
        }
        let mut dirs = vec![glib::user_data_dir().join("applications")];
        for dir in glib::system_data_dirs() {
            dirs.push(dir.join("applications"));
        }
        dirs.into_iter().any(|dir| {
            std::fs::read_dir(dir)
                .ok()
                .map(|entries| {
                    entries.flatten().any(|e| {
                        let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                        name.ends_with(".desktop") && name.contains("kotori")
                    })
                })
                .unwrap_or(false)
        })
    })
}

fn calendar_datetime_glib(dt: &hato_engine::CalendarDateTime) -> Option<glib::DateTime> {
    if dt.utc && !dt.all_day {
        glib::DateTime::from_unix_utc(dt.to_unix_utc())
            .ok()
            .and_then(|t| t.to_local().ok())
    } else {
        glib::DateTime::from_local(
            dt.year,
            dt.month as i32,
            dt.day as i32,
            dt.hour as i32,
            dt.minute as i32,
            dt.second as f64,
        )
        .ok()
    }
}

fn calendar_tile_parts(dt: &hato_engine::CalendarDateTime) -> (String, String, String) {
    if let Some(t) = calendar_datetime_glib(dt) {
        let month = t.format("%b").map(|s| s.to_string().to_ascii_uppercase()).unwrap_or_default();
        let day = t.format("%-e").map(|s| s.to_string()).unwrap_or_default();
        let wday = t.format("%a").map(|s| s.to_string()).unwrap_or_default();
        return (month, day, wday);
    }
    const MONTHS: [&str; 12] = ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"];
    let month = MONTHS.get(dt.month.saturating_sub(1) as usize).copied().unwrap_or("CAL");
    (month.to_string(), dt.day.to_string(), String::new())
}

fn format_invite_when(
    start: &hato_engine::CalendarDateTime,
    end: Option<&hato_engine::CalendarDateTime>,
) -> String {
    let Some(s) = calendar_datetime_glib(start) else {
        return format!("{:04}-{:02}-{:02}", start.year, start.month, start.day);
    };
    let date_part = s.format("%a, %b %-e").map(|v| v.to_string()).unwrap_or_default();
    if start.all_day {
        if let Some(e) = end.and_then(calendar_datetime_glib) {
            // RFC 5545 all-day DTEND is exclusive (e.g. 25..27 is Dec 25 – Dec 26).
            if let Ok(last) = e.add_days(-1) {
                if last.year() != s.year() || last.day_of_year() != s.day_of_year() {
                    let end_part = last.format("%a, %b %-e").map(|v| v.to_string()).unwrap_or_default();
                    return format!("{date_part} – {end_part}  ·  All day");
                }
            }
        }
        return format!("{date_part}  ·  All day");
    }
    let start_time = s.format("%-I:%M %p").map(|v| v.to_string()).unwrap_or_default();
    let Some(e) = end.and_then(calendar_datetime_glib) else {
        return format!("{date_part}  ·  {start_time}");
    };
    let same_day = s.year() == e.year() && s.day_of_year() == e.day_of_year();
    if same_day {
        let same_half = (s.hour() < 12) == (e.hour() < 12);
        let s_str = if same_half {
            s.format("%-I:%M").map(|v| v.to_string()).unwrap_or(start_time)
        } else {
            start_time
        };
        let e_str = e.format("%-I:%M %p").map(|v| v.to_string()).unwrap_or_default();
        format!("{date_part}  ·  {s_str} – {e_str}")
    } else {
        let e_full = e.format("%a, %b %-e, %-I:%M %p").map(|v| v.to_string()).unwrap_or_default();
        format!("{date_part}, {start_time} – {e_full}")
    }
}

fn is_calendar_attachment(info: &hato_engine::AttachmentInfo) -> bool {
    let mime = info.mime.to_ascii_lowercase();
    mime.starts_with("text/calendar")
        || mime.starts_with("application/ics")
        || info.name.to_ascii_lowercase().ends_with(".ics")
}

fn who(m: &MessageSummary) -> &str {
    if m.from_name.is_empty() {
        &m.from_addr
    } else {
        &m.from_name
    }
}

/// Finds the end index (past `>`) of an HTML tag starting at `start`,
/// respecting single- and double-quoted attribute values.
fn find_tag_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return i + 1,
            None => {}
        }
        i += 1;
    }
    bytes.len()
}

/// Strips dangerous HTML elements (such as `<meta http-equiv="refresh">`,
/// `<base>`, `<link>`, `<script>`, `<iframe>`, `<object>`, `<embed>`,
/// `<applet>`) and outer document wrappers (`<!DOCTYPE>`, `<html>`, `<head>`,
/// `<body>`) so the email sits safely inside one strict CSP wrapper.
fn sanitize_email_html(html: &str) -> String {
    const BLOCK_TAGS: &[&str] = &["script", "iframe", "object", "applet"];
    const STRIP_TAGS: &[&str] = &["meta", "base", "link", "embed", "html", "head", "body"];

    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Strip HTML comments (which could smuggle conditional tags in weird parsers).
            if bytes[i..].starts_with(b"<!--") {
                if let Some(rel) = html[i + 4..].find("-->") {
                    i = i + 4 + rel + 3;
                    continue;
                }
                break;
            }
            // Strip <!DOCTYPE ...>
            if bytes[i..].len() >= 9 && bytes[i..i + 9].eq_ignore_ascii_case(b"<!doctype") {
                i = find_tag_end(bytes, i);
                continue;
            }
            let mut j = i + 1;
            let closing = if j < bytes.len() && bytes[j] == b'/' {
                j += 1;
                true
            } else {
                false
            };
            let name_start = j;
            while j < bytes.len() && bytes[j].is_ascii_alphanumeric() {
                j += 1;
            }
            let name = html[name_start..j].to_ascii_lowercase();
            let valid_delim = j >= bytes.len() || !bytes[j].is_ascii_alphabetic();
            if valid_delim && !name.is_empty() {
                if !closing && BLOCK_TAGS.contains(&name.as_str()) {
                    let tag_end = find_tag_end(bytes, i);
                    // Skip until matching </tag> (or EOF if unclosed).
                    let close_needle = format!("</{name}");
                    let rest_lower = html[tag_end..].to_ascii_lowercase();
                    if let Some(rel) = rest_lower.find(&close_needle) {
                        i = find_tag_end(bytes, tag_end + rel);
                    } else {
                        i = bytes.len();
                    }
                    continue;
                }
                if STRIP_TAGS.contains(&name.as_str()) || (closing && BLOCK_TAGS.contains(&name.as_str())) {
                    i = find_tag_end(bytes, i);
                    continue;
                }
            }
        }
        let ch = html[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Wraps a message's HTML so that it cannot run scripts, redirect via
/// meta-refresh, or fetch anything from the internet, except pictures once
/// they have been allowed.
fn safe_page(html: &str, pictures: bool) -> String {
    let img = if pictures { "img-src data: cid: https: http:;" } else { "img-src data: cid:;" };
    let cleaned = sanitize_email_html(html);
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
         base-uri 'none'; form-action 'none'; style-src 'unsafe-inline'; {img}\">\
         <meta name=\"color-scheme\" content=\"light\">\
         <style>body{{font-family:sans-serif;font-size:15px;color:#1c1c1e;background:#ffffff;\
         margin:0;padding:16px 18px;overflow-wrap:anywhere}}\
         img{{max-width:100%;height:auto}}</style></head><body>{cleaned}</body></html>"
    )
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Builds a print-ready HTML document containing the message headers and body,
/// wrapped under the same strict CSP as `safe_page`.
fn printable_page(m: &MessageSummary, body: Option<&MessageBody>, pictures: bool) -> String {
    let img = if pictures { "img-src data: cid: https: http:;" } else { "img-src data: cid:;" };
    let subject = escape_html(if m.subject.is_empty() { "(No subject)" } else { &m.subject });
    let from = if m.from_name.is_empty() {
        escape_html(&m.from_addr)
    } else if m.from_addr.is_empty() {
        escape_html(&m.from_name)
    } else {
        format!("{} &lt;{}&gt;", escape_html(&m.from_name), escape_html(&m.from_addr))
    };
    let to_line = if m.to.trim().is_empty() {
        String::new()
    } else {
        format!("<div><strong>To:</strong> {}</div>", escape_html(&m.to))
    };
    let date = escape_html(&long_date(m.date));
    let content = match body {
        Some(MessageBody { html: Some(html), raw, .. }) if !html.trim().is_empty() => {
            let inlined = hato_engine::html_with_inline_images(raw, html);
            sanitize_email_html(&inlined)
        }
        Some(b) => format!(
            "<pre style=\"white-space:pre-wrap;font-family:sans-serif;font-size:14px;margin:0\">{}</pre>",
            escape_html(b.text.trim_end())
        ),
        None => "<p><em>Message body has not been downloaded.</em></p>".into(),
    };
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
         base-uri 'none'; form-action 'none'; style-src 'unsafe-inline'; {img}\">\
         <meta name=\"color-scheme\" content=\"light\">\
         <style>body{{font-family:sans-serif;font-size:14px;color:#111;margin:20px;overflow-wrap:anywhere}}\
         h1{{font-size:20px;margin:0 0 8px 0}}.hdr{{font-size:12px;color:#444;line-height:1.5;margin-bottom:14px;padding-bottom:10px;border-bottom:1px solid #ccc}}\
         img{{max-width:100%;height:auto}}</style></head><body>\
         <h1>{subject}</h1>\
         <div class=\"hdr\"><div><strong>From:</strong> {from}</div>{to_line}<div><strong>Date:</strong> {date}</div></div>\
         {content}</body></html>"
    )
}

/// True when `uri` is the internal `about:blank` document loaded by `load_html`.
fn is_allowed_internal_navigation(uri: &str) -> bool {
    uri.eq_ignore_ascii_case("about:blank")
}

/// True when `uri` uses an allowed external scheme (`http:`, `https:`, `mailto:`).
fn is_allowed_external_uri(uri: &str) -> bool {
    let lower = uri.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

fn has_remote_pictures(html: &str) -> bool {
    // Normalize whitespace so `src = "https://..."` and `url( https://... )` match.
    let compact: String = html
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    [
        "src=\"http",
        "src='http",
        "src=http",
        "src=\"//",
        "src='//",
        "src=//",
        "srcset=\"http",
        "srcset='http",
        "srcset=http",
        "srcset=\"//",
        "srcset='//",
        "url(http",
        "url(\"http",
        "url('http",
        "url(//",
        "url(\"//",
        "url('//",
        "background=\"http",
        "background='http",
        "background=http",
        "background=\"//",
        "background='//",
    ]
    .iter()
    .any(|p| compact.contains(p))
}

impl Ui {
    pub(crate) fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    pub(crate) fn add_toast(&self, toast: adw::Toast) {
        self.toasts.add_toast(toast);
    }

    fn take_token(&self) -> u64 {
        let token = self.next_token.get().wrapping_add(1);
        self.next_token.set(token);
        token
    }

    pub(crate) fn register_pending_send(&self, flush: Rc<dyn Fn()>) -> u64 {
        let token = self.take_token();
        self.pending_sends.borrow_mut().insert(token, flush);
        token
    }

    pub(crate) fn unregister_pending_send(&self, token: u64) {
        self.pending_sends.borrow_mut().remove(&token);
    }

    fn flush_pending_sends(&self) {
        let pending = std::mem::take(&mut *self.pending_sends.borrow_mut());
        for (_, flush) in pending {
            flush();
        }
    }

    pub(crate) fn body_of(&self, m: &MessageSummary) -> Option<MessageBody> {
        self.store.body_of(m).ok().flatten()
    }

    // ----- signing in -----

    /// Calls `then` with what the account signs in with: a token from GNOME
    /// Settings, or its password from this session, the keyring, or (when
    /// `interactive`) a prompt. `None` means there is nothing to sign in with.
    pub(crate) fn credential(
        self: &Rc<Self>,
        account: &Account,
        interactive: bool,
        over: Option<gtk::Widget>,
        then: impl FnOnce(Option<String>) + 'static,
    ) {
        let then: Box<dyn FnOnce(Option<String>)> = Box::new(then);
        if account.oauth {
            let (host, user) = (account.host.clone(), account.username.clone());
            let ui = self.clone();
            worker::run_plain(
                move |_rt| goa::token(&host, &user),
                move |result| match result.and_then(|r| r) {
                    Ok(token) => then(Some(token)),
                    Err(why) => {
                        if interactive {
                            ui.toast(&why);
                        }
                        then(None);
                    }
                },
            );
            return;
        }
        if let Some(p) = self.passwords.borrow().get(&account.name).cloned() {
            then(Some(p));
            return;
        }
        let ui = self.clone();
        let account = account.clone();
        let for_keyring = account.clone();
        let ask = move |then: Box<dyn FnOnce(Option<String>)>| {
            if interactive {
                ui.ask_password(&account, over, then);
            } else {
                then(None);
            }
        };
        if self.settings.borrow().keyring && !self.rejected.borrow().contains(&for_keyring.name) {
            let ui = self.clone();
            let name = for_keyring.name.clone();
            let a = for_keyring;
            worker::run_plain(
                move |rt| rt.block_on(secrets::lookup(&a)),
                move |result| match result.and_then(|r| r) {
                    Ok(Some(p)) => {
                        ui.passwords.borrow_mut().insert(name, p.clone());
                        then(Some(p));
                    }
                    _ => ask(then),
                },
            );
        } else {
            ask(then);
        }
    }

    /// Asks for a password in a dialog over `over`, or over the main window.
    fn ask_password(
        self: &Rc<Self>,
        account: &Account,
        over: Option<gtk::Widget>,
        then: Box<dyn FnOnce(Option<String>)>,
    ) {
        let keyring = self.settings.borrow().keyring;
        let entry = gtk::PasswordEntry::builder()
            .show_peek_icon(true)
            .activates_default(true)
            .build();
        entry.update_property(&[gtk::accessible::Property::Label("Password")]);
        let dialog = adw::AlertDialog::builder()
            .heading(format!("Password for {}", account.name))
            .body(format!(
                "Signing in as {} on {}. {}",
                account.username,
                account.host,
                if keyring {
                    "The password is kept in your keyring."
                } else {
                    "Hato keeps the password until you close it, and never writes it to disk."
                }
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
        let account = account.clone();
        let then = RefCell::new(Some(then));
        dialog.connect_response(None, move |_, response| {
            let Some(then) = then.borrow_mut().take() else { return };
            let password = entry.text().to_string();
            if response != "connect" || password.is_empty() {
                then(None);
                return;
            }
            ui.passwords.borrow_mut().insert(account.name.clone(), password.clone());
            ui.rejected.borrow_mut().remove(&account.name);
            then(Some(password));
        });
        match over {
            Some(widget) => dialog.present(Some(&widget)),
            None => dialog.present(Some(&self.window)),
        }
    }

    /// Persists a password to the desktop keyring only after the server has
    /// accepted it, so a mistyped password never overwrites a saved one.
    pub(crate) fn save_verified_secret(self: &Rc<Self>, account: &Account, secret: &str) {
        if !self.settings.borrow().keyring || account.oauth {
            return;
        }
        let (a, p) = (account.clone(), secret.to_string());
        let ui = self.clone();
        worker::run_plain(
            move |rt| rt.block_on(secrets::save(&a, &p)),
            move |r| {
                if r.and_then(|r| r).is_err() {
                    ui.toast("The password could not be saved in the keyring");
                }
            },
        );
    }

    /// Evicts a refused password from the session cache so the user is asked
    /// again next time instead of retrying bad credentials.
    pub(crate) fn mark_sign_in_rejected(&self, account: &Account) {
        hato_engine::close_pooled_sessions(account);
        if !account.oauth {
            self.passwords.borrow_mut().remove(&account.name);
            self.rejected.borrow_mut().insert(account.name.clone());
        }
    }

    /// Collects what each account signs in with, one at a time. Accounts
    /// with nothing to sign in with are left out.
    #[allow(clippy::type_complexity)]
    fn credentials(
        self: &Rc<Self>,
        mut accounts: Vec<Account>,
        interactive: bool,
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
        self.credential(&account, interactive, None, move |secret| {
            if let Some(secret) = secret {
                have.push((this, secret));
            }
            ui.credentials(accounts, interactive, have, then);
        });
    }

    // ----- syncing -----

    /// Checks for mail because the user asked.
    pub(crate) fn sync(self: &Rc<Self>) {
        self.sync_with(true);
    }

    /// Syncs with the servers. Queued actions go out first. When not
    /// `interactive` it never asks for anything and stays quiet unless new
    /// mail arrives.
    fn sync_with(self: &Rc<Self>, interactive: bool) {
        let Some(db) = self.db.clone() else {
            if interactive {
                self.toast("Sample mail cannot be synced");
            }
            return;
        };
        if self.syncing.get() {
            return;
        }
        let mut accounts = self.store.accounts().unwrap_or_default();
        if interactive {
            if let View::Account(name) = &*self.view.borrow() {
                accounts.retain(|a| &a.name == name);
            }
        }
        if accounts.is_empty() {
            if interactive {
                self.toast("There are no accounts to check yet");
            }
            return;
        }
        self.syncing.set(true);
        self.last_check.set(unix_now());
        let ui = self.clone();
        self.credentials(
            accounts,
            interactive,
            Vec::new(),
            Box::new(move |signed_in| {
                if signed_in.is_empty() {
                    ui.syncing.set(false);
                    return;
                }
                ui.sync_button.set_sensitive(false);
                if interactive {
                    ui.list_title.set_subtitle("Checking for mail…");
                }
                let ui2 = ui.clone();
                worker::run(
                    db,
                    move |store, rt| {
                        signed_in
                            .into_iter()
                            .map(|(account, mut secret)| {
                                // Mail written offline goes out first.
                                let mut out = rt.block_on(flush_outbox(store, &account, &secret)).unwrap_or_default();
                                let mut res = rt.block_on(sync_inbox(store, &account, &secret));
                                // If an OAuth access token expired mid-session, fetch a fresh
                                // token from GNOME Online Accounts and retry once.
                                if account.oauth && matches!(res, Err(hato_engine::Error::SignIn(_))) {
                                    hato_engine::close_pooled_sessions(&account);
                                    if let Ok(fresh) = goa::token(&account.host, &account.username) {
                                        secret = fresh;
                                        let retry_out =
                                            rt.block_on(flush_outbox(store, &account, &secret)).unwrap_or_default();
                                        out.sent += retry_out.sent;
                                        out.refused += retry_out.refused;
                                        res = rt.block_on(sync_inbox(store, &account, &secret));
                                    }
                                }
                                let r = res.map_err(|e| (matches!(e, hato_engine::Error::SignIn(_)), plain(&e)));
                                (account, secret, out, r)
                            })
                            .collect::<Vec<_>>()
                    },
                    move |results| {
                        ui2.syncing.set(false);
                        ui2.sync_button.set_sensitive(true);
                        let mut new = 0;
                        let mut undone = 0;
                        let mut problems: Vec<String> = Vec::new();
                        let (mut out_sent, mut out_refused) = (0, 0);
                        match results {
                            Ok(results) => {
                                for (account, secret, out, r) in results {
                                    out_sent += out.sent;
                                    out_refused += out.refused;
                                    match r {
                                        Ok(r) => {
                                            new += r.added;
                                            undone += r.actions_failed;
                                            ui2.save_verified_secret(&account, &secret);
                                            ui2.watch(&account, secret);
                                        }
                                        Err((sign_in, why)) => {
                                            if sign_in {
                                                ui2.mark_sign_in_rejected(&account);
                                            }
                                            problems.push(format!("{}: {why}", account.name));
                                        }
                                    }
                                }
                            }
                            Err(why) => problems.push(why),
                        }
                        ui2.rebuild_nav();
                        if new > 0 {
                            ui2.notify(new);
                        }
                        if out_refused > 0 {
                            ui2.toast("A message in the Outbox was refused by the server. Open the Outbox to see why");
                        } else if out_sent == 1 {
                            ui2.toast("The message waiting in the Outbox was sent");
                        } else if out_sent > 1 {
                            ui2.toast(&format!("{out_sent} messages waiting in the Outbox were sent"));
                        }
                        if let Some(p) = problems.first() {
                            if interactive {
                                ui2.toast(p);
                            }
                            return;
                        }
                        if (!interactive && new == 0) || out_sent > 0 || out_refused > 0 {
                            return;
                        }
                        if undone > 0 {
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

    /// Starts instant delivery for an account that has just signed in.
    fn watch(&self, account: &Account, secret: String) {
        if self.db.is_none() {
            return;
        }
        let mut watching = self.watching.borrow_mut();
        let running = watching.get(&account.name).map(|w| w.is_running()).unwrap_or(false);
        if !running {
            if let Some(watcher) = watch::start(account.clone(), secret, self.changed.clone()) {
                watching.insert(account.name.clone(), watcher);
            }
        }
    }

    /// Stops instant delivery for an account that is being removed.
    pub(crate) fn unwatch(&self, name: &str) {
        if let Some(watcher) = self.watching.borrow_mut().remove(name) {
            watcher.stop();
        }
    }

    /// Brings the folder being looked at in step with the server.
    fn sync_open_folder(self: &Rc<Self>) {
        if self.syncing.get() {
            return;
        }
        let View::Folder(name, folder) = self.view.borrow().clone() else { return };
        let (Some(db), Ok(Some(account))) = (self.db.clone(), self.store.account(&name)) else { return };
        self.syncing.set(true);
        let ui = self.clone();
        self.credential(&account.clone(), true, None, move |secret| {
            let Some(secret) = secret else {
                ui.syncing.set(false);
                return;
            };
            ui.sync_button.set_sensitive(false);
            ui.list_title.set_subtitle("Checking…");
            let ui2 = ui.clone();
            let wanted = View::Folder(name, folder.clone());
            let acct = account.clone();
            let secret_copy = secret.clone();
            worker::run(
                db,
                move |store, rt| {
                    // Changes made elsewhere go out first, so mail just moved
                    // here is here.
                    if store.pending_count(&account).unwrap_or(0) > 0 {
                        let _ = rt.block_on(sync_inbox(store, &account, &secret));
                    }
                    rt.block_on(sync_folder(store, &account, &secret, &folder))
                        .map(|_| ())
                        .map_err(|e| (matches!(e, hato_engine::Error::SignIn(_)), plain(&e)))
                },
                move |result| {
                    ui2.syncing.set(false);
                    ui2.sync_button.set_sensitive(true);
                    match result {
                        Ok(Ok(())) => ui2.save_verified_secret(&acct, &secret_copy),
                        Ok(Err((sign_in, why))) => {
                            if sign_in {
                                ui2.mark_sign_in_rejected(&acct);
                            }
                            ui2.toast(&why);
                        }
                        Err(why) => ui2.toast(&why),
                    }
                    if *ui2.view.borrow() == wanted {
                        ui2.refresh();
                    }
                },
            );
        });
    }

    /// Tells the desktop about new mail when Hato is not the window in front.
    fn notify(&self, new: u32) {
        if !self.settings.borrow().notify || self.window.is_active() {
            return;
        }
        let newest = self.store.all_inboxes(1).unwrap_or_default();
        let note = match (new, newest.first()) {
            (1, Some(m)) => {
                let n = gio::Notification::new(who(m));
                n.set_body(Some(&m.subject));
                n
            }
            _ => {
                let n = gio::Notification::new(&format!("{new} new messages"));
                if let Some(m) = newest.first() {
                    n.set_body(Some(&format!("Newest from {}", who(m))));
                }
                n
            }
        };
        note.set_default_action("app.show");
        self.app.send_notification(Some("new-mail"), &note);
    }

    // ----- the list -----

    fn now(&self) -> glib::DateTime {
        glib::DateTime::now_local().expect("the system clock is readable")
    }

    /// The rows to show: one per conversation when that is switched on.
    fn load(&self) -> (Vec<MessageSummary>, Vec<Group>) {
        let search = self.search.borrow().clone();
        let view = self.view.borrow().clone();
        let searching = !search.trim().is_empty();
        let limit = self.list_limit.get().max(1000);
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
                View::Unread => self.store.unread_inboxes(limit),
                View::Flagged => self.store.flagged_inboxes(limit),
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
                    if have.insert((m.account.clone(), m.folder.clone(), m.uid)) {
                        all.push(m.clone());
                    }
                }
                all.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| b.uid.cmp(&a.uid)));
            }
        }
        let wanted = all.into_iter().filter(|m| match &view {
            // A search from the inboxes looks in every folder.
            View::AllInboxes => searching || m.folder == "INBOX",
            View::Unread => !m.seen && m.folder == "INBOX",
            View::Flagged => m.flagged && m.folder == "INBOX",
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

    fn row(
        self: &Rc<Self>,
        m: &MessageSummary,
        g: Group,
        now: &glib::DateTime,
        sent_folders: &HashMap<String, String>,
        show_acct_dot: bool,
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
        avatar.set_valign(gtk::Align::Center);

        let sender = gtk::Label::builder()
            .label(&display_who)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(if g.unread { vec!["hato-sender"] } else { vec!["hato-sender", "read"] })
            .build();
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        top.append(&sender);
        if g.count > 1 {
            let count = gtk::Label::builder()
                .label(g.count.to_string())
                .tooltip_text(format!("{} messages in this conversation", g.count))
                .css_classes(["hato-thread-count", "numeric"])
                .build();
            top.append(&count);
        }
        if g.has_attachments {
            let clip = gtk::Image::from_icon_name("mail-attachment-symbolic");
            clip.add_css_class("dim-label");
            clip.set_tooltip_text(Some("Has attachments"));
            top.append(&clip);
        }
        if g.flagged {
            let star = gtk::Image::from_icon_name("starred-symbolic");
            star.add_css_class("hato-star");
            star.set_tooltip_text(Some("Flagged"));
            top.append(&star);
        }
        if show_acct_dot {
            top.append(&account_dot(&m.account));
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
        text.set_hexpand(true);
        text.append(&top);
        text.append(&subject);
        text.append(&preview);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        if self.select_mode.get() {
            let key = msg_key(m);
            let check = gtk::CheckButton::builder()
                .active(self.selected.borrow().contains(&key))
                .valign(gtk::Align::Center)
                .build();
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
        row.append(&dot);
        row.append(&avatar);
        row.append(&text);
        row
    }

    fn sent_folders_map(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for a in self.store.accounts().unwrap_or_default() {
            if let Ok(Some(sent)) = self.store.folder_with_role(&a, Role::Sent) {
                out.insert(a.name, sent);
            }
        }
        out
    }

    fn is_sent_folder(&self, account: &str, folder: &str) -> bool {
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

    fn outbox_row(&self, item: &OutboxItem, now: &glib::DateTime) -> gtk::Box {
        let d = Draft {
            to: item.message.to.join(", "),
            subject: item.message.subject.clone(),
            body: match &item.error {
                Some(why) => format!("Not sent: {why}"),
                None => "Waiting for a connection".to_string(),
            },
            updated: item.created,
            ..Draft::default()
        };
        self.draft_row(&d, now)
    }

    fn draft_row(&self, d: &Draft, now: &glib::DateTime) -> gtk::Box {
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
        let show_acct_dot = matches!(&*self.view.borrow(), View::AllInboxes | View::Unread | View::Flagged)
            && self.store.accounts().map(|a| a.len() > 1).unwrap_or(false);
        for (m, g) in messages.iter().zip(&groups) {
            self.list.append(&self.row(m, *g, &now, &sent_folders, show_acct_dot));
        }
        let keep = self.current.borrow().as_ref().and_then(|c| {
            messages
                .iter()
                .position(|m| m.account == c.account && ((m.uid == c.uid && m.folder == c.folder) || m.thread_key == c.thread_key))
        });
        *self.messages.borrow_mut() = messages;
        *self.groups.borrow_mut() = groups;
        if !self.select_mode.get() {
            match keep {
                Some(i) => self.list.select_row(self.list.row_at_index(i as i32).as_ref()),
                None => {
                    // Keep the open message in the reading pane if it still exists in the
                    // store (for example, after opening an unread message in the Unread view
                    // or unflagging in Flagged); only clear when the message was actually
                    // removed, moved, or closed.
                    let still_exists = self.current.borrow().as_ref().is_some_and(|c| {
                        self.store
                            .account(&c.account)
                            .ok()
                            .flatten()
                            .and_then(|a| self.store.message_in(&a, &c.folder, c.uid).ok().flatten())
                            .is_some()
                    });
                    if still_exists {
                        self.list.unselect_all();
                    } else {
                        *self.current.borrow_mut() = None;
                        self.thread.borrow_mut().clear();
                        self.show_current();
                    }
                }
            }
        }
        self.busy.set(false);
        self.update_select_bar();
        self.update_titles();
    }

    /// The folders in view of which only the newer part has been brought in.
    fn partial_folders(&self) -> Vec<(Account, String)> {
        let accounts = self.store.accounts().unwrap_or_default();
        let wanted: Vec<(Account, String)> = match &*self.view.borrow() {
            View::AllInboxes => accounts.into_iter().map(|a| (a, "INBOX".to_string())).collect(),
            View::Account(name) => accounts.into_iter().filter(|a| &a.name == name).map(|a| (a, "INBOX".to_string())).collect(),
            View::Folder(name, folder) => {
                accounts.into_iter().filter(|a| &a.name == name).map(|a| (a, folder.clone())).collect()
            }
            _ => Vec::new(),
        };
        wanted
            .into_iter()
            .filter(|(a, folder)| {
                self.store
                    .folders(a)
                    .map(|f| f.iter().any(|f| &f.name == folder && f.partial))
                    .unwrap_or(false)
            })
            .collect()
    }

    /// Brings in the next thousand older messages of the folders in view.
    fn load_older(self: &Rc<Self>) {
        if self.syncing.get() {
            return;
        }
        let Some(db) = self.db.clone() else { return };
        let targets = self.partial_folders();
        let accounts: Vec<Account> = targets.iter().map(|t| t.0.clone()).collect();
        self.syncing.set(true);
        let ui = self.clone();
        self.credentials(
            accounts,
            true,
            Vec::new(),
            Box::new(move |signed_in| {
                if signed_in.is_empty() {
                    ui.syncing.set(false);
                    return;
                }
                ui.sync_button.set_sensitive(false);
                ui.older_button.set_sensitive(false);
                ui.older_button.set_label("Loading…");
                let ui2 = ui.clone();
                worker::run(
                    db,
                    move |store, rt| {
                        let mut added = 0;
                        let mut problem = None;
                        let mut verified: Vec<(Account, String)> = Vec::new();
                        let mut rejected: Vec<Account> = Vec::new();
                        for (account, secret) in signed_in {
                            for (_, folder) in targets.iter().filter(|t| t.0.name == account.name) {
                                match rt.block_on(hato_engine::load_older(store, &account, &secret, folder, 1000)) {
                                    Ok(n) => {
                                        added += n;
                                        verified.push((account.clone(), secret.clone()));
                                    }
                                    Err(e) => {
                                        if matches!(e, hato_engine::Error::SignIn(_)) {
                                            rejected.push(account.clone());
                                        }
                                        problem = Some(plain(&e));
                                    }
                                }
                            }
                        }
                        (added, problem, verified, rejected)
                    },
                    move |result| {
                        ui2.syncing.set(false);
                        ui2.sync_button.set_sensitive(true);
                        ui2.older_button.set_sensitive(true);
                        ui2.older_button.set_label("Load Older Mail");
                        match result {
                            Ok((added, problem, verified, rejected)) => {
                                for (a, s) in verified {
                                    ui2.save_verified_secret(&a, &s);
                                }
                                for a in rejected {
                                    ui2.mark_sign_in_rejected(&a);
                                }
                                if added > 0 {
                                    ui2.list_limit.set(ui2.list_limit.get().saturating_add(added.max(1000)));
                                }
                                ui2.refresh();
                                match (added, problem) {
                                    (_, Some(why)) => ui2.toast(&why),
                                    (0, None) => ui2.toast("There is no older mail"),
                                    (n, None) => ui2.toast(&format!("{n} older messages loaded")),
                                }
                            }
                            Err(why) => {
                                ui2.refresh();
                                ui2.toast(&why);
                            }
                        }
                    },
                );
            }),
        );
    }

    /// Searches the server via IMAP `UID SEARCH` for mail beyond the local window.
    fn search_on_server(self: &Rc<Self>) {
        let Some(db) = self.db.clone() else { return };
        let query = self.search.borrow().trim().to_string();
        if query.is_empty() || self.busy.get() {
            return;
        }
        let view = self.view.borrow().clone();
        let targets: Vec<(Account, String)> = match &view {
            View::Folder(name, folder) => self
                .store
                .account(name)
                .ok()
                .flatten()
                .map(|a| vec![(a, folder.clone())])
                .unwrap_or_default(),
            View::Account(name) => self
                .store
                .account(name)
                .ok()
                .flatten()
                .map(|a| vec![(a, "INBOX".to_string())])
                .unwrap_or_default(),
            View::AllInboxes | View::Unread | View::Flagged => self
                .store
                .accounts()
                .unwrap_or_default()
                .into_iter()
                .map(|a| (a, "INBOX".to_string()))
                .collect(),
            View::Drafts | View::Outbox => Vec::new(),
        };
        if targets.is_empty() {
            return;
        }
        let accounts: Vec<Account> = targets.iter().map(|(a, _)| a.clone()).collect();
        let folders: HashMap<String, String> = targets.into_iter().map(|(a, f)| (a.name, f)).collect();
        self.busy.set(true);
        self.server_search_button.set_sensitive(false);
        self.server_search_button.set_label("Searching Server…");
        let ui = self.clone();
        self.credentials(
            accounts,
            true,
            Vec::new(),
            Box::new(move |signed_in| {
                if signed_in.is_empty() {
                    ui.busy.set(false);
                    ui.server_search_button.set_sensitive(true);
                    ui.server_search_button.set_label("Search Server");
                    return;
                }
                let ui2 = ui.clone();
                let query2 = query.clone();
                worker::run(
                    db,
                    move |store, rt| {
                        let mut found = Vec::new();
                        let mut problem: Option<String> = None;
                        let mut verified: Vec<(Account, String)> = Vec::new();
                        let mut rejected: Vec<Account> = Vec::new();
                        for (account, secret) in signed_in {
                            let folder = folders
                                .get(&account.name)
                                .cloned()
                                .unwrap_or_else(|| "INBOX".to_string());
                            match rt.block_on(hato_engine::search_server(
                                store, &account, &secret, &folder, &query2, 100,
                            )) {
                                Ok(mut items) => {
                                    verified.push((account, secret));
                                    found.append(&mut items);
                                }
                                Err(e) => {
                                    if matches!(e, hato_engine::Error::SignIn(_)) {
                                        rejected.push(account);
                                    }
                                    problem = Some(plain(&e));
                                }
                            }
                        }
                        (found, problem, verified, rejected)
                    },
                    move |result| {
                        ui2.busy.set(false);
                        ui2.server_search_button.set_sensitive(true);
                        ui2.server_search_button.set_label("Search Server");
                        match result {
                            Ok((found, problem, verified, rejected)) => {
                                for (a, s) in verified {
                                    ui2.save_verified_secret(&a, &s);
                                }
                                for a in rejected {
                                    ui2.mark_sign_in_rejected(&a);
                                }
                                let count = found.len();
                                *ui2.remote_results.borrow_mut() = (query, found);
                                ui2.refresh();
                                match (count, problem) {
                                    (_, Some(why)) if count == 0 => ui2.toast(&why),
                                    (0, None) => ui2.toast("No matches found on the server"),
                                    (1, _) => ui2.toast("Found 1 match on the server"),
                                    (n, _) => ui2.toast(&format!("Found {n} matches on the server")),
                                }
                            }
                            Err(why) => ui2.toast(&why),
                        }
                    },
                );
            }),
        );
    }

    /// Drafts in the accounts' Drafts folders that were started elsewhere.
    fn drafts_elsewhere(&self) -> Vec<MessageSummary> {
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
    fn folder_in_view(&self) -> Option<(Account, hato_engine::Folder)> {
        let (name, folder) = match &*self.view.borrow() {
            View::Account(name) => (name.clone(), "INBOX".to_string()),
            View::Folder(name, folder) => (name.clone(), folder.clone()),
            _ => return None,
        };
        let account = self.store.account(&name).ok().flatten()?;
        let found = self.store.folders(&account).ok()?.into_iter().find(|f| f.name == folder)?;
        Some((account, found))
    }

    fn mark_all_read(self: &Rc<Self>) {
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

    fn empty_folder(self: &Rc<Self>) {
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
    fn ask_name(self: &Rc<Self>, heading: &str, start: &str, ok: &str, then: impl Fn(String) + 'static) {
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
    fn change_folders<W>(self: &Rc<Self>, account: Account, done: &'static str, next_view: Option<View>, work: W)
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
                ui.syncing.set(false);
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
                    ui2.syncing.set(false);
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

    fn new_folder(self: &Rc<Self>) {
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

    fn rename_folder(self: &Rc<Self>) {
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

    fn delete_folder(self: &Rc<Self>) {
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

    fn update_titles(&self) {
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
        let flagged_total = self.store.flagged_total().unwrap_or(0) as usize;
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
                View::Flagged => flagged_total,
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
            View::Unread => "Unread".to_string(),
            View::Flagged => "Flagged".to_string(),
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
        let mut add = |icon: &str, name: &str, view: View| {
            let (row, count) = nav_row(icon, name, 0);
            self.nav.append(&row);
            views.push(Some(view.clone()));
            counts.push((view, count));
        };
        add("mail-read-symbolic", "All Inboxes", View::AllInboxes);
        add("mail-unread-symbolic", "Unread", View::Unread);
        add("starred-symbolic", "Flagged", View::Flagged);
        add("document-edit-symbolic", "Drafts", View::Drafts);
        // The Outbox shows only while something is waiting in it.
        if self.store.outbox_count().unwrap_or(0) > 0 || *self.view.borrow() == View::Outbox {
            add("mail-send-symbolic", "Outbox", View::Outbox);
        }
        let accounts = self.store.accounts().unwrap_or_default();
        if !accounts.is_empty() {
            let head = gtk::Label::builder().label("Accounts").xalign(0.0).css_classes(["hato-section"]).build();
            let row = gtk::ListBoxRow::builder().child(&head).selectable(false).activatable(false).build();
            self.nav.append(&row);
            views.push(None);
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
        let at = views
            .iter()
            .position(|v| v.as_ref() == Some(&*self.view.borrow()))
            .unwrap_or(0);
        if at == 0 {
            *self.view.borrow_mut() = View::AllInboxes;
        }
        *self.nav_views.borrow_mut() = views;
        *self.nav_counts.borrow_mut() = counts;
        self.nav.select_row(self.nav.row_at_index(at as i32).as_ref());
        self.busy.set(false);
        self.refresh();
    }

    // ----- the reading pane -----

    /// Builds one compact clickable collapsed card for another message in the thread.
    fn collapsed_thread_card(self: &Rc<Self>, t: &MessageSummary, now: &glib::DateTime) -> gtk::Button {
        let from_me = self.is_sent_folder(&t.account, &t.folder);
        let name = if from_me { "You" } else { who(t) };
        let avatar = adw::Avatar::new(26, Some(name), true);
        let sender = gtk::Label::builder()
            .label(name)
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
    fn show_current(self: &Rc<Self>) {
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
    fn show_message(self: &Rc<Self>) {
        let Some(m) = self.current.borrow().clone() else { return };
        self.subject.set_label(&m.subject);
        self.avatar.set_text(Some(who(&m)));
        self.from.set_label(who(&m));
        self.msg_star.set_visible(m.flagged);
        self.meta.set_label(&if m.to.is_empty() {
            m.from_addr.clone()
        } else {
            format!("To: {}", m.to)
        });
        self.msg_date.set_label(&long_date(m.date));
        self.quick_reply
            .set_placeholder_text(Some(&format!("Reply to {}…", who(&m))));
        self.quick_reply.set_text("");

        self.set_flag_icon(m.flagged);
        let in_junk = self
            .store
            .account(&m.account)
            .ok()
            .flatten()
            .and_then(|a| self.store.folder_with_role(&a, Role::Junk).ok().flatten())
            .as_deref()
            == Some(self.thread_base.borrow().as_str());
        self.update_read_menu(m.seen, in_junk);
        self.pictures_allowed.set(self.settings.borrow().remote_images);

        let body = self.body_of(&m);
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
        self.files.set_visible(!infos.is_empty() || !remote_parts.is_empty());
        for info in infos {
            let inner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            inner.append(&gtk::Image::from_icon_name("mail-attachment-symbolic"));
            inner.append(&gtk::Label::new(Some(&format!("{}  ·  {}", info.name, human_size(info.size)))));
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
            let inner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            inner.append(&gtk::Image::from_icon_name("mail-attachment-symbolic"));
            inner.append(&gtk::Label::new(Some(&format!(
                "{}  ·  {}",
                part.name,
                human_size(part.size as usize)
            ))));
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
        let missing = body.is_none();
        self.show_body(body);
        if missing {
            self.fetch_current(m);
        }
    }

    /// Renders an inline Calendar Invitation card (Board 3) when the message
    /// carries a `text/calendar` `.ics` part.
    fn show_calendar_invite(self: &Rc<Self>, m: &MessageSummary, invite: Option<hato_engine::CalendarInvite>) {
        while let Some(child) = self.invite_box.first_child() {
            self.invite_box.remove(&child);
        }
        let Some(invite) = invite else {
            self.invite_box.set_visible(false);
            return;
        };

        let card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .css_classes(["hato-invite-card"])
            .build();

        // Top row: calendar date tile + event metadata + Open in Calendar/Kotori pill.
        let top = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(14)
            .valign(gtk::Align::Center)
            .build();

        let (month, day, wday) = calendar_tile_parts(&invite.start);
        let tile = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .overflow(gtk::Overflow::Hidden)
            .valign(gtk::Align::Start)
            .css_classes(["hato-cal-tile"])
            .build();
        tile.append(
            &gtk::Label::builder()
                .label(&month)
                .xalign(0.5)
                .css_classes(["hato-cal-month"])
                .build(),
        );
        tile.append(
            &gtk::Label::builder()
                .label(&day)
                .xalign(0.5)
                .css_classes(["hato-cal-day", "numeric"])
                .build(),
        );
        if !wday.is_empty() {
            tile.append(
                &gtk::Label::builder()
                    .label(&wday)
                    .xalign(0.5)
                    .css_classes(["hato-cal-wday"])
                    .build(),
            );
        }
        top.append(&tile);

        let organizer_label = invite
            .organizer_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(invite.organizer_email.as_deref())
            .unwrap_or_else(|| who(m));
        let eyebrow_text = match invite.method {
            hato_engine::CalendarMethod::Cancel => format!("Cancelled by {organizer_label}"),
            hato_engine::CalendarMethod::Reply => format!("Response from {}", who(m)),
            _ => format!("Invitation from {organizer_label}"),
        };
        let info_col = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .hexpand(true)
            .valign(gtk::Align::Center)
            .build();
        info_col.append(
            &gtk::Label::builder()
                .label(&eyebrow_text)
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::End)
                .css_classes(["hato-invite-eyebrow"])
                .build(),
        );
        info_col.append(
            &gtk::Label::builder()
                .label(&invite.summary)
                .xalign(0.0)
                .wrap(true)
                .css_classes(["hato-invite-title"])
                .build(),
        );
        info_col.append(
            &gtk::Label::builder()
                .label(format_invite_when(&invite.start, invite.end.as_ref()))
                .xalign(0.0)
                .wrap(true)
                .css_classes(["hato-invite-when"])
                .build(),
        );
        if let Some(loc) = &invite.location {
            let loc_row = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(5)
                .margin_top(2)
                .build();
            let pin = gtk::Image::from_icon_name("mark-location-symbolic");
            pin.set_pixel_size(13);
            loc_row.append(&pin);
            loc_row.append(
                &gtk::Label::builder()
                    .label(loc)
                    .xalign(0.0)
                    .ellipsize(pango::EllipsizeMode::End)
                    .css_classes(["hato-invite-loc"])
                    .build(),
            );
            info_col.append(&loc_row);
        }
        top.append(&info_col);

        let open_inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        open_inner.append(&gtk::Image::from_icon_name("x-office-calendar-symbolic"));
        let open_label = if kotori_installed() { "Open in Kotori" } else { "Open in Calendar" };
        open_inner.append(&gtk::Label::new(Some(open_label)));
        let open_btn = gtk::Button::builder()
            .child(&open_inner)
            .valign(gtk::Align::Start)
            .tooltip_text("Open this invitation in your calendar app")
            .css_classes(["hato-invite-open", "flat"])
            .build();
        {
            let ui = self.clone();
            let inv = invite.clone();
            open_btn.connect_clicked(move |_| ui.open_invite_in_calendar(&inv));
        }
        top.append(&open_btn);
        card.append(&top);

        // Status strip when cancelled, when a reply arrived, or after responding in this session.
        let chosen = self.rsvp_states.borrow().get(&msg_key(m)).copied();
        let status_info: Option<(&str, String)> = if invite.method == hato_engine::CalendarMethod::Cancel {
            Some(("window-close-symbolic", "This event has been cancelled.".to_string()))
        } else if let Some(st) = chosen {
            let icon = match st {
                hato_engine::RsvpStatus::Accepted => "emblem-ok-symbolic",
                hato_engine::RsvpStatus::Tentative => "dialog-question-symbolic",
                hato_engine::RsvpStatus::Declined => "window-close-symbolic",
            };
            Some((icon, format!("{} — response recorded for {organizer_label}.", st.label())))
        } else if invite.method == hato_engine::CalendarMethod::Reply {
            invite.attendee_status.as_deref().map(|stat| {
                let (icon, verb) = match stat {
                    "ACCEPTED" => ("emblem-ok-symbolic", "accepted"),
                    "TENTATIVE" => ("dialog-question-symbolic", "tentatively accepted"),
                    "DECLINED" => ("window-close-symbolic", "declined"),
                    _ => ("x-office-calendar-symbolic", "responded to"),
                };
                (icon, format!("{} {verb} this invitation.", who(m)))
            })
        } else {
            None
        };
        if let Some((icon_name, msg)) = status_info {
            let bar = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(8)
                .css_classes(["hato-invite-status"])
                .build();
            bar.append(&gtk::Image::from_icon_name(icon_name));
            bar.append(
                &gtk::Label::builder()
                    .label(&msg)
                    .xalign(0.0)
                    .wrap(true)
                    .hexpand(true)
                    .build(),
            );
            card.append(&bar);
        }

        // Accept / Maybe / Decline buttons for actionable invitations.
        if matches!(
            invite.method,
            hato_engine::CalendarMethod::Request | hato_engine::CalendarMethod::Publish
        ) {
            let buttons = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(8)
                .build();
            for (label, status) in [
                ("Accept", hato_engine::RsvpStatus::Accepted),
                ("Maybe", hato_engine::RsvpStatus::Tentative),
                ("Decline", hato_engine::RsvpStatus::Declined),
            ] {
                let highlighted = match chosen {
                    Some(st) => st == status,
                    None => status == hato_engine::RsvpStatus::Accepted,
                };
                let btn = gtk::Button::builder().label(label).build();
                if highlighted {
                    btn.add_css_class("suggested-action");
                    btn.add_css_class("pill");
                } else {
                    btn.add_css_class("hato-invite-btn");
                    btn.add_css_class("flat");
                }
                let ui = self.clone();
                let msg = m.clone();
                let inv = invite.clone();
                btn.connect_clicked(move |_| ui.send_calendar_rsvp(&msg, &inv, status));
                buttons.append(&btn);
            }
            card.append(&buttons);
        }

        self.invite_box.append(&card);
        self.invite_box.set_visible(true);
    }

    /// Saves the invitation `.ics` into Hato's cache folder and hands it to the
    /// desktop handler (Kotori, GNOME Calendar, etc.).
    fn open_invite_in_calendar(self: &Rc<Self>, invite: &hato_engine::CalendarInvite) {
        let dir = glib::user_cache_dir().join("hato").join("invites");
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.toast(&format!("Could not prepare invitation file: {e}"));
            return;
        }
        let stem: String = invite
            .summary
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .take(48)
            .collect();
        let stem = stem.trim_matches('-');
        let filename = format!("{}.ics", if stem.is_empty() { "invite" } else { stem });
        let path = dir.join(filename);
        if let Err(e) = std::fs::write(&path, invite.raw_ics.as_bytes()) {
            self.toast(&format!("Could not save invitation: {e}"));
            return;
        }
        let file = gio::File::for_path(&path);
        let launcher = gtk::FileLauncher::new(Some(&file));
        let ui = self.clone();
        launcher.launch(Some(&self.window), gio::Cancellable::NONE, move |res| {
            if let Err(e) = res {
                ui.toast(&format!("Could not open calendar app: {e}"));
            }
        });
    }

    /// Sends an RFC 6047 iTIP `METHOD:REPLY` RSVP email (queuing to Outbox if offline).
    fn send_calendar_rsvp(
        self: &Rc<Self>,
        m: &MessageSummary,
        invite: &hato_engine::CalendarInvite,
        status: hato_engine::RsvpStatus,
    ) {
        let key = msg_key(m);
        let Some(db) = self.db.clone() else {
            self.rsvp_states.borrow_mut().insert(key, status);
            self.show_calendar_invite(m, Some(invite.clone()));
            self.toast(&format!("Sample mail preview: marked as {}", status.label()));
            return;
        };
        let Some(account) = self.store.account(&m.account).ok().flatten() else {
            self.toast("Account not found");
            return;
        };
        let Some(smtp) = account.smtp.as_ref() else {
            self.toast("Sending is not set up for this account yet");
            return;
        };
        let out = hato_engine::Outgoing::calendar_reply(
            m,
            invite,
            &smtp.from_addr,
            &smtp.from_name,
            status,
            unix_now(),
        );
        if out.to.is_empty() {
            self.toast("Could not determine who to send the RSVP to");
            return;
        }
        let ui = self.clone();
        let m = m.clone();
        let invite = invite.clone();
        let acct = account.clone();
        self.credential(&account, true, None, move |secret| {
            let Some(password) = secret else { return };
            let ui2 = ui.clone();
            let acct_name = acct.name.clone();
            let m2 = m.clone();
            let inv2 = invite.clone();
            let now = unix_now();
            worker::run(
                db,
                move |store, rt| match rt.block_on(hato_engine::send_message(&acct, &password, &out)) {
                    Ok(_) => Ok(false),
                    Err(hato_engine::Error::Connect(_)) => {
                        store
                            .queue_outgoing(&acct.name, &out, now)
                            .map_err(|e| e.to_string())?;
                        Ok(true)
                    }
                    Err(e) => Err(plain(&e)),
                },
                move |res| match res.and_then(|r| r) {
                    Ok(queued) => {
                        ui2.rsvp_states.borrow_mut().insert(key, status);
                        let still_open = ui2
                            .current
                            .borrow()
                            .as_ref()
                            .is_some_and(|c| msg_key(c) == msg_key(&m2));
                        if still_open {
                            ui2.show_calendar_invite(&m2, Some(inv2));
                        }
                        if queued {
                            ui2.update_titles();
                            ui2.toast(&format!("Offline — {} saved to Outbox for {acct_name}", status.label()));
                        } else {
                            ui2.toast(&format!("{} — reply sent", status.label()));
                        }
                    }
                    Err(why) => ui2.toast(&why),
                },
            );
        });
    }

    /// Downloads a message that sync left for later (large ones are), then
    /// shows it if it is still the one being looked at.
    fn fetch_current(self: &Rc<Self>, m: MessageSummary) {
        let (Some(db), Ok(Some(account))) = (self.db.clone(), self.store.account(&m.account)) else {
            self.body.set_label("This message has not been downloaded.");
            return;
        };
        let ui = self.clone();
        self.credential(&account.clone(), false, None, move |secret| {
            let Some(secret) = secret else {
                ui.body.set_label("This message has not been downloaded yet. Press Check for Mail to sign in, then open it again.");
                return;
            };
            let ui2 = ui.clone();
            let (folder, uid) = (m.folder.clone(), m.uid);
            worker::run(
                db,
                move |store, rt| {
                    rt.block_on(hato_engine::fetch_body_in(store, &account, &secret, &folder, uid)).map(|_| ()).map_err(|e| plain(&e))
                },
                move |result| {
                    let same = ui2
                        .current
                        .borrow()
                        .as_ref()
                        .map(|c| c.uid == m.uid && c.folder == m.folder && c.account == m.account)
                        .unwrap_or(false);
                    if !same {
                        return;
                    }
                    match result {
                        Ok(Ok(())) => ui2.show_message(),
                        Ok(Err(why)) | Err(why) => ui2.body.set_label(&format!("This message could not be downloaded. {why}.")),
                    }
                },
            );
        });
    }

    fn show_body(&self, body: Option<MessageBody>) {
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

    fn present_save_dialog(self: &Rc<Self>, name: &str, data: Vec<u8>) {
        let dialog = gtk::FileDialog::builder().title("Save Attachment").initial_name(name).modal(true).build();
        let ui = self.clone();
        dialog.save(Some(&self.window), gio::Cancellable::NONE, move |result| {
            let Ok(file) = result else { return };
            let saved = file.replace_contents(
                &data,
                None,
                false,
                gio::FileCreateFlags::REPLACE_DESTINATION,
                gio::Cancellable::NONE,
            );
            let shown = file.basename().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            match saved {
                Ok(_) => ui.toast(&format!("Saved {shown}")),
                Err(e) => ui.toast(&format!("{shown} could not be saved: {}", e.message())),
            }
        });
    }

    fn save_attachment(self: &Rc<Self>, m: &MessageSummary, index: usize, name: &str) {
        let Some(data) = self.body_of(m).and_then(|b| hato_engine::attachment_data(&b.raw, index)) else {
            self.toast("That file could not be read from the message");
            return;
        };
        self.present_save_dialog(name, data);
    }

    fn save_remote_attachment(self: &Rc<Self>, m: &MessageSummary, section: &str, name: &str) {
        let (Some(db), Ok(Some(account))) = (self.db.clone(), self.store.account(&m.account)) else {
            self.toast("That attachment could not be downloaded");
            return;
        };
        if let Ok(Some(cached)) = self.store.cached_part_data(&account, &m.folder, m.uid, section) {
            self.present_save_dialog(name, cached);
            return;
        }
        let ui = self.clone();
        let folder = m.folder.clone();
        let uid = m.uid;
        let section = section.to_string();
        let name = name.to_string();
        self.credential(&account.clone(), false, None, move |secret| {
            let Some(secret) = secret else {
                ui.toast("Sign in first to download this attachment");
                return;
            };
            ui.toast(&format!("Downloading {name}…"));
            let ui2 = ui.clone();
            let save_name = name.clone();
            worker::run(
                db,
                move |store, rt| {
                    rt.block_on(hato_engine::fetch_attachment_in(
                        store, &account, &secret, &folder, uid, &section,
                    ))
                    .map_err(|e| plain(&e))
                },
                move |result| match result {
                    Ok(Ok(data)) => ui2.present_save_dialog(&save_name, data),
                    Ok(Err(why)) | Err(why) => ui2.toast(&format!("{save_name} could not be downloaded: {why}")),
                },
            );
        });
    }

    fn set_flag_icon(&self, flagged: bool) {
        self.flag_button
            .set_icon_name(if flagged { "starred-symbolic" } else { "non-starred-symbolic" });
        self.flag_button
            .set_tooltip_text(Some(if flagged { "Remove Flag" } else { "Flag" }));
        self.msg_star.set_visible(flagged);
    }

    fn update_read_menu(&self, seen: bool, in_junk: bool) {
        self.read_menu.remove_all();
        self.read_menu.append(
            Some(if seen { "Mark as Unread" } else { "Mark as Read" }),
            Some("win.toggle-unread"),
        );
        self.read_menu.append(
            Some(if in_junk { "Not Junk — Move to Inbox" } else { "Mark as Junk" }),
            Some("win.junk"),
        );
        self.read_menu.append(Some("Print…"), Some("win.print"));
    }

    /// Sends a quick inline reply from the bottom reading-pane pill, or opens full Compose if empty.
    fn submit_quick_reply(self: &Rc<Self>) {
        let Some(m) = self.current.borrow().clone() else { return };
        let text = self.quick_reply.text().trim().to_string();
        if text.is_empty() {
            compose::open(self, compose::Start::Reply(m));
            return;
        }
        if compose::send_quick_reply(self, &m, &text) {
            self.quick_reply.set_text("");
        }
    }

    // ----- acting on mail -----

    /// Does an action on a message: locally now, on the server at the next sync.
    /// Returns the ticket Undo needs, when the action was queued.
    fn act_on(&self, m: &MessageSummary, action: Action) -> Option<i64> {
        let account = self.store.account(&m.account).ok().flatten()?;
        match self.store.queue_in(&account, &m.folder, action) {
            Ok(ticket) => Some(ticket),
            Err(e) => {
                eprintln!("hato: {e}");
                None
            }
        }
    }

    fn open(ui: &Rc<Ui>, index: usize) {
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
    fn remove_current(self: &Rc<Self>, archive: bool) {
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
    fn offer_undo(self: &Rc<Self>, what: &str, tickets: Vec<i64>) {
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
    fn move_current(self: &Rc<Self>, to: &str) {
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
    fn fill_move_menu(self: &Rc<Self>) {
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

    fn toggle_flag(self: &Rc<Self>) {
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
    fn toggle_unread(self: &Rc<Self>) {
        let Some(m) = self.current.borrow().clone() else { return };
        let seen = !m.seen;
        if let Some(ticket) = self.act_on(&m, Action::SetSeen { uid: m.uid, seen }) {
            self.offer_undo(if seen { "Marked read" } else { "Marked unread" }, vec![ticket]);
        }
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
        let in_junk = self
            .store
            .account(&m.account)
            .ok()
            .flatten()
            .and_then(|a| self.store.folder_with_role(&a, Role::Junk).ok().flatten())
            .as_deref()
            == Some(self.thread_base.borrow().as_str());
        self.update_read_menu(seen, in_junk);
        self.refresh();
    }

    /// Moves the open conversation to Junk, or back to Inbox if already in Junk.
    fn junk_current(self: &Rc<Self>) {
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
    fn step_thread(self: &Rc<Self>, delta: isize) {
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

    /// Turns multi-select mode on or off for the message list.
    fn set_select_mode(self: &Rc<Self>, on: bool) {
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
    fn update_select_bar(&self) {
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
    fn toggle_select_all(self: &Rc<Self>) {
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
    fn expand_selected(&self, rows: &[MessageSummary]) -> Vec<MessageSummary> {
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
    fn bulk_act(self: &Rc<Self>, kind: BulkAction, confirmed_forever: bool) {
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
        if any_permanent && !confirmed_forever {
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
                    ui.bulk_act(BulkAction::Delete, true);
                }
            });
            ask.present(Some(&self.window));
            return;
        }

        let mut tickets = Vec::new();
        let mut affected: HashSet<MsgKey> = HashSet::new();
        for t in &targets {
            let ticket = match kind {
                BulkAction::MarkRead => {
                    if t.seen {
                        None
                    } else {
                        self.act_on(t, Action::SetSeen { uid: t.uid, seen: true })
                    }
                }
                BulkAction::MarkUnread => {
                    if !t.seen {
                        None
                    } else {
                        self.act_on(t, Action::SetSeen { uid: t.uid, seen: false })
                    }
                }
                BulkAction::Archive => {
                    if role_folder(&t.account, Role::Archive).as_deref() == Some(t.folder.as_str()) {
                        None
                    } else {
                        self.act_on(t, Action::Archive { uid: t.uid })
                    }
                }
                BulkAction::Junk => match role_folder(&t.account, Role::Junk) {
                    Some(jf) if jf == t.folder => self
                        .store
                        .account(&t.account)
                        .ok()
                        .flatten()
                        .and_then(|a| self.store.queue_move(&a, &t.folder, t.uid, "INBOX").ok()),
                    Some(_) => self.act_on(t, Action::Junk { uid: t.uid }),
                    None => None,
                },
                BulkAction::Delete => self.act_on(t, Action::Delete { uid: t.uid }),
            };
            if let Some(ticket) = ticket {
                tickets.push(ticket);
                affected.insert(msg_key(t));
            }
        }

        if tickets.is_empty() {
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

    fn about(&self) {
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
    fn focus_search(&self) {
        self.split.set_show_content(false);
        self.search_entry.grab_focus();
        self.search_entry.select_region(0, -1);
    }

    /// Prints the currently open message (with headers and either HTML or plain body)
    /// using an isolated offscreen WebKitGTK PrintOperation.
    fn print_current(self: &Rc<Self>) {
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

    /// Shows a GNOME-native dialog listing Hato's keyboard shortcuts.
    fn show_shortcuts(&self) {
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
                ("Reply to All", "<Control><Shift>r"),
                ("Forward", "<Control><Shift>f"),
                ("Bold / Italic / Underline (in Compose)", "<Control>b"),
            ],
        );
        add_group(
            "Reading & Organizing",
            &[
                ("Archive Conversation", "<Control>e"),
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

/// What a folder is called in the sidebar: its role where it has one, since
/// servers name the same folder in different ways.
fn folder_label(f: &hato_engine::Folder) -> &str {
    match f.role {
        Role::Sent => "Sent",
        Role::Archive => "Archive",
        Role::Trash => "Trash",
        Role::Junk => "Junk",
        _ => &f.display,
    }
}

fn nav_row(icon: &str, name: &str, indent: i32) -> (gtk::Box, gtk::Label) {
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

fn icon_button(icon: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::from_icon_name(icon);
    b.set_tooltip_text(Some(tip));
    b
}

fn build(app: &adw::Application, demo: bool, open_first: bool) {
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
                return;
            }
        }
    };

    // ----- sidebar -----
    let brand = gtk::Label::builder().label("Hato").css_classes(["hato-brand"]).build();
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
        .label("All")
        .active(true)
        .css_classes(["hato-filter-pill"])
        .build();
    let filter_unread = gtk::ToggleButton::builder()
        .label("Unread")
        .group(&filter_all)
        .css_classes(["hato-filter-pill"])
        .build();
    let filter_flagged = gtk::ToggleButton::builder()
        .label("Flagged")
        .group(&filter_all)
        .css_classes(["hato-filter-pill"])
        .build();
    let filter_files = gtk::ToggleButton::builder()
        .label("Files")
        .tooltip_text("Messages with attachments")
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
    for pill in [&filter_all, &filter_unread, &filter_flagged, &filter_files] {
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
    let from = gtk::Label::builder().xalign(0.0).css_classes(["hato-sender"]).build();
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
        .css_classes(["hato-time"])
        .build();
    let sender_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    sender_row.append(&avatar);
    sender_row.append(&names);
    sender_row.append(&msg_date);

    let files = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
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
    let show_pictures = gtk::Button::builder()
        .label("Load Images")
        .valign(gtk::Align::Center)
        .css_classes(["pill"])
        .build();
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

    let message_card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .css_classes(["hato-message-card"])
        .vexpand(true)
        .build();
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
    let quick_reply_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .css_classes(["hato-quick-reply"])
        .build();
    quick_reply_box.append(&quick_reply);
    quick_reply_box.append(&quick_reply_expand);
    quick_reply_box.append(&quick_reply_send);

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
    stack.add_named(&adw::Clamp::builder().maximum_size(900).child(&card).build(), Some("message"));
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
        .icon_name(APP_ID)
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
        confirmed_forever: Cell::new(false),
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
        pending_sends: RefCell::new(HashMap::new()),
        print_webs: RefCell::new(HashMap::new()),
        rsvp_states: RefCell::new(HashMap::new()),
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
        files,
        pictures_bar,
        body_stack,
        body,
        web: web.clone(),
        quick_reply: quick_reply.clone(),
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
                    let files = ui.store.draft_attachments(d.id).unwrap_or_default();
                    compose::open(&ui, compose::Start::Draft(d, files));
                } else if let Some(m) = elsewhere {
                    // Started on another device: open it with its files.
                    match ui.body_of(&m) {
                        Some(body) => {
                            let files = hato_engine::attachments(&body.raw)
                                .into_iter()
                                .filter_map(|info| {
                                    hato_engine::attachment_data(&body.raw, info.index).map(|data| {
                                        hato_engine::Attachment { name: info.name, mime: info.mime, data }
                                    })
                                })
                                .collect();
                            compose::open(&ui, compose::Start::Draft(hato_engine::draft_from_message(&m, &body), files));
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
        (&bulk_read, BulkAction::MarkRead),
        (&bulk_unread, BulkAction::MarkUnread),
        (&bulk_archive, BulkAction::Archive),
        (&bulk_junk, BulkAction::Junk),
        (&bulk_delete, BulkAction::Delete),
    ] {
        let ui = ui.clone();
        button.connect_clicked(move |_| ui.bulk_act(kind, false));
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
                ui.quick_reply.set_text("");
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
                if is_allowed_internal_navigation(&uri) {
                    return false;
                }
                decision.ignore();
                return true;
            }
            decision.ignore();
            if action.navigation_type() != webkit::NavigationType::LinkClicked || !is_allowed_external_uri(&uri) {
                return true;
            }
            if let Some(mailto) = parse_mailto(&uri) {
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
    add_action("preferences", accounts::open_preferences);
    add_action("shortcuts", |ui| ui.show_shortcuts());
    add_action("about", |ui| ui.about());
    add_action("print", |ui| ui.print_current());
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
            ui.bulk_act(BulkAction::Archive, false);
        } else {
            ui.remove_current(true);
        }
    });
    add_action("junk", |ui| {
        if ui.select_mode.get() && !ui.selected.borrow().is_empty() {
            ui.bulk_act(BulkAction::Junk, false);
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
                if any_unread { BulkAction::MarkRead } else { BulkAction::MarkUnread },
                false,
            );
        } else {
            ui.toggle_unread();
        }
    });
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

    // Escape exits multi-select mode, clears an active quick-reply, or clears an active search query.
    {
        let keys = gtk::EventControllerKey::new();
        let ui = ui.clone();
        keys.connect_key_pressed(move |_, key, _, _| {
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
            }
            glib::Propagation::Proceed
        });
        window.add_controller(keys);
    }
    // Persist any delayed Undo-Send messages into Outbox if the user closes Hato mid-countdown.
    {
        let ui = ui.clone();
        window.connect_close_request(move |_| {
            ui.flush_pending_sends();
            glib::Propagation::Proceed
        });
    }

    // ----- checking for mail on its own -----
    {
        let ui = ui.clone();
        glib::timeout_add_seconds_local(30, move || {
            let minutes = ui.settings.borrow().check_minutes as i64;
            if minutes > 0 && unix_now() - ui.last_check.get() >= minutes * 60 {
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
            #[cfg(debug_assertions)]
            {
                // Lets the icon be found when running from the source folder.
                let icons = gtk::IconTheme::for_display(&display);
                icons.add_search_path(concat!(env!("CARGO_MANIFEST_DIR"), "/data/icons"));
            }
        }
    });
    app.connect_activate(move |app| {
        // A second launch brings the window forward instead of opening another.
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        build(app, demo, open_first)
    });
    // Our own flags are read above; GTK gets none.
    app.run_with_args::<&str>(&[])
}

fn percent_decode_uri(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn strip_header_breaks(s: &str) -> String {
    s.replace(['\r', '\n'], " ").trim().to_string()
}

fn parse_mailto(uri: &str) -> Option<compose::Start> {
    let trimmed = uri.trim();
    if trimmed.len() < 7 || !trimmed[..7].eq_ignore_ascii_case("mailto:") {
        return None;
    }
    let rest = &trimmed[7..];
    let (raw_to, query) = match rest.split_once('?') {
        Some((to, q)) => (to, Some(q)),
        None => (rest, None),
    };
    let mut to = strip_header_breaks(&percent_decode_uri(raw_to));
    let mut cc = String::new();
    let mut bcc = String::new();
    let mut subject = String::new();
    let mut body = String::new();
    if let Some(q) = query {
        for pair in q.split('&') {
            let Some((k, v)) = pair.split_once('=') else { continue };
            let decoded = percent_decode_uri(v);
            match k.to_ascii_lowercase().as_str() {
                "to" => {
                    let extra = strip_header_breaks(&decoded);
                    if !extra.is_empty() {
                        if !to.is_empty() {
                            to.push_str(", ");
                        }
                        to.push_str(&extra);
                    }
                }
                "cc" => cc = strip_header_breaks(&decoded),
                "bcc" => bcc = strip_header_breaks(&decoded),
                "subject" => subject = strip_header_breaks(&decoded),
                "body" => body = decoded,
                _ => {}
            }
        }
    }
    Some(compose::Start::Mailto { to, cc, bcc, subject, body })
}

#[cfg(test)]
mod tests {
    use super::{
        compose, goa, has_remote_pictures, is_allowed_external_uri, is_allowed_internal_navigation, parse_mailto,
        safe_page,
    };

    #[test]
    fn safe_page_strips_meta_refresh_base_link_and_scripts() {
        let evil = "<!DOCTYPE html><html><head>\
            <META HTTP-EQUIV=\"refresh\" CONTENT=\"0;url=https://evil.example/track\">\
            <base href=\"https://evil.example/\">\
            <link rel=\"dns-prefetch\" href=\"https://evil.example\">\
            <style>p{color:blue}</style>\
            </head><body><p>Hello</p><script>alert(1)</script><iframe src=\"https://evil.example\">x</iframe></body></html>";
        let page = safe_page(evil, false);
        assert!(page.contains("base-uri 'none'"), "{page}");
        assert!(page.contains("form-action 'none'"), "{page}");
        assert!(!page.to_ascii_lowercase().contains("http-equiv=\"refresh\""), "{page}");
        assert!(!page.to_ascii_lowercase().contains("<base "), "{page}");
        assert!(!page.to_ascii_lowercase().contains("<link "), "{page}");
        assert!(!page.to_ascii_lowercase().contains("<script"), "{page}");
        assert!(!page.to_ascii_lowercase().contains("<iframe"), "{page}");
        assert!(page.contains("<style>p{color:blue}</style>"), "{page}");
        assert!(page.contains("<p>Hello</p>"), "{page}");
    }

    #[test]
    fn navigation_policy_helpers_restrict_internal_and_external_uris() {
        assert!(is_allowed_internal_navigation("about:blank"));
        assert!(!is_allowed_internal_navigation("https://evil.example/track"));
        assert!(!is_allowed_internal_navigation("file:///etc/passwd"));
        assert!(is_allowed_external_uri("HTTPS://example.com"));
        assert!(is_allowed_external_uri("mailto:a@example.com"));
        assert!(!is_allowed_external_uri("javascript:alert(1)"));
        assert!(!is_allowed_external_uri("file:///etc/passwd"));
    }

    #[test]
    fn remote_picture_detection_handles_spaces_srcset_and_protocol_relative() {
        assert!(has_remote_pictures("<img src = \"https://example.com/a.png\">"));
        assert!(has_remote_pictures("<img srcset=\"https://example.com/a.png 2x\">"));
        assert!(has_remote_pictures("<img src=\"//cdn.example.com/a.png\">"));
        assert!(has_remote_pictures("<div style=\"background: url( https://example.com/bg.jpg )\">"));
        assert!(!has_remote_pictures("<img src=\"data:image/png;base64,AAAA\">"));
    }

    #[test]
    fn parse_mailto_decodes_fields_and_strips_header_newlines() {
        let Some(compose::Start::Mailto { to, cc, bcc, subject, body }) =
            parse_mailto("MAILTO:alice@example.test?cc=bob%40example.test&subject=Hello%20World%0D%0ABcc:evil&body=Line%201%0ALine%202")
        else {
            panic!("expected Mailto start");
        };
        assert_eq!(to, "alice@example.test");
        assert_eq!(cc, "bob@example.test");
        assert_eq!(bcc, "");
        assert_eq!(subject, "Hello World  Bcc:evil");
        assert_eq!(body, "Line 1\nLine 2");
        assert!(parse_mailto("https://example.com").is_none());
    }

    #[test]
    fn goa_host_and_port_handles_ipv6_literals() {
        assert_eq!(goa::host_and_port("[::1]:993", 143), ("::1".to_string(), 993));
        assert_eq!(goa::host_and_port("[2001:db8::1]", 993), ("2001:db8::1".to_string(), 993));
        assert_eq!(goa::host_and_port("imap.gmail.com:993", 143), ("imap.gmail.com".to_string(), 993));
        assert_eq!(goa::host_and_port("imap.gmail.com", 993), ("imap.gmail.com".to_string(), 993));
    }

    #[test]
    fn bulk_undo_labels_handle_single_and_plural_actions() {
        use super::{bulk_undo_label, BulkAction};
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
    fn printable_page_escapes_headers_and_sanitizes_html() {
        use super::printable_page;
        let summary = hato_engine::MessageSummary {
            account: "icloud".into(),
            folder: "INBOX".into(),
            uid: 1,
            from_name: "Alice <Boss>".into(),
            from_addr: "alice@example.test".into(),
            to: "you@icloud.com".into(),
            subject: "Q1 & Q2 <Plan>".into(),
            preview: String::new(),
            date: 1_700_000_000,
            seen: true,
            flagged: false,
            has_attachments: false,
            size: 120,
            has_body: true,
            message_id: None,
            thread_key: "t".into(),
        };
        let html_body = hato_engine::MessageBody {
            text: "Fallback".into(),
            html: Some("<p>Hello <b>world</b></p><script>alert(1)</script>".into()),
            raw: Vec::new(),
        };
        let doc = printable_page(&summary, Some(&html_body), false);
        assert!(doc.contains("<h1>Q1 &amp; Q2 &lt;Plan&gt;</h1>"), "{doc}");
        assert!(doc.contains("Alice &lt;Boss&gt; &lt;alice@example.test&gt;"), "{doc}");
        assert!(doc.contains("<strong>To:</strong> you@icloud.com"), "{doc}");
        assert!(doc.contains("default-src 'none'"), "{doc}");
        assert!(!doc.contains("<script"), "{doc}");
        assert!(doc.contains("<p>Hello <b>world</b></p>"), "{doc}");

        let plain_body = hato_engine::MessageBody {
            text: "Line 1 <tag>\nLine 2".into(),
            html: None,
            raw: Vec::new(),
        };
        let plain_doc = printable_page(&summary, Some(&plain_body), false);
        assert!(plain_doc.contains("Line 1 &lt;tag&gt;\nLine 2"), "{plain_doc}");
    }

    #[test]
    fn account_color_class_assigns_icloud_blue_and_gmail_green() {
        use super::account_color_class;
        assert_eq!(account_color_class("iCloud"), "hato-acct-0");
        assert_eq!(account_color_class("you@icloud.com"), "hato-acct-0");
        assert_eq!(account_color_class("Gmail"), "hato-acct-1");
        assert_eq!(account_color_class("Work"), account_color_class("work"));
    }

    #[test]
    fn calendar_invite_formatting_handles_timed_and_all_day_events() {
        use super::{calendar_tile_parts, format_invite_when};
        let start = hato_engine::CalendarDateTime::parse("20261223T123000", None, false).unwrap();
        let end = hato_engine::CalendarDateTime::parse("20261223T133000", None, false).unwrap();
        let (month, day, wday) = calendar_tile_parts(&start);
        assert_eq!((month.as_str(), day.as_str(), wday.as_str()), ("DEC", "23", "Wed"));
        let when = format_invite_when(&start, Some(&end));
        assert!(when.contains("Dec 23") && when.contains("12:30") && when.contains("1:30"), "{when}");

        let all_start = hato_engine::CalendarDateTime::parse("20261225", None, true).unwrap();
        let all_end = hato_engine::CalendarDateTime::parse("20261227", None, true).unwrap();
        let all_when = format_invite_when(&all_start, Some(&all_end));
        assert!(all_when.contains("Dec 25") && all_when.contains("Dec 26") && all_when.contains("All day"), "{all_when}");
    }
}
