//! Rich-text HTML serialization/restore, reply/forward quoting, quote dimming,
//! and account signature swapping for the compose window.

use crate::Ui;
use gtk::glib;
use gtk::prelude::*;
use hato_engine::MessageSummary;

/// The text with its bold, italic and underline as HTML, or `None` when
/// nothing is formatted and the message can go as plain text.
pub(super) fn buffer_to_html(buffer: &gtk::TextBuffer, tags: &[gtk::TextTag; 3]) -> Option<String> {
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
pub(super) fn parse_simple_html(html: &str) -> (String, Vec<(usize, usize, usize)>) {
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

pub(super) fn load_html_into_buffer(buffer: &gtk::TextBuffer, tags: &[gtk::TextTag; 3], html: &str, fallback_plain: &str) {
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
pub(super) fn signature_replacement(text: &str, old_sig: &str, new_sig: &str) -> Option<(usize, usize)> {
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


pub(super) fn signature_block(ui: &Ui, account: &str) -> String {
    match ui.store.account(account) {
        Ok(Some(a)) if !a.signature.trim().is_empty() => format!("\n\n{}", a.signature.trim_end()),
        _ => String::new(),
    }
}

pub(super) fn sent_line(m: &MessageSummary) -> String {
    glib::DateTime::from_unix_local(m.date)
        .and_then(|t| t.format("%b %-e, %Y at %H:%M"))
        .map(|s| s.to_string())
        .unwrap_or_default()
}

pub(super) fn quoted(original: &MessageSummary, text: &str) -> String {
    let who = if original.from_name.is_empty() { &original.from_addr } else { &original.from_name };
    let mut out = format!("\n\nOn {}, {who} wrote:\n", sent_line(original));
    for line in text.trim_end().lines() {
        out.push_str("> ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

pub(super) fn forwarded(original: &MessageSummary, text: &str) -> String {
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
pub(super) fn apply_quote_dimming(buffer: &gtk::TextBuffer, dim_tag: &gtk::TextTag) {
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

        let body = format!("Hello there{old_sig}");
        let (s, e) = signature_replacement(&body, old_sig, new_sig).expect("trailing replace");
        let replaced = format!("{}{new_sig}{}", &body[..s], &body[e..]);
        assert_eq!(replaced, "Hello there\n\n-- \nPersonal Sig");

        let reply = format!("Sounds good!{old_sig}\n\nOn Mon, Alice wrote:\n> Hi");
        let (s, e) = signature_replacement(&reply, old_sig, new_sig).expect("pre-quote replace");
        let replaced = format!("{}{new_sig}{}", &reply[..s], &reply[e..]);
        assert_eq!(replaced, "Sounds good!\n\n-- \nPersonal Sig\n\nOn Mon, Alice wrote:\n> Hi");

        let bare_reply = "Sure!\n\nOn Mon, Alice wrote:\n> Hi";
        let (s, e) = signature_replacement(bare_reply, "", new_sig).expect("insert before quote");
        assert_eq!(s, e);
        let replaced = format!("{}{new_sig}{}", &bare_reply[..s], &bare_reply[e..]);
        assert_eq!(replaced, "Sure!\n\n-- \nPersonal Sig\n\nOn Mon, Alice wrote:\n> Hi");

        let edited = "Hello there\n\n-- \nEdited Work Sig";
        assert_eq!(signature_replacement(edited, old_sig, new_sig), None);
    }
}
