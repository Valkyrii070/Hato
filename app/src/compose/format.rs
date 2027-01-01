//! Rich-text HTML serialization/restore, reply/forward quoting, quote dimming,
//! and account signature swapping for the compose window.

use crate::Ui;
use gtk::glib;
use gtk::prelude::*;
use hato_engine::MessageSummary;

// Keep the destination on the same tag that paints the link. GTK then handles
// insertions at the edges, split ranges and deletions just like other formatting.
const LINK_PREFIX: &str = "hato-link:";

fn apply_link(buffer: &gtk::TextBuffer, start: &gtk::TextIter, end: &gtk::TextIter, url: &str) {
    let name = format!("{LINK_PREFIX}{url}");
    let tag = buffer.tag_table().lookup(&name).unwrap_or_else(|| {
        buffer
            .create_tag(
                Some(&name),
                &[("foreground", &"#1c71d8"), ("underline", &gtk::pango::Underline::Single)],
            )
            .expect("new link tag")
    });
    buffer.apply_tag(&tag, start, end);
}

pub(super) fn insert_link(buffer: &gtk::TextBuffer, label: &str, url: &str) {
    if !is_safe_link_url(url) {
        return;
    }
    let display = if label.trim().is_empty() { url } else { label };
    buffer.begin_user_action();
    let (mut start, mut end) = buffer.selection_bounds().unwrap_or_else(|| {
        let at = buffer.iter_at_offset(buffer.cursor_position());
        (at, at)
    });
    // Relinking a selection should preserve the formatting within its label.
    if buffer.text(&start, &end, false).as_str() != display {
        let offset = start.offset();
        buffer.delete(&mut start, &mut end);
        buffer.insert(&mut end, display);
        start = buffer.iter_at_offset(offset);
    }
    buffer.tag_table().foreach(|tag| {
        if tag.name().is_some_and(|name| name.starts_with(LINK_PREFIX)) {
            buffer.remove_tag(tag, &start, &end);
        }
    });
    apply_link(buffer, &start, &end, url);
    buffer.place_cursor(&end);
    buffer.end_user_action();
}

/// Accepts only safe link schemes (`https:`, `http:`, `mailto:`) without whitespace or control chars.
pub(super) fn is_safe_link_url(url: &str) -> bool {
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let lower = url.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("https://").or_else(|| lower.strip_prefix("http://")) {
        return !rest.is_empty() && !rest.starts_with(['/', '?', '#']);
    }
    lower.strip_prefix("mailto:").is_some_and(|rest| !rest.is_empty())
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
        // Links come from the buffer in ascending, non-overlapping ranges.
        links
            .get(links.partition_point(|(_, end, _)| *end <= pos))
            .filter(|(start, _, _)| *start <= pos)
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
            // Distinguish a final empty line from the end of the list itself.
            if idx + 2 == total_lines && lines[idx + 1].0 == chars.len() {
                out.push_str("<br>");
            }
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
pub(super) fn buffer_to_html(buffer: &gtk::TextBuffer, tags: &[gtk::TextTag; 3]) -> Option<String> {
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
    let mut at = buffer.start_iter();
    while !at.is_end() {
        let link = at.tags().into_iter().find_map(|tag| {
            let name = tag.name()?;
            let url = name.strip_prefix(LINK_PREFIX)?;
            is_safe_link_url(url).then(|| (tag, url.to_owned()))
        });
        if let Some((tag, url)) = link {
            let start = at.offset() as usize;
            at.forward_to_tag_toggle(Some(&tag));
            links.push((start, at.offset() as usize, url));
        } else {
            at.forward_to_tag_toggle(gtk::TextTag::NONE);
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

fn entity_at(input: &str) -> Option<(char, usize)> {
    let semi = input.as_bytes().iter().take(11).position(|b| *b == b';')?;
    let decoded = match &input[1..semi] {
        "lt" => '<',
        "gt" => '>',
        "amp" => '&',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        s if s.starts_with("#x") || s.starts_with("#X") => char::from_u32(u32::from_str_radix(&s[2..], 16).ok()?)?,
        s => char::from_u32(s.strip_prefix('#')?.parse().ok()?)?,
    };
    Some((decoded, semi + 1))
}

/// Read the href attribute, skipping lookalikes in names and quoted values.
fn anchor_url(mut attrs: &str) -> Option<String> {
    while !attrs.is_empty() {
        attrs = attrs.trim_start();
        let n = attrs.find(|c: char| c.is_ascii_whitespace() || c == '=').unwrap_or(attrs.len());
        let name = &attrs[..n];
        attrs = attrs[n..].trim_start();
        let Some(value) = attrs.strip_prefix('=') else { continue };
        let value = value.trim_start();
        let (mut raw, rest) = match value.chars().next()? {
            q @ ('"' | '\'') => value[1..].split_once(q)?,
            _ => value.split_at(value.find(|c: char| c.is_ascii_whitespace()).unwrap_or(value.len())),
        };
        attrs = rest;
        if name.eq_ignore_ascii_case("href") {
            let mut url = String::with_capacity(raw.len());
            while let Some(pos) = raw.find('&') {
                url.push_str(&raw[..pos]);
                let (ch, len) = entity_at(&raw[pos..]).unwrap_or(('&', 1));
                url.push(ch);
                raw = &raw[pos + len..];
            }
            url.push_str(raw);
            return is_safe_link_url(&url).then_some(url);
        }
    }
    None
}

struct ParsedHtml {
    text: String,
    spans: Vec<(usize, usize, usize)>,
    links: Vec<(usize, usize, String)>,
}

/// Recover styles (0 = bold, 1 = italic, 2 = underline) and links in GTK character offsets.
fn parse_simple_html(html: &str) -> ParsedHtml {
    let mut links = Vec::new();
    let mut anchor: Option<(usize, String)> = None;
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
        text.push(if c == '\0' { '\u{fffd}' } else { c });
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

            if name == "a" {
                if let Some((start, url)) = anchor.take() {
                    if start < char_pos {
                        links.push((start, char_pos, url));
                    }
                }
                if !closing {
                    anchor = anchor_url(&trimmed[1..]).map(|url| (char_pos, url));
                }
                continue;
            }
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
            if let Some((c, len)) = entity_at(&html[i..]) {
                push_char(&mut text, &mut char_pos, c);
                auto_trailing_nl = false;
                i += len;
                continue;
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
        char_pos -= 1;
        for s in &mut spans {
            s.1 = s.1.min(char_pos);
        }
        spans.retain(|s| s.0 < s.1);
        for link in &mut links {
            link.1 = link.1.min(char_pos);
        }
        links.retain(|link| link.0 < link.1);
    }
    ParsedHtml { text, spans, links }
}

pub(super) fn load_html_into_buffer(buffer: &gtk::TextBuffer, tags: &[gtk::TextTag; 3], html: &str, fallback_plain: &str) {
    let ParsedHtml { text: plain, spans, links } = parse_simple_html(html);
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
    for (start, end, url) in links {
        let s = buffer.iter_at_offset(start as i32);
        let e = buffer.iter_at_offset(end as i32);
        apply_link(buffer, &s, &e, &url);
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
        let ParsedHtml { text, spans, .. } = parse_simple_html(html);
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
        let text = parse_simple_html(html).text;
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

        let parsed = parse_simple_html(&html);
        assert_eq!(parsed.text, text);
        assert_eq!(parsed.links, links);
    }

    #[test]
    fn restore_links_decodes_only_href_and_keeps_unsafe_labels_as_plain_text() {
        let html = concat!(
            r#"<a data-href="https://other.test" title="href='https://other.test' >" HREF = 'mailto:a@example.test'>🎉</a>"#,
            r#"<a href=https://choose.test>二</a><a href="javascript:alert(1)">A</a>"#,
            r#"<a href='https://bad.test/&#10;'>B</a><a data-href="https://other.test">C</a>"#,
            r#"<a href="https://bad.test/&#0;">D</a>"#,
        );
        let parsed = parse_simple_html(html);
        assert_eq!(parsed.text, "🎉二ABCD");
        assert_eq!(parsed.links, [(0, 1, "mailto:a@example.test".into()), (1, 2, "https://choose.test".into())]);
    }

    #[test]
    fn styled_unicode_link_round_trips_across_style_boundaries() {
        let chars: Vec<_> = "前🐦e\u{301}✉️後".chars().collect();
        let masks = [0, 1, 3, 3, 7, 7, 4];
        let links = [(1, 6, "https://example.test/🐾?x=\"<&y=&amp;".to_string())];
        let html = render_formatted_html(&chars, &masks, &links).unwrap();
        let parsed = parse_simple_html(&html);
        assert_eq!(parsed.text.chars().collect::<Vec<_>>(), chars);
        assert_eq!(parsed.links, links);
        let mut restored = [0u8; 7];
        for (start, end, k) in parsed.spans {
            for m in &mut restored[start..end] {
                *m |= 1 << k;
            }
        }
        assert_eq!(restored, masks);
        assert_eq!(render_formatted_html(&chars, &restored, &parsed.links), Some(html));
    }

    #[test]
    fn list_round_trip_preserves_trailing_breaks() {
        for body in ["• One\n", "• One\n\n", "• ⚡\n• 二\n", "Hello\n• One\n\nBye"] {
            let chars: Vec<_> = body.chars().collect();
            let html = render_formatted_html(&chars, &vec![0; chars.len()], &[]).unwrap();
            assert_eq!(parse_simple_html(&html).text, body, "{html}");
        }
    }

    #[gtk::test]
    #[ignore = "requires a GTK display"]
    fn gtk_reopening_and_editing_a_link_in_a_formatted_list() {
        let buffer = gtk::TextBuffer::default();
        let tags = ["bold", "italic", "underline"].map(|name| buffer.create_tag(Some(name), &[]).unwrap());
        let html = concat!(
            r#"<div style="font-family:sans-serif"><ul><li>✉️ "#,
            r#"<a href="https://example.test/?a=1&amp;b=2"><b>猫🐾</b></a></li></ul></div>"#,
        );
        load_html_into_buffer(&buffer, &tags, html, "");
        assert_eq!(buffer_to_html(&buffer, &tags).as_deref(), Some(html));
        toggle_bullet_list(&buffer);
        toggle_bullet_list(&buffer);
        assert_eq!(buffer_to_html(&buffer, &tags).as_deref(), Some(html));

        // Change the target, then type before, inside and after the label.
        buffer.select_range(&buffer.iter_at_offset(5), &buffer.end_iter());
        insert_link(&buffer, "猫🐾", "mailto:cat@example.test");
        buffer.insert(&mut buffer.end_iter(), "!");
        buffer.insert(&mut buffer.iter_at_offset(6), "犬");
        buffer.insert(&mut buffer.iter_at_offset(5), "→");
        let edited = buffer_to_html(&buffer, &tags).unwrap();
        assert!(edited.contains(r#"→<a href="mailto:cat@example.test"><b>猫犬🐾</b></a>!"#), "{edited}");

        // Deleting the entire link must not attach its URL to replacement text.
        buffer.delete(&mut buffer.iter_at_offset(6), &mut buffer.iter_at_offset(9));
        buffer.insert(&mut buffer.iter_at_offset(6), "new");
        let edited = buffer_to_html(&buffer, &tags).unwrap();
        assert!(!edited.contains("href="), "{edited}");
        assert_eq!(parse_simple_html(&edited).text, "• ✉️ →new!");

        // A new link inserted into a link must split the original target.
        buffer.set_text("");
        insert_link(&buffer, "αβ", "https://one.test");
        buffer.place_cursor(&buffer.iter_at_offset(1));
        insert_link(&buffer, "📩", "https://two.test");
        let split = parse_simple_html(&buffer_to_html(&buffer, &tags).unwrap());
        assert_eq!(split.text, "α📩β");
        assert_eq!(split.links, [
            (0, 1, "https://one.test".into()),
            (1, 2, "https://two.test".into()),
            (2, 3, "https://one.test".into()),
        ]);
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
        assert!(!is_safe_link_url("https://"));
        assert!(!is_safe_link_url("mailto:"));
    }
}
