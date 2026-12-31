//! Rich-text HTML serialization/restore, reply/forward quoting, quote dimming,
//! and account signature swapping for the compose window.

use crate::Ui;
use gtk::glib;
use gtk::prelude::*;
use hato_engine::MessageSummary;

/// Tracks a hyperlink range inside a GTK `TextBuffer` using gravity-aware marks.
pub(super) struct LinkMark {
    pub start: gtk::TextMark,
    pub end: gtk::TextMark,
    pub url: String,
}

/// Accepts only safe link schemes (`https:`, `http:`, `mailto:`) without whitespace or control chars.
pub(super) fn is_safe_link_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

fn escape_html_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

/// Serializes characters, per-char style bitmasks (`1=b, 2=i, 4=u`), and link
/// ranges (`[start, end)`) into semantic HTML (`<b>`, `<i>`, `<u>`, `<a href>`,
/// `<ul><li>` for `"• "` bullet lines). Returns `None` when plain text suffices.
pub(super) fn render_formatted_html(
    chars: &[char],
    masks: &[u8],
    links: &[(usize, usize, String)],
) -> Option<String> {
    let has_styles = masks.iter().any(|&m| m != 0);
    let has_links = !links.is_empty();
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut line_start = 0;
    for (idx, &c) in chars.iter().enumerate() {
        if c == '\n' {
            lines.push((line_start, idx));
            line_start = idx + 1;
        }
    }
    lines.push((line_start, chars.len()));

    let is_bullet = |s: usize, e: usize| e >= s + 2 && chars[s] == '•' && chars[s + 1] == ' ';
    let has_bullets = lines.iter().any(|&(s, e)| is_bullet(s, e));
    if !has_styles && !has_links && !has_bullets {
        return None;
    }

    const OPEN: [&str; 3] = ["<b>", "<i>", "<u>"];
    const CLOSE: [&str; 3] = ["</b>", "</i>", "</u>"];
    let switch = |out: &mut String, from: u8, to: u8| {
        for (k, tag) in CLOSE.iter().enumerate().rev() {
            if (from & (1 << k)) != 0 {
                out.push_str(tag);
            }
        }
        for (k, tag) in OPEN.iter().enumerate() {
            if (to & (1 << k)) != 0 {
                out.push_str(tag);
            }
        }
    };

    let link_at = |pos: usize| -> Option<&str> {
        links
            .iter()
            .find(|(s, e, _)| pos >= *s && pos < *e)
            .map(|(_, _, u)| u.as_str())
    };

    let emit_span = |out: &mut String, s: usize, e: usize| {
        let mut cur_mask: u8 = 0;
        let mut cur_link: Option<&str> = None;
        for pos in s..e {
            let next_link = link_at(pos);
            let next_mask = masks[pos];
            if next_link != cur_link {
                switch(out, cur_mask, 0);
                cur_mask = 0;
                if cur_link.is_some() {
                    out.push_str("</a>");
                }
                if let Some(url) = next_link {
                    out.push_str("<a href=\"");
                    out.push_str(&escape_html_attr(url));
                    out.push_str("\">");
                }
                cur_link = next_link;
            }
            if next_mask != cur_mask {
                switch(out, cur_mask, next_mask);
                cur_mask = next_mask;
            }
            match chars[pos] {
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '&' => out.push_str("&amp;"),
                c => out.push(c),
            }
        }
        switch(out, cur_mask, 0);
        if cur_link.is_some() {
            out.push_str("</a>");
        }
    };

    let mut out = String::from("<div style=\"font-family:sans-serif\">");
    let mut in_list = false;
    let total_lines = lines.len();
    for (idx, &(s, e)) in lines.iter().enumerate() {
        if is_bullet(s, e) {
            if !in_list {
                out.push_str("<ul>");
                in_list = true;
            }
            out.push_str("<li>");
            emit_span(&mut out, s + 2, e);
            out.push_str("</li>");
        } else {
            if in_list {
                out.push_str("</ul>");
                in_list = false;
            }
            emit_span(&mut out, s, e);
            if idx + 1 < total_lines {
                out.push_str("<br>\n");
            }
        }
    }
    if in_list {
        out.push_str("</ul>");
    }
    out.push_str("</div>");
    Some(out)
}

/// The text with its bold, italic, underline, links, and bullet lists as HTML,
/// or `None` when nothing is formatted and the message can go as plain text.
pub(super) fn buffer_to_html(
    buffer: &gtk::TextBuffer,
    tags: &[gtk::TextTag; 3],
    link_marks: &[LinkMark],
) -> Option<String> {
    let mut chars: Vec<char> = Vec::new();
    let mut masks: Vec<u8> = Vec::new();
    let mut at = buffer.start_iter();
    while !at.is_end() {
        let mut mask = 0u8;
        if at.has_tag(&tags[0]) {
            mask |= 1;
        }
        if at.has_tag(&tags[1]) {
            mask |= 2;
        }
        if at.has_tag(&tags[2]) {
            mask |= 4;
        }
        chars.push(at.char());
        masks.push(mask);
        at.forward_char();
    }
    let mut links: Vec<(usize, usize, String)> = Vec::new();
    for lm in link_marks {
        if lm.start.is_deleted() || lm.end.is_deleted() {
            continue;
        }
        let s = buffer.iter_at_mark(&lm.start).offset().max(0) as usize;
        let e = buffer.iter_at_mark(&lm.end).offset().max(0) as usize;
        if s < e && e <= chars.len() && is_safe_link_url(&lm.url) {
            links.push((s, e, lm.url.clone()));
        }
    }
    render_formatted_html(&chars, &masks, &links)
}

/// Toggles `"• "` bullet prefixes on every selected line (or the current line).
pub(super) fn toggle_bullet_list(buffer: &gtk::TextBuffer) {
    let (start_line, end_line) = match buffer.selection_bounds() {
        Some((s, e)) => {
            let mut end_l = e.line();
            if e.starts_line() && end_l > s.line() {
                end_l -= 1;
            }
            (s.line(), end_l)
        }
        None => {
            let cur = buffer.iter_at_offset(buffer.cursor_position());
            (cur.line(), cur.line())
        }
    };
    let mut all_bulleted = true;
    for line in start_line..=end_line {
        let Some(mut s) = buffer.iter_at_line(line) else { continue };
        let mut e = s;
        if !e.ends_line() {
            e.forward_to_line_end();
        }
        let text = buffer.text(&s, &e, false);
        if !text.starts_with("• ") {
            all_bulleted = false;
            break;
        }
        let _ = &mut s;
    }
    buffer.begin_user_action();
    for line in start_line..=end_line {
        let Some(mut s) = buffer.iter_at_line(line) else { continue };
        let mut e = s;
        if !e.ends_line() {
            e.forward_to_line_end();
        }
        let text = buffer.text(&s, &e, false);
        if all_bulleted {
            if text.starts_with("• ") {
                let mut after = s;
                after.forward_chars(2);
                buffer.delete(&mut s, &mut after);
            }
        } else if !text.starts_with("• ") {
            buffer.insert(&mut s, "• ");
        }
    }
    buffer.end_user_action();
}

/// Parses simple formatting HTML (`<b>`/`<strong>`, `<i>`/`<em>`, `<u>`, `<li>`,
/// `<br>`, `</p>`/`</div>`, and common entities) into plain text plus
/// `(char_start, char_end, tag_idx)` ranges where `0 = bold`, `1 = italic`, `2 = underline`.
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
                    "li" => {
                        if !text.is_empty() && !text.ends_with('\n') {
                            push_char(&mut text, &mut char_pos, '\n');
                        }
                        push_char(&mut text, &mut char_pos, '•');
                        push_char(&mut text, &mut char_pos, ' ');
                        auto_trailing_nl = false;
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

    #[test]
    fn render_formatted_html_emits_links_bullets_and_escapes_urls() {
        let text = "Intro\n• First item\n• Visit Hato now\nOutro";
        let chars: Vec<char> = text.chars().collect();
        let mut masks = vec![0u8; chars.len()];
        // Bold "First" (indices 8..13)
        for m in &mut masks[8..13] {
            *m = 1;
        }
        // Link "Hato" in "• Visit Hato now"
        let hato_start = text.find("Hato").map(|b| text[..b].chars().count()).unwrap();
        let links = vec![(hato_start, hato_start + 4, "https://example.test/a?x=1&y=2".to_string())];
        let html = render_formatted_html(&chars, &masks, &links).expect("html");
        assert!(html.contains("Intro<br>\n<ul><li><b>First</b> item</li>"), "{html}");
        assert!(
            html.contains("<li>Visit <a href=\"https://example.test/a?x=1&amp;y=2\">Hato</a> now</li></ul>Outro"),
            "{html}"
        );

        let (plain_back, _) = parse_simple_html(&html);
        assert!(plain_back.contains("• First item"), "{plain_back}");
        assert!(plain_back.contains("• Visit Hato now"), "{plain_back}");
    }

    #[test]
    fn is_safe_link_url_rejects_unsafe_schemes_and_whitespace() {
        assert!(is_safe_link_url("https://example.test/path?q=1"));
        assert!(is_safe_link_url("http://example.test"));
        assert!(is_safe_link_url("mailto:alex@icloud.com"));
        assert!(!is_safe_link_url("javascript:alert(1)"));
        assert!(!is_safe_link_url("file:///etc/passwd"));
        assert!(!is_safe_link_url("https://example.test/bad url"));
        assert!(!is_safe_link_url(""));
    }
}
