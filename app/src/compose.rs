//! The window for writing a new message, a reply or a forward.

use crate::{human_size, worker, Ui, View};
use adw::prelude::*;
use gtk::{gio, glib};
use hato_engine::{send_message, Attachment, Draft, MessageSummary, OutboxItem, Outgoing};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Attachments above this total are refused: most mail servers refuse them too.
const MAX_ATTACHED_BYTES: usize = 25 * 1024 * 1024;

/// The text with its bold, italic and underline as HTML, or `None` when
/// nothing is formatted and the message can go as plain text.
fn buffer_to_html(buffer: &gtk::TextBuffer, tags: &[gtk::TextTag; 3]) -> Option<String> {
    const OPEN: [&str; 3] = ["<b>", "<i>", "<u>"];
    const CLOSE: [&str; 3] = ["</b>", "</i>", "</u>"];
    let mut out = String::from("<div style=\"font-family:sans-serif\">");
    let mut on = [false; 3];
    let mut any = false;
    let switch = |out: &mut String, from: [bool; 3], to: [bool; 3]| {
        // Close everything, innermost first, then open what is wanted:
        // this keeps the tags properly nested whatever overlaps.
        for k in (0..3).rev() {
            if from[k] {
                out.push_str(CLOSE[k]);
            }
        }
        for k in 0..3 {
            if to[k] {
                out.push_str(OPEN[k]);
            }
        }
    };
    let mut at = buffer.start_iter();
    while !at.is_end() {
        let now = [at.has_tag(&tags[0]), at.has_tag(&tags[1]), at.has_tag(&tags[2])];
        if now != on {
            switch(&mut out, on, now);
            on = now;
            any |= now.iter().any(|x| *x);
        }
        match at.char() {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '\n' => out.push_str("<br>\n"),
            c => out.push(c),
        }
        at.forward_char();
    }
    switch(&mut out, on, [false; 3]);
    out.push_str("</div>");
    any.then_some(out)
}

/// Parses simple formatting HTML (`<b>`/`<strong>`, `<i>`/`<em>`, `<u>`, `<br>`,
/// `</p>`/`</div>`, and common entities) into plain text plus `(char_start, char_end, tag_idx)`
/// ranges where `0 = bold`, `1 = italic`, `2 = underline`.
fn parse_simple_html(html: &str) -> (String, Vec<(usize, usize, usize)>) {
    let mut text = String::new();
    let mut char_pos: usize = 0;
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    let mut depth = [0usize; 3];
    let mut span_start = [0usize; 3];
    let mut auto_trailing_nl = false;
    let bytes = html.as_bytes();
    let mut i = 0;
    let mut skip_block: Option<&str> = None;

    let find_gt = |start: usize| -> Option<usize> {
        let mut k = start + 1;
        let mut quote: Option<u8> = None;
        while k < bytes.len() {
            let b = bytes[k];
            match quote {
                Some(q) if b == q => quote = None,
                Some(_) => {}
                None if b == b'"' || b == b'\'' => quote = Some(b),
                None if b == b'>' => return Some(k),
                None => {}
            }
            k += 1;
        }
        None
    };

    let push_char = |text: &mut String, char_pos: &mut usize, c: char| {
        text.push(c);
        *char_pos += 1;
    };

    while i < bytes.len() {
        if let Some(end_tag) = skip_block {
            let needle = format!("</{end_tag}");
            if let Some(rel) = html[i..].to_ascii_lowercase().find(&needle) {
                let close_start = i + rel;
                i = html[close_start..].find('>').map(|p| close_start + p + 1).unwrap_or(bytes.len());
                skip_block = None;
                continue;
            }
            break;
        }
        if bytes[i] == b'<' {
            if bytes[i..].starts_with(b"<!--") {
                i = html[i + 4..].find("-->").map(|p| i + 4 + p + 3).unwrap_or(bytes.len());
                continue;
            }
            let Some(gt) = find_gt(i) else {
                break;
            };
            let raw_tag = &html[i + 1..gt];
            i = gt + 1;
            let trimmed = raw_tag.trim();
            let closing = trimmed.starts_with('/');
            let name = trimmed
                .trim_start_matches('/')
                .split(|c: char| c.is_ascii_whitespace() || c == '/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();

            if !closing {
                match name.as_str() {
                    "style" => {
                        skip_block = Some("style");
                        continue;
                    }
                    "script" => {
                        skip_block = Some("script");
                        continue;
                    }
                    "head" => {
                        skip_block = Some("head");
                        continue;
                    }
                    "title" => {
                        skip_block = Some("title");
                        continue;
                    }
                    _ => {}
                }
            }

            let tag_idx = match name.as_str() {
                "b" | "strong" => Some(0),
                "i" | "em" => Some(1),
                "u" => Some(2),
                _ => None,
            };
            if let Some(k) = tag_idx {
                if closing {
                    if depth[k] > 0 {
                        depth[k] -= 1;
                        if depth[k] == 0 && char_pos > span_start[k] {
                            spans.push((span_start[k], char_pos, k));
                        }
                    }
                } else {
                    if depth[k] == 0 {
                        span_start[k] = char_pos;
                    }
                    depth[k] += 1;
                }
            } else if name == "br" {
                push_char(&mut text, &mut char_pos, '\n');
                auto_trailing_nl = false;
                // `buffer_to_html` emits `<br>\n`; skip one trailing newline so round-trips match.
                if i < bytes.len() && bytes[i] == b'\r' {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b'\n' {
                    i += 1;
                }
            } else if closing && matches!(name.as_str(), "p" | "div" | "li") && !text.is_empty() && !text.ends_with('\n')
            {
                push_char(&mut text, &mut char_pos, '\n');
                auto_trailing_nl = true;
            }
            continue;
        }
        if bytes[i] == b'&' {
            if let Some(semi) = html[i..].find(';') {
                if semi <= 10 {
                    let entity = &html[i + 1..i + semi];
                    let decoded = match entity {
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "amp" => Some('&'),
                        "quot" => Some('"'),
                        "#39" | "apos" => Some('\''),
                        "nbsp" => Some(' '),
                        s if s.starts_with("#x") || s.starts_with("#X") => {
                            u32::from_str_radix(&s[2..], 16).ok().and_then(char::from_u32)
                        }
                        s if s.starts_with('#') => s[1..].parse::<u32>().ok().and_then(char::from_u32),
                        _ => None,
                    };
                    if let Some(c) = decoded {
                        push_char(&mut text, &mut char_pos, c);
                        auto_trailing_nl = false;
                        i += semi + 1;
                        continue;
                    }
                }
            }
        }
        let ch = html[i..].chars().next().unwrap();
        i += ch.len_utf8();
        if ch != '\r' {
            push_char(&mut text, &mut char_pos, ch);
            auto_trailing_nl = false;
        }
    }
    for k in 0..3 {
        if depth[k] > 0 && char_pos > span_start[k] {
            spans.push((span_start[k], char_pos, k));
        }
    }
    // Trim a single synthetic trailing newline produced by a closing root `</div>` / `</p>`.
    if auto_trailing_nl && text.ends_with('\n') {
        let new_len = text.len() - 1;
        text.truncate(new_len);
        let max_chars = char_pos.saturating_sub(1);
        for s in &mut spans {
            s.1 = s.1.min(max_chars);
        }
        spans.retain(|s| s.0 < s.1);
    }
    (text, spans)
}

fn load_html_into_buffer(buffer: &gtk::TextBuffer, tags: &[gtk::TextTag; 3], html: &str, fallback_plain: &str) {
    let (plain, spans) = parse_simple_html(html);
    if plain.is_empty() && !fallback_plain.is_empty() {
        buffer.set_text(fallback_plain);
        return;
    }
    buffer.set_text(&plain);
    for (start, end, k) in spans {
        let s = buffer.iter_at_offset(start as i32);
        let e = buffer.iter_at_offset(end as i32);
        buffer.apply_tag(&tags[k], &s, &e);
    }
}

/// Computes `(char_start, char_end)` in `text` to replace `old_sig` with `new_sig`
/// when switching the `From` account, without clobbering user-edited text.
fn signature_replacement(text: &str, old_sig: &str, new_sig: &str) -> Option<(usize, usize)> {
    if old_sig == new_sig {
        return None;
    }
    let byte_to_char = |idx: usize| text[..idx].chars().count();
    let total_chars = text.chars().count();
    if !old_sig.is_empty() {
        if let Some(pos) = text.rfind(old_sig) {
            let after = &text[pos + old_sig.len()..];
            let at_end = after.is_empty();
            let before_quote =
                after.starts_with("\n\nOn ") || after.starts_with("\n\n---------- Forwarded message ----------");
            if at_end || before_quote {
                return Some((byte_to_char(pos), byte_to_char(pos + old_sig.len())));
            }
        }
        // User edited or deleted their old signature manually: leave their text untouched.
        return None;
    }
    // No previous signature: insert the new signature before any quoted/forwarded block, or at the end.
    for marker in ["\n\nOn ", "\n\n---------- Forwarded message ----------"] {
        if let Some(pos) = text.find(marker) {
            let c = byte_to_char(pos);
            return Some((c, c));
        }
    }
    Some((total_chars, total_chars))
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

/// The account's signature as it is added to a message, or nothing.
fn signature_block(ui: &Ui, account: &str) -> String {
    match ui.store.account(account) {
        Ok(Some(a)) if !a.signature.trim().is_empty() => format!("\n\n{}", a.signature.trim_end()),
        _ => String::new(),
    }
}

/// Suggests addresses under an address field while typing. Clicking a
/// suggestion, or pressing Tab or Enter, takes the first one.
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
            if filling.get() {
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
            match key {
                gtk::gdk::Key::Tab | gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter => {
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
        let popover = popover.clone();
        row.connect_destroy(move |_| popover.unparent());
    }
}

fn sent_line(m: &MessageSummary) -> String {
    glib::DateTime::from_unix_local(m.date)
        .and_then(|t| t.format("%b %-e, %Y at %H:%M"))
        .map(|s| s.to_string())
        .unwrap_or_default()
}

fn quoted(original: &MessageSummary, text: &str) -> String {
    let who = if original.from_name.is_empty() { &original.from_addr } else { &original.from_name };
    let mut out = format!("\n\nOn {}, {who} wrote:\n", sent_line(original));
    for line in text.trim_end().lines() {
        out.push_str("> ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn forwarded(original: &MessageSummary, text: &str) -> String {
    let from = if original.from_name.is_empty() {
        original.from_addr.clone()
    } else {
        format!("{} <{}>", original.from_name, original.from_addr)
    };
    format!(
        "\n\n---------- Forwarded message ----------\nFrom: {from}\nDate: {}\nSubject: {}\n\n{}\n",
        sent_line(original),
        original.subject,
        text.trim_end()
    )
}

/// Visually dims quoted reply blocks, forwarded blocks, `>` lines, and trailing
/// `-- ` signatures inside the compose editor without affecting sent HTML.
fn apply_quote_dimming(buffer: &gtk::TextBuffer, dim_tag: &gtk::TextTag) {
    let start = buffer.start_iter();
    let end = buffer.end_iter();
    buffer.remove_tag(dim_tag, &start, &end);
    let full = buffer.text(&start, &end, false).to_string();
    let byte_to_char = |idx: usize| full[..idx].chars().count() as i32;

    // 1. Everything from a reply/forward attribution block onward is dimmed.
    let mut quote_from: Option<usize> = None;
    for marker in ["\n\nOn ", "\n\n---------- Forwarded message ----------"] {
        if let Some(pos) = full.find(marker) {
            quote_from = Some(quote_from.map_or(pos + 2, |prev| prev.min(pos + 2)));
        }
    }
    if let Some(pos) = quote_from {
        let s = buffer.iter_at_offset(byte_to_char(pos));
        let e = buffer.end_iter();
        buffer.apply_tag(dim_tag, &s, &e);
    }

    // 2. Also dim any individual `>` quote lines or `-- ` signature lines above it.
    let scan_end = quote_from.unwrap_or(full.len());
    let mut offset_bytes = 0usize;
    let mut in_sig = false;
    for line in full[..scan_end].split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == "--" || trimmed == "-- " {
            in_sig = true;
        }
        if in_sig || trimmed.starts_with('>') {
            let s = buffer.iter_at_offset(byte_to_char(offset_bytes));
            let e = buffer.iter_at_offset(byte_to_char(offset_bytes + line.len()));
            buffer.apply_tag(dim_tag, &s, &e);
        }
        offset_bytes += line.len();
    }
}

pub fn open(ui: &Rc<Ui>, start: Start) {
    let accounts = ui.store.accounts().unwrap_or_default();
    if accounts.is_empty() {
        ui.toast("Add an account before writing mail");
        return;
    }

    let names: Vec<String> = accounts
        .iter()
        .map(|a| match &a.smtp {
            Some(s) if !s.from_addr.is_empty() => format!("{}  ·  {}", a.name, s.from_addr),
            _ => a.name.clone(),
        })
        .collect();
    let from = gtk::DropDown::builder()
        .model(&gtk::StringList::new(&names.iter().map(|s| s.as_str()).collect::<Vec<_>>()))
        .hexpand(true)
        .halign(gtk::Align::Start)
        .css_classes(["hato-flat-dropdown"])
        .build();
    let from_dot_holder = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    from_dot_holder.set_valign(gtk::Align::Center);

    let to = gtk::Entry::builder()
        .hexpand(true)
        .placeholder_text("Recipients")
        .css_classes(["hato-flat-entry"])
        .build();
    let cc = gtk::Entry::builder()
        .hexpand(true)
        .css_classes(["hato-flat-entry"])
        .build();
    let bcc = gtk::Entry::builder()
        .hexpand(true)
        .css_classes(["hato-flat-entry"])
        .build();
    let subject = gtk::Entry::builder()
        .hexpand(true)
        .placeholder_text("Subject")
        .css_classes(["hato-flat-entry"])
        .build();

    let cc_toggle = gtk::ToggleButton::builder()
        .label("Cc / Bcc")
        .css_classes(["flat", "hato-dim"])
        .valign(gtk::Align::Center)
        .build();

    fn field_row(label: &str, widget: &impl IsA<gtk::Widget>) -> gtk::Box {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.set_valign(gtk::Align::Center);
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

    let to_row = field_row("To", &to);
    to_row.append(&cc_toggle);

    let cc_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    cc_box.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    cc_box.append(&field_row("Cc", &cc));
    cc_box.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    cc_box.append(&field_row("Bcc", &bcc));
    cc_box.set_visible(false);

    let from_inner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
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
    fields.append(&cc_box);
    fields.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    fields.append(&from_row);
    fields.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    fields.append(&subject_row);

    {
        let cc_box = cc_box.clone();
        cc_toggle.connect_toggled(move |b| cc_box.set_visible(b.is_active()));
    }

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
        .css_classes(["hato-compose-card"])
        .build();

    // ----- how it starts -----
    let pick_account = |name: &str| {
        if let Some(i) = accounts.iter().position(|a| a.name == name) {
            from.set_selected(i as u32);
        }
    };
    let my_address = |name: &str| -> String {
        accounts
            .iter()
            .find(|a| a.name == name)
            .and_then(|a| a.smtp.as_ref().map(|s| s.from_addr.clone()))
            .unwrap_or_default()
    };
    let attached: Rc<RefCell<Vec<Attachment>>> = Rc::new(RefCell::new(Vec::new()));
    let draft_id = Rc::new(Cell::new(0i64));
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
            let name = accounts.get(from.selected() as usize).map(|a| a.name.clone()).unwrap_or_default();
            text.buffer().set_text(&signature_block(ui, &name));
            cursor_at_top = true;
            "New Message"
        }
        Start::Reply(m) | Start::ReplyWithText(m, _) | Start::ReplyAll(m) => {
            let body = ui.body_of(m);
            let prefill = match &start {
                Start::ReplyWithText(_, text) => text.as_str(),
                _ => "",
            };
            let quote = format!(
                "{prefill}{}{}",
                signature_block(ui, &m.account),
                quoted(m, body.as_ref().map(|b| b.text.as_str()).unwrap_or(""))
            );
            let out = if matches!(start, Start::ReplyAll(_)) {
                let sent_to = body.as_ref().map(|b| hato_engine::recipients(&b.raw)).unwrap_or_default();
                Outgoing::reply_all(m, &sent_to, &my_address(&m.account), "")
            } else {
                Outgoing::reply_to(m, "")
            };
            let out = match &body {
                Some(b) => out.in_conversation(&b.raw),
                None => out,
            };
            to.set_text(&out.to.join(", "));
            cc.set_text(&out.cc.join(", "));
            subject.set_text(&out.subject);
            references = out.references;
            in_reply_to = out.in_reply_to;
            pick_account(&m.account);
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
            let body = ui.body_of(m);
            subject.set_text(&Outgoing::forward(m, "").subject);
            pick_account(&m.account);
            text.buffer().set_text(&format!(
                "{}{}",
                signature_block(ui, &m.account),
                forwarded(m, body.as_ref().map(|b| b.text.as_str()).unwrap_or(""))
            ));
            cursor_at_top = true;
            // The original's files go along with it.
            if let Some(b) = &body {
                let raw_files = hato_engine::attachments(&b.raw);
                if !raw_files.is_empty() {
                    for info in raw_files {
                        if let Some(data) = hato_engine::attachment_data(&b.raw, info.index) {
                            attached.borrow_mut().push(Attachment { name: info.name, mime: info.mime, data });
                        }
                    }
                } else if let Ok(Some(acct)) = ui.store.account(&m.account) {
                    if let Ok(parts) = ui.store.message_parts(&acct, &m.folder, m.uid) {
                        for part in parts {
                            if let Ok(Some(data)) = ui.store.cached_part_data(&acct, &m.folder, m.uid, &part.section) {
                                attached.borrow_mut().push(Attachment {
                                    name: part.name,
                                    mime: part.mime,
                                    data,
                                });
                            }
                        }
                    }
                }
            }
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
            pick_account(&d.account);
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
            pick_account(&item.account);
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
            let name = accounts.get(from.selected() as usize).map(|a| a.name.clone()).unwrap_or_default();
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
    if !cc.text().trim().is_empty() || !bcc.text().trim().is_empty() {
        cc_toggle.set_active(true);
    }
    let update_from_dot = {
        let from_dot_holder = from_dot_holder.clone();
        let accounts = accounts.clone();
        move |idx: u32| {
            while let Some(child) = from_dot_holder.first_child() {
                from_dot_holder.remove(&child);
            }
            if let Some(acct) = accounts.get(idx as usize) {
                from_dot_holder.append(&crate::account_dot(&acct.name));
            }
        }
    };
    update_from_dot(from.selected());
    apply_quote_dimming(&text.buffer(), &dim_tag);
    if cursor_at_top {
        let start_iter = text.buffer().start_iter();
        text.buffer().place_cursor(&start_iter);
    }

    // ----- attachments -----
    let chips = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .max_children_per_line(6)
        .column_spacing(6)
        .row_spacing(6)
        .visible(false)
        .build();
    let rebuild_chips: Rc<dyn Fn()> = {
        let chips = chips.clone();
        let attached = attached.clone();
        type WeakRebuild = std::rc::Weak<dyn Fn()>;
        let again: Rc<RefCell<Option<WeakRebuild>>> = Rc::new(RefCell::new(None));
        let again2 = again.clone();
        let f: Rc<dyn Fn()> = Rc::new(move || {
            chips.remove_all();
            for (i, a) in attached.borrow().iter().enumerate() {
                let chip = gtk::Box::builder()
                    .orientation(gtk::Orientation::Horizontal)
                    .spacing(6)
                    .css_classes(["hato-chip"])
                    .build();
                chip.append(&gtk::Image::from_icon_name("mail-attachment-symbolic"));
                chip.append(&gtk::Label::new(Some(&format!("{}  ·  {}", a.name, human_size(a.data.len())))));
                let remove = gtk::Button::builder()
                    .icon_name("window-close-symbolic")
                    .tooltip_text(format!("Remove {}", a.name))
                    .css_classes(["flat", "circular"])
                    .build();
                let attached = attached.clone();
                let again = again2.clone();
                remove.connect_clicked(move |_| {
                    if i < attached.borrow().len() {
                        attached.borrow_mut().remove(i);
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
            chips.set_visible(!attached.borrow().is_empty());
        });
        *again.borrow_mut() = Some(Rc::downgrade(&f));
        f
    };
    rebuild_chips();

    let cancel = gtk::Button::builder().label("Cancel").css_classes(["flat"]).build();
    let send = gtk::Button::builder().label("Send").css_classes(["suggested-action", "pill"]).build();
    let attach = gtk::Button::builder()
        .label("Attach")
        .tooltip_text("Attach Files")
        .css_classes(["pill-btn"])
        .build();
    let format_toggle = gtk::ToggleButton::builder()
        .label("Format")
        .tooltip_text("Bold, italic, and underline (Ctrl+B, I, U)")
        .css_classes(["pill-btn"])
        .build();
    let draft_status = gtk::Label::builder()
        .xalign(1.0)
        .hexpand(true)
        .css_classes(["hato-dim"])
        .build();

    let header_title = adw::WindowTitle::new(title, "");
    let header = adw::HeaderBar::builder()
        .show_end_title_buttons(false)
        .show_start_title_buttons(false)
        .title_widget(&header_title)
        .build();
    header.pack_start(&cancel);
    header.pack_end(&send);

    let toasts = adw::ToastOverlay::new();

    // Bold, italic, underline for the selected text. Also Ctrl+B, I and U.
    let formats = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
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
    {
        let formats = formats.clone();
        format_toggle.connect_toggled(move |b| formats.set_visible(b.is_active()));
    }
    {
        let keys = gtk::EventControllerKey::new();
        let apply_format = apply_format.clone();
        keys.connect_key_pressed(move |_, key, _, state| {
            if !state.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
                return glib::Propagation::Proceed;
            }
            let k = match key {
                gtk::gdk::Key::b | gtk::gdk::Key::B => 0,
                gtk::gdk::Key::i | gtk::gdk::Key::I => 1,
                gtk::gdk::Key::u | gtk::gdk::Key::U => 2,
                _ => return glib::Propagation::Proceed,
            };
            apply_format(k);
            glib::Propagation::Stop
        });
        text.add_controller(keys);
    }

    let footer = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .valign(gtk::Align::Center)
        .css_classes(["hato-compose-footer"])
        .build();
    footer.append(&attach);
    footer.append(&format_toggle);
    footer.append(&formats);
    footer.append(&draft_status);

    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(10)
        .margin_start(12)
        .margin_end(12)
        .margin_bottom(12)
        .build();
    body.append(&fields);
    body.append(&chips);
    body.append(&text_scroll);
    body.append(&footer);
    toasts.set_child(Some(&body));

    let view = adw::ToolbarView::builder().content(&toasts).build();
    view.add_top_bar(&header);

    let window = adw::Window::builder()
        .transient_for(&ui.window)
        .title(title)
        .default_width(640)
        .default_height(620)
        .width_request(360)
        .height_request(420)
        .content(&view)
        .build();
    window.add_css_class("hato");

    // Swap account signatures and account color dot when changing From.
    {
        let previous_from = Rc::new(Cell::new(from.selected()));
        let ui = ui.clone();
        let accounts = accounts.clone();
        let text = text.clone();
        from.connect_selected_notify(move |drop_down| {
            let next = drop_down.selected();
            update_from_dot(next);
            let prev = previous_from.replace(next);
            if prev == next {
                return;
            }
            let old_name = accounts.get(prev as usize).map(|a| a.name.as_str()).unwrap_or("");
            let new_name = accounts.get(next as usize).map(|a| a.name.as_str()).unwrap_or("");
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
        let accounts = accounts.clone();
        let draft_id = draft_id.clone();
        let in_reply_to = in_reply_to.clone();
        let references = references.clone();
        Rc::new(move || {
            let b = text.buffer();
            Draft {
                id: draft_id.get(),
                account: accounts.get(from.selected() as usize).map(|a| a.name.clone()).unwrap_or_default(),
                to: to.text().to_string(),
                cc: cc.text().to_string(),
                bcc: bcc.text().to_string(),
                remote_id: None,
                origin_id: origin.clone(),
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
        let (to, cc, bcc, subject, text) = (to.clone(), cc.clone(), bcc.clone(), subject.clone(), text.clone());
        let format_tags = format_tags.clone();
        let in_reply_to = in_reply_to.clone();
        let references = references.clone();
        let attached = attached.clone();
        Rc::new(move || {
            let b = text.buffer();
            Outgoing {
                to: hato_engine::split_addresses(&to.text()),
                cc: hato_engine::split_addresses(&cc.text()),
                bcc: hato_engine::split_addresses(&bcc.text()),
                html: buffer_to_html(&b, &format_tags),
                subject: subject.text().to_string(),
                body: b.text(&b.start_iter(), &b.end_iter(), false).to_string(),
                in_reply_to: in_reply_to.clone(),
                references: references.clone(),
                attachments: attached.borrow().clone(),
            }
        })
    };
    type DraftSnapshot = (Draft, Vec<(String, usize)>);
    let initial = snapshot();
    let initial_attachments: Vec<(String, usize)> =
        attached.borrow().iter().map(|a| (a.name.clone(), a.data.len())).collect();
    let last_saved: Rc<RefCell<DraftSnapshot>> =
        Rc::new(RefCell::new((initial.clone(), initial_attachments.clone())));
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
        let finished = finished.clone();
        let draft_status = draft_status.clone();
        let initial_body = initial.body.clone();
        let initial_html = initial.html.clone();
        glib::timeout_add_seconds_local(30, move || {
            let Some(win) = weak_window.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if finished.get() || !win.is_visible() {
                return glib::ControlFlow::Break;
            }
            let now = snapshot();
            let cur_files: Vec<(String, usize)> =
                attached.borrow().iter().map(|a| (a.name.clone(), a.data.len())).collect();
            let has_content = !now.to.trim().is_empty()
                || !now.cc.trim().is_empty()
                || !now.bcc.trim().is_empty()
                || !now.subject.trim().is_empty()
                || !cur_files.is_empty()
                || now.body != initial_body
                || now.html != initial_html;
            let changed = {
                let prev = last_saved.borrow();
                prev.0 != now || prev.1 != cur_files
            };
            if has_content && changed {
                let unix = glib::DateTime::now_local().map(|t| t.to_unix()).unwrap_or(0);
                let files = attached.borrow().clone();
                if let Ok(id) = ui.store.save_draft_with_attachments(&now, &files, unix) {
                    let was_new = draft_id.get() == 0;
                    draft_id.set(id);
                    let mut saved_snap = now;
                    saved_snap.id = id;
                    *last_saved.borrow_mut() = (saved_snap, cur_files);
                    draft_status.set_label("Draft saved");
                    if was_new {
                        ui.rebuild_nav();
                    }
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
        window.connect_close_request(move |window| {
            if finished.get() || ui.db.is_none() {
                return glib::Propagation::Proceed;
            }
            let now = snapshot();
            let cur_files: Vec<(String, usize)> =
                attached.borrow().iter().map(|a| (a.name.clone(), a.data.len())).collect();
            let oid = outbox_id.get();
            if oid != 0 {
                let attachments_changed = cur_files != initial_attachments;
                if now == initial && !attachments_changed {
                    return glib::Propagation::Proceed;
                }
                let dialog = adw::AlertDialog::builder()
                    .heading("Update Queued Message?")
                    .body("This message is waiting in the Outbox to be sent when you are back online.")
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
                dialog.connect_response(None, move |_, response| {
                    match response {
                        "update" => {
                            let unix = glib::DateTime::now_local().map(|t| t.to_unix()).unwrap_or(0);
                            match ui.store.replace_outgoing(oid, &now.account, &out, unix) {
                                Ok(_) => ui.toast("Updated in Outbox"),
                                Err(e) => ui.toast(&format!("The Outbox message could not be saved: {e}")),
                            }
                        }
                        "remove" => {
                            let _ = ui.store.remove_outgoing(oid);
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
            let unchanged = {
                let prev = last_saved.borrow();
                prev.0 == now && prev.1 == cur_files
            };
            if unchanged && !(unsaved && draft_id.get() == 0) {
                if draft_id.get() != 0 {
                    ui.rebuild_nav();
                    ui.refresh();
                }
                return glib::Propagation::Proceed;
            }
            let dialog = adw::AlertDialog::builder()
                .heading("Save This Draft?")
                .body(if attached.borrow().is_empty() {
                    "You can pick it up again from Drafts."
                } else {
                    "You can pick it up again from Drafts, including attached files."
                })
                .default_response("save")
                .close_response("back")
                .build();
            dialog.add_response("back", "Keep Writing");
            dialog.add_response("discard", "Discard");
            dialog.add_response("save", "Save");
            dialog.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
            dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
            let ui = ui.clone();
            let finished = finished.clone();
            let window2 = window.clone();
            let files = attached.borrow().clone();
            dialog.connect_response(None, move |_, response| {
                match response {
                    "save" => {
                        let unix = glib::DateTime::now_local().map(|t| t.to_unix()).unwrap_or(0);
                        match ui.store.save_draft_with_attachments(&now, &files, unix) {
                            Ok(_) => ui.toast("Saved to Drafts"),
                            Err(e) => ui.toast(&format!("The draft could not be saved: {e}")),
                        }
                    }
                    "discard" => {
                        if now.id != 0 {
                            let _ = ui.store.delete_draft(now.id);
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
    {
        let window = window.clone();
        let attached = attached.clone();
        let rebuild_chips = rebuild_chips.clone();
        let toasts = toasts.clone();
        attach.connect_clicked(move |_| {
            let dialog = gtk::FileDialog::builder().title("Attach Files").modal(true).build();
            let attached = attached.clone();
            let rebuild_chips = rebuild_chips.clone();
            let toasts = toasts.clone();
            dialog.open_multiple(Some(&window), gio::Cancellable::NONE, move |result| {
                let Ok(files) = result else { return };
                for i in 0..files.n_items() {
                    let Some(file) = files.item(i).and_downcast::<gio::File>() else { continue };
                    let name = file
                        .basename()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "attachment".into());
                    let total: usize = attached.borrow().iter().map(|a| a.data.len()).sum();
                    if let Ok(info) = file.query_info("standard::size", gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE) {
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
                }
                rebuild_chips();
            });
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
            let Some(account) = accounts.get(from.selected() as usize).cloned() else { return };
            if account.smtp.is_none() {
                note("Sending is not set up for this account yet");
                return;
            }
            if ui.db.is_none() {
                note("Sample mail cannot be sent");
                return;
            }

            let ui2 = ui.clone();
            let window = window.clone();
            let toasts = toasts.clone();
            let send_button = send_button.clone();
            let snapshot = snapshot.clone();
            let finished = finished.clone();
            let draft_id = draft_id.clone();
            let outbox_id = outbox_id.clone();
            let over: gtk::Widget = window.clone().upcast();
            ui.credential(&account.clone(), true, Some(over), move |secret| {
                let Some(password) = secret else { return };
                let as_draft = snapshot();
                let did = draft_id.get();
                let oid = outbox_id.get();
                let delay = ui2.settings.borrow().undo_send_seconds;
                if delay > 0 {
                    // Close Compose immediately and hold the send briefly with an Undo toast.
                    finished.set(true);
                    window.close();
                    schedule_delayed_send(ui2, account, password, out, as_draft, did, oid, delay);
                    return;
                }
                send_button.set_sensitive(false);
                send_button.set_label("Sending…");
                let ui3 = ui2.clone();
                let acct = account.clone();
                let password_copy = password.clone();
                let waiting = out.clone();
                worker::run_plain(
                    move |rt| {
                        rt.block_on(send_message(&account, &password, &out))
                            .map(|r| r.saved_copy.is_ok())
                            .map_err(|e| {
                                (
                                    matches!(e, hato_engine::Error::Connect(_)),
                                    matches!(e, hato_engine::Error::SignIn(_)),
                                    crate::plain(&e),
                                )
                            })
                    },
                    move |result| match result {
                        Ok(Ok(saved)) => {
                            finish_sent(&ui3, &acct, &password_copy, saved, &as_draft, did, oid);
                            finished.set(true);
                            window.close();
                        }
                        Ok(Err((true, _, _))) => {
                            match queue_offline_outbox(&ui3, &acct.name, &waiting, &as_draft, did, oid) {
                                Ok(()) => {
                                    ui3.toast("No connection. The message is in the Outbox and will be sent when you are back online");
                                    finished.set(true);
                                    window.close();
                                    ui3.rebuild_nav();
                                    ui3.refresh();
                                }
                                Err(e) => {
                                    send_button.set_sensitive(true);
                                    send_button.set_label("Send");
                                    toasts.add_toast(adw::Toast::new(&e.to_string()));
                                }
                            }
                        }
                        Ok(Err((false, sign_in, why))) => {
                            if sign_in {
                                ui3.mark_sign_in_rejected(&acct);
                            }
                            send_button.set_sensitive(true);
                            send_button.set_label("Send");
                            toasts.add_toast(adw::Toast::new(&why));
                        }
                        Err(why) => {
                            send_button.set_sensitive(true);
                            send_button.set_label("Send");
                            toasts.add_toast(adw::Toast::new(&why));
                        }
                    },
                );
            });
        });
    }

    window.present();
    if cursor_at_top && !to.text().is_empty() {
        text.grab_focus();
    } else {
        to.grab_focus();
    }
}

fn undo_send_title(out: &Outgoing) -> String {
    let total = out.to.len() + out.cc.len() + out.bcc.len();
    if total == 1 {
        if let Some(rcpt) = out.to.first().or(out.cc.first()).or(out.bcc.first()) {
            let trimmed = rcpt.trim();
            if !trimmed.is_empty() && trimmed.chars().count() <= 40 {
                return format!("Sending to {trimmed}…");
            }
        }
    }
    "Sending message…".into()
}

fn finish_sent(
    ui: &Rc<Ui>,
    acct: &hato_engine::Account,
    password: &str,
    saved: bool,
    as_draft: &Draft,
    draft_id: i64,
    outbox_id: i64,
) {
    ui.save_verified_secret(acct, password);
    if outbox_id != 0 {
        let _ = ui.store.remove_outgoing(outbox_id);
    }
    // Sent: its draft copies go from the server too, including an original from another device.
    let mut id = draft_id;
    if id == 0 && as_draft.origin_id.is_some() {
        id = ui.store.save_draft(as_draft, 0).unwrap_or(0);
    }
    if id != 0 {
        let _ = ui.store.draft_sent(id);
    }
    ui.toast(if saved {
        "Message sent"
    } else {
        "Message sent, but no copy could be saved in Sent"
    });
    ui.rebuild_nav();
    ui.refresh();
}

fn queue_offline_outbox(
    ui: &Rc<Ui>,
    acct_name: &str,
    waiting: &Outgoing,
    as_draft: &Draft,
    draft_id: i64,
    outbox_id: i64,
) -> hato_engine::Result<()> {
    let unix = glib::DateTime::now_local().map(|t| t.to_unix()).unwrap_or(0);
    if outbox_id != 0 {
        ui.store.replace_outgoing(outbox_id, acct_name, waiting, unix)?;
    } else {
        ui.store.queue_outgoing(acct_name, waiting, unix)?;
    }
    let mut id = draft_id;
    if id == 0 && as_draft.origin_id.is_some() {
        id = ui.store.save_draft(as_draft, 0).unwrap_or(0);
    }
    if id != 0 {
        let _ = ui.store.draft_sent(id);
    }
    Ok(())
}

fn reopen_message(ui: &Rc<Ui>, outbox_id: i64, acct_name: &str, out: Outgoing, as_draft: Draft) {
    if outbox_id != 0 {
        let unix = glib::DateTime::now_local().map(|t| t.to_unix()).unwrap_or(0);
        open(
            ui,
            Start::Outbox(OutboxItem {
                id: outbox_id,
                account: acct_name.to_string(),
                message: out,
                created: unix,
                error: None,
            }),
        );
    } else {
        open(ui, Start::Draft(as_draft, out.attachments));
    }
}

#[allow(clippy::too_many_arguments)]
fn schedule_delayed_send(
    ui: Rc<Ui>,
    acct: hato_engine::Account,
    password: String,
    out: Outgoing,
    as_draft: Draft,
    draft_id: i64,
    outbox_id: i64,
    delay: u32,
) {
    let settled = Rc::new(Cell::new(false));
    let payload = Rc::new(RefCell::new(Some((acct, password, out, as_draft))));

    // If Hato closes while the Undo window is still open, save to Outbox so nothing is lost.
    let send_token = {
        let settled = settled.clone();
        let payload = payload.clone();
        let ui_shutdown = ui.clone();
        ui.register_pending_send(Rc::new(move || {
            if !settled.replace(true) {
                if let Some((acct, _, out, as_draft)) = payload.borrow_mut().take() {
                    let _ = queue_offline_outbox(&ui_shutdown, &acct.name, &out, &as_draft, draft_id, outbox_id);
                }
            }
        }))
    };

    let title = payload
        .borrow()
        .as_ref()
        .map(|(_, _, out, _)| undo_send_title(out))
        .unwrap_or_else(|| "Sending message…".into());
    let toast = adw::Toast::builder()
        .title(&title)
        .button_label("Undo")
        .timeout(delay)
        .build();
    {
        let settled = settled.clone();
        let payload = payload.clone();
        let ui = ui.clone();
        toast.connect_button_clicked(move |_| {
            if !settled.replace(true) {
                ui.unregister_pending_send(send_token);
                if let Some((acct, _, out, as_draft)) = payload.borrow_mut().take() {
                    reopen_message(&ui, outbox_id, &acct.name, out, as_draft);
                }
            }
        });
    }
    {
        let settled = settled.clone();
        let payload = payload.clone();
        let ui = ui.clone();
        toast.connect_dismissed(move |_| {
            if !settled.replace(true) {
                ui.unregister_pending_send(send_token);
                if let Some((acct, password, out, as_draft)) = payload.borrow_mut().take() {
                    dispatch_send_background(ui.clone(), acct, password, out, as_draft, draft_id, outbox_id);
                }
            }
        });
    }
    ui.add_toast(toast);
}

fn dispatch_send_background(
    ui: Rc<Ui>,
    acct: hato_engine::Account,
    password: String,
    out: Outgoing,
    as_draft: Draft,
    draft_id: i64,
    outbox_id: i64,
) {
    let acct_for_thread = acct.clone();
    let password_for_thread = password.clone();
    let out_for_thread = out.clone();
    worker::run_plain(
        move |rt| {
            rt.block_on(send_message(&acct_for_thread, &password_for_thread, &out_for_thread))
                .map(|r| r.saved_copy.is_ok())
                .map_err(|e| {
                    (
                        matches!(e, hato_engine::Error::Connect(_)),
                        matches!(e, hato_engine::Error::SignIn(_)),
                        crate::plain(&e),
                    )
                })
        },
        move |result| match result {
            Ok(Ok(saved)) => finish_sent(&ui, &acct, &password, saved, &as_draft, draft_id, outbox_id),
            Ok(Err((true, _, _))) => match queue_offline_outbox(&ui, &acct.name, &out, &as_draft, draft_id, outbox_id) {
                Ok(()) => {
                    ui.toast("No connection. The message is in the Outbox and will be sent when you are back online");
                    ui.rebuild_nav();
                    ui.refresh();
                }
                Err(e) => {
                    ui.toast(&e.to_string());
                    reopen_message(&ui, outbox_id, &acct.name, out, as_draft);
                }
            },
            Ok(Err((false, sign_in, why))) => {
                if sign_in {
                    ui.mark_sign_in_rejected(&acct);
                }
                ui.toast(&why);
                reopen_message(&ui, outbox_id, &acct.name, out, as_draft);
            }
            Err(why) => {
                ui.toast(&why);
                reopen_message(&ui, outbox_id, &acct.name, out, as_draft);
            }
        },
    );
}

/// Sends a quick inline reply from the reading pane's bottom bar, honouring the
/// user's signature and Undo Send delay. Returns `true` when accepted for sending.
pub fn send_quick_reply(ui: &Rc<Ui>, original: &MessageSummary, reply_text: &str) -> bool {
    if ui.db.is_none() {
        ui.toast("Sample mail cannot be sent");
        return false;
    }
    let Some(account) = ui.store.account(&original.account).ok().flatten() else {
        ui.toast("Account not found");
        return false;
    };
    if account.smtp.is_none() {
        ui.toast("Sending is not set up for this account yet");
        return false;
    }
    let body = ui.body_of(original);
    let sig = signature_block(ui, &account.name);
    let quote = quoted(original, body.as_ref().map(|b| b.text.as_str()).unwrap_or(""));
    let full_body = format!("{reply_text}{sig}{quote}");
    let out = Outgoing::reply_to(original, &full_body);
    let out = match &body {
        Some(b) => out.in_conversation(&b.raw),
        None => out,
    };
    if out.to.is_empty() {
        ui.toast("Could not determine a reply address");
        return false;
    }
    let as_draft = Draft {
        id: 0,
        account: account.name.clone(),
        to: out.to.join(", "),
        cc: out.cc.join(", "),
        bcc: out.bcc.join(", "),
        remote_id: None,
        origin_id: None,
        subject: out.subject.clone(),
        body: out.body.clone(),
        html: None,
        in_reply_to: out.in_reply_to.clone(),
        references: out.references.clone(),
        updated: 0,
    };
    let ui2 = ui.clone();
    let acct = account.clone();
    ui.credential(&account, true, None, move |secret| {
        let Some(password) = secret else { return };
        let delay = ui2.settings.borrow().undo_send_seconds;
        if delay > 0 {
            schedule_delayed_send(ui2, acct, password, out, as_draft, 0, 0, delay);
        } else {
            dispatch_send_background(ui2, acct, password, out, as_draft, 0, 0);
        }
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_simple_html_restores_tags_lines_and_entities() {
        let html = "<!doctype html><html><head><style>body{color:red;}</style></head><body>\
            <div>Hello <b>bold &amp; <i>both</i></b><br><u>under</u> line</div>\
            <div>Second</div></body></html>";
        let (text, spans) = parse_simple_html(html);
        assert_eq!(text, "Hello bold & both\nunder line\nSecond");
        assert!(spans.contains(&(6, 17, 0)), "bold span missing: {spans:?}");
        assert!(spans.contains(&(13, 17, 1)), "italic span missing: {spans:?}");
        assert!(spans.contains(&(18, 23, 2)), "underline span missing: {spans:?}");
    }

    #[test]
    fn parse_simple_html_handles_utf8_blocks_comments_quoted_attrs_entities_and_trailing_newlines() {
        let html = "<!doctype html><html><head><title>Hidden Title</title>\
            <style>/* café 日本語 */ body { color: #000; }</style>\
            <script>var s = '€';</script></head>\
            <body><!-- secret comment -->\
            <div title=\"a > b\">Hi &#x1F44B; &#65;<br></div></body></html>";
        let (text, _spans) = parse_simple_html(html);
        assert_eq!(text, "Hi 👋 A\n");
    }

    #[test]
    fn signature_replacement_swaps_trailing_and_pre_quote_signatures() {
        let old_sig = "\n\n-- \nWork Sig";
        let new_sig = "\n\n-- \nPersonal Sig";

        // 1. Trailing signature at end of message.
        let body = format!("Hello there{old_sig}");
        let (s, e) = signature_replacement(&body, old_sig, new_sig).expect("trailing replace");
        let replaced = format!("{}{new_sig}{}", &body[..s], &body[e..]);
        assert_eq!(replaced, "Hello there\n\n-- \nPersonal Sig");

        // 2. Signature placed before a reply quote block.
        let reply = format!("Sounds good!{old_sig}\n\nOn Mon, Alice wrote:\n> Hi");
        let (s, e) = signature_replacement(&reply, old_sig, new_sig).expect("pre-quote replace");
        let replaced = format!("{}{new_sig}{}", &reply[..s], &reply[e..]);
        assert_eq!(replaced, "Sounds good!\n\n-- \nPersonal Sig\n\nOn Mon, Alice wrote:\n> Hi");

        // 3. No prior signature: inserts before reply quote block.
        let bare_reply = "Sure!\n\nOn Mon, Alice wrote:\n> Hi";
        let (s, e) = signature_replacement(bare_reply, "", new_sig).expect("insert before quote");
        assert_eq!(s, e);
        let replaced = format!("{}{new_sig}{}", &bare_reply[..s], &bare_reply[e..]);
        assert_eq!(replaced, "Sure!\n\n-- \nPersonal Sig\n\nOn Mon, Alice wrote:\n> Hi");

        // 4. User manually edited old signature: leave body untouched.
        let edited = "Hello there\n\n-- \nEdited Work Sig";
        assert_eq!(signature_replacement(edited, old_sig, new_sig), None);
    }

    #[test]
    fn undo_send_title_formats_single_and_multiple_recipients() {
        let one = Outgoing {
            to: vec!["alice@example.com".into()],
            cc: vec![],
            bcc: vec![],
            subject: String::new(),
            body: String::new(),
            html: None,
            in_reply_to: None,
            references: vec![],
            attachments: vec![],
        };
        assert_eq!(undo_send_title(&one), "Sending to alice@example.com…");

        let mut two = one.clone();
        two.cc = vec!["bob@example.com".into()];
        assert_eq!(undo_send_title(&two), "Sending message…");
    }
}

