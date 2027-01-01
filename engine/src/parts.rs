//! Reading the parts of a downloaded message: who it was sent to and what
//! files are attached.

use mail_parser::{Encoding, MessageParser, MessagePart, MimeHeaders};
use std::borrow::Cow;

/// A file attached to a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentInfo {
    /// Position among the message's attachments, for `attachment_data`.
    pub index: usize,
    pub name: String,
    /// For example "application/pdf".
    pub mime: String,
    pub size: usize,
}

/// The files attached to a message, read from its saved copy.
pub fn attachments(raw: &[u8]) -> Vec<AttachmentInfo> {
    let Some(m) = MessageParser::default().parse(raw) else { return Vec::new() };
    m.attachments()
        .enumerate()
        .map(|(index, part)| {
            let mime = part
                .content_type()
                .map(|c| match c.subtype() {
                    Some(sub) => format!("{}/{}", c.ctype(), sub),
                    None => c.ctype().to_string(),
                })
                .unwrap_or_else(|| "application/octet-stream".into());
            AttachmentInfo {
                index,
                name: safe_name(part.attachment_name().unwrap_or("attachment")),
                mime,
                size: file_contents(raw, part).len(),
            }
        })
        .collect()
}

/// The contents of one attachment.
pub fn attachment_data(raw: &[u8], index: usize) -> Option<Vec<u8>> {
    let m = MessageParser::default().parse(raw)?;
    let part = m.attachments().nth(index)?;
    Some(file_contents(raw, part).into_owned())
}

// mail-parser converts text/* to UTF-8 for display. A file download needs
// the original bytes after transfer decoding, before character conversion.
fn file_contents<'a>(raw: &'a [u8], part: &'a MessagePart<'_>) -> Cow<'a, [u8]> {
    if part.is_text() {
        if let Some(body) = raw.get(part.offset_body as usize..part.offset_end as usize) {
            let decoded = match part.encoding {
                Encoding::None => return Cow::Borrowed(body),
                Encoding::Base64 => mail_parser::decoders::base64::base64_decode(body),
                Encoding::QuotedPrintable => mail_parser::decoders::quoted_printable::quoted_printable_decode(body),
            };
            if let Some(data) = decoded {
                return Cow::Owned(data);
            }
        }
    }
    Cow::Borrowed(part.contents())
}

/// A file name from a message is not to be trusted as a path: keep only the
/// last component and drop anything that could step outside a folder.
fn safe_name(name: &str) -> String {
    clean_attachment_name(name).unwrap_or_else(|| "attachment".into())
}

pub(crate) fn clean_attachment_name(name: &str) -> Option<String> {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = last.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim().trim_start_matches('.').to_string();
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.len() <= 200 {
        return Some(cleaned);
    }
    // Keep the file type visible even when truncating a long display name.
    let suffix = cleaned.rfind('.')
        .map(|dot| &cleaned[dot..])
        .filter(|ext| ext.len() <= 32)
        .unwrap_or_default();
    let mut end = 200 - suffix.len();
    while !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!("{}{suffix}", &cleaned[..end]))
}

/// The addresses a message was sent to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recipients {
    pub to: Vec<String>,
    pub cc: Vec<String>,
}

pub fn recipients(raw: &[u8]) -> Recipients {
    let Some(m) = MessageParser::default().parse_headers(raw) else { return Recipients::default() };
    let list = |a: Option<&mail_parser::Address<'_>>| -> Vec<String> {
        a.map(|a| {
            a.iter()
                .filter_map(|x| x.address().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
    };
    Recipients { to: list(m.to()), cc: list(m.cc()) }
}

/// The address the sender asked replies to go to, when it differs from the
/// one the message came from.
pub fn reply_address(raw: &[u8]) -> Option<String> {
    let m = MessageParser::default().parse_headers(raw)?;
    let reply = m.reply_to()?.iter().find_map(|a| a.address().map(|s| s.to_string()))?;
    let from = m.from().and_then(|f| f.first()).and_then(|a| a.address().map(|s| s.to_string()));
    if from.as_deref().map(|f| f.eq_ignore_ascii_case(&reply)).unwrap_or(false) {
        None
    } else {
        Some(reply)
    }
}

fn is_safe_raster_image(mime: &str) -> bool {
    matches!(
        mime.to_ascii_lowercase().as_str(),
        "image/png"
            | "image/jpeg"
            | "image/jpg"
            | "image/gif"
            | "image/webp"
            | "image/bmp"
            | "image/avif"
            | "image/x-icon"
            | "image/vnd.microsoft.icon"
    )
}

fn percent_decode(input: &str) -> String {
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

fn is_cid_delim(b: u8) -> bool {
    matches!(b, b'"' | b'\'' | b' ' | b'\t' | b'\r' | b'\n' | b'>' | b')')
}

/// A message's HTML with the pictures that travel inside the message put in
/// place, so they show without fetching anything. `html` is the message's
/// HTML part as stored.
pub fn html_with_inline_images(raw: &[u8], html: &str) -> String {
    let Some(m) = MessageParser::default().parse(raw) else { return html.to_string() };
    inline_images(html, m.parts.iter().filter_map(|part| {
        let kind = part.content_type()?;
        Some((
            part.content_id()?,
            format!("{}/{}", kind.ctype(), kind.subtype()?),
            Cow::Borrowed(part.contents()),
        ))
    }))
}

/// Both whole-message and deferred IMAP reads use the same MIME allowlist,
/// ID matching and size limits. Repeated references also cost output space.
pub(crate) fn inline_images<'a>(
    html: &str,
    images: impl IntoIterator<Item = (&'a str, String, Cow<'a, [u8]>)>,
) -> String {
    use base64::Engine;
    let mut by_id = std::collections::HashMap::new();
    let mut budget = 12 * 1024 * 1024;
    for (id, kind, data) in images {
        let id = id.trim().trim_matches(['<', '>']);
        if id.is_empty() || data.is_empty() || !is_safe_raster_image(&kind) || data.len() > budget {
            continue;
        }
        budget -= data.len();
        let uri = format!(
            "data:{};base64,{}",
            kind.to_ascii_lowercase(),
            base64::engine::general_purpose::STANDARD.encode(data)
        );
        by_id.insert(id.to_ascii_lowercase(), uri);
    }
    let mut remaining = 16 * 1024 * 1024;
    if by_id.is_empty() {
        return html.to_string();
    }
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 4 <= bytes.len() && bytes[i..i + 4].eq_ignore_ascii_case(b"cid:") {
            let start = i + 4;
            let mut end = start;
            while end < bytes.len() && !is_cid_delim(bytes[end]) {
                end += 1;
            }
            let raw_id = &html[start..end];
            let key = raw_id.to_ascii_lowercase();
            let uri = by_id.get(&key).or_else(|| by_id.get(&percent_decode(raw_id).to_ascii_lowercase()));
            if let Some(uri) = uri.filter(|uri| uri.len() <= remaining) {
                remaining -= uri.len();
                out.push_str(uri);
            } else {
                out.push_str(&html[i..end]);
            }
            i = end;
            continue;
        }
        let ch = html[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// The Message-IDs in a message's References header, oldest first, without
/// angle brackets.
pub fn references(raw: &[u8]) -> Vec<String> {
    let Some(m) = MessageParser::default().parse_headers(raw) else { return Vec::new() };
    let clean = |s: &str| s.trim_matches(|c| c == '<' || c == '>').to_string();
    match m.references() {
        mail_parser::HeaderValue::Text(t) => t.split_whitespace().map(clean).collect(),
        mail_parser::HeaderValue::TextList(l) => l.iter().map(|s| clean(s)).collect(),
        _ => Vec::new(),
    }
}

/// Splits a comma- or semicolon-separated recipient list while respecting
/// double-quoted display names (e.g. `"Doe, Jane" <jane@example.com>`).
pub fn split_addresses(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut angle_depth: usize = 0;

    for ch in text.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if in_quotes {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            cur.push(ch);
            continue;
        }
        match ch {
            '"' => {
                in_quotes = true;
                cur.push(ch);
            }
            '<' => {
                angle_depth += 1;
                cur.push(ch);
            }
            '>' => {
                angle_depth = angle_depth.saturating_sub(1);
                cur.push(ch);
            }
            ',' | ';' if angle_depth == 0 => {
                let piece = cur.trim();
                if !piece.is_empty() {
                    out.push(piece.to_string());
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let piece = cur.trim();
    if !piece.is_empty() {
        out.push(piece.to_string());
    }
    out
}

/// Mailing-list unsubscribe links parsed from RFC 2369 `List-Unsubscribe`
/// (and RFC 8058 `List-Unsubscribe-Post`) headers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnsubscribeInfo {
    /// Preferred web unsubscribe URL (`https://` or `http://`).
    pub web: Option<String>,
    /// Optional `mailto:` unsubscribe URI.
    pub mailto: Option<String>,
    /// True when the sender advertised RFC 8058 `List-Unsubscribe=One-Click`.
    pub one_click: bool,
}

/// Parses safe `List-Unsubscribe` URIs (`https:`, `http:`, `mailto:`) from a
/// message's headers. Returns `None` when no valid unsubscribe URI is present.
pub fn unsubscribe_info(raw: &[u8]) -> Option<UnsubscribeInfo> {
    // Isolate the RFC 5322 header section (everything before the first blank line).
    let head = std::str::from_utf8(raw)
        .ok()
        .map(std::borrow::Cow::Borrowed)
        .unwrap_or_else(|| String::from_utf8_lossy(raw));
    let header_block = head
        .split_once("\r\n\r\n")
        .or_else(|| head.split_once("\n\n"))
        .map(|(h, _)| h)
        .unwrap_or(&head);

    // Unfold RFC 5322 continuation lines (leading space or tab).
    let mut headers: Vec<String> = Vec::new();
    for line in header_block.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(prev) = headers.last_mut() {
                prev.push(' ');
                prev.push_str(line.trim());
            }
        } else {
            headers.push(line.to_string());
        }
    }

    let mut candidates: Vec<String> = Vec::new();
    let mut one_click = false;
    for h in &headers {
        let Some((name, value)) = h.split_once(':') else { continue };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("List-Unsubscribe") {
            let mut rest = value;
            while let Some(open) = rest.find('<') {
                let after = &rest[open + 1..];
                let Some(close) = after.find('>') else { break };
                candidates.push(after[..close].to_string());
                rest = &after[close + 1..];
            }
        } else if name.eq_ignore_ascii_case("List-Unsubscribe-Post")
            && value.to_ascii_lowercase().contains("list-unsubscribe=one-click")
        {
            one_click = true;
        }
    }
    if candidates.is_empty() {
        return None;
    }

    let mut info = UnsubscribeInfo::default();
    for raw_uri in candidates {
        let uri: String = raw_uri
            .chars()
            .filter(|c| !matches!(c, '\r' | '\n' | '\t'))
            .collect::<String>()
            .trim()
            .to_string();
        let lower = uri.to_ascii_lowercase();
        if lower.starts_with("https://") {
            // Prefer https:// over http://.
            if info.web.as_ref().is_none_or(|w| !w.to_ascii_lowercase().starts_with("https://")) {
                info.web = Some(uri);
            }
        } else if lower.starts_with("http://") && info.web.is_none() {
            info.web = Some(uri);
        } else if lower.starts_with("mailto:") && info.mailto.is_none() {
            info.mailto = Some(uri);
        }
    }
    info.one_click = one_click && info.web.as_ref().is_some_and(|w| w.to_ascii_lowercase().starts_with("https://"));
    if info.web.is_some() || info.mailto.is_some() {
        Some(info)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{html_with_inline_images, safe_name, split_addresses, unsubscribe_info};

    #[test]
    fn attachment_names_cannot_leave_the_folder() {
        assert_eq!(safe_name("../../.bashrc"), "bashrc");
        assert_eq!(safe_name("C:\\Users\\me\\report.pdf"), "report.pdf");
        assert_eq!(safe_name("/etc/passwd"), "passwd");
        assert_eq!(safe_name(".."), "attachment");
        assert_eq!(safe_name(""), "attachment");
        assert_eq!(safe_name("plan.pdf"), "plan.pdf");
        assert!(safe_name(&"a".repeat(500)).len() <= 200);
    }

    #[test]
    fn inline_images_reject_svg_and_avoid_prefix_collisions() {
        let raw = "From: a@x\r\nSubject: s\r\nMIME-Version: 1.0\r\nContent-Type: multipart/related; boundary=\"r\"\r\n\r\n\
            --r\r\nContent-Type: image/png\r\nContent-ID: <img1>\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw==\r\n\
            --r\r\nContent-Type: image/png\r\nContent-ID: <img10>\r\nContent-Transfer-Encoding: base64\r\n\r\nAAAA\r\n\
            --r\r\nContent-Type: image/svg+xml\r\nContent-ID: <vec@x>\r\n\r\n<svg></svg>\r\n--r--\r\n";
        let html = "<img src=\"CID:img1\"><img src=\"cid:img10\"><img src=\"cid:vec%40x\">";
        let shown = html_with_inline_images(raw.as_bytes(), html);
        assert!(shown.contains("src=\"data:image/png;base64,iVBORw==\""), "{shown}");
        assert!(shown.contains("src=\"data:image/png;base64,AAAA\""), "{shown}");
        assert!(shown.contains("cid:vec%40x"), "svg must not be inlined: {shown}");
    }

    #[test]
    fn split_addresses_preserves_quoted_commas() {
        assert_eq!(
            split_addresses("\"Doe, Jane\" <jane@example.com>, bob@example.com; \"Smith, Jr., Bob\" <jr@example.com>"),
            vec![
                "\"Doe, Jane\" <jane@example.com>",
                "bob@example.com",
                "\"Smith, Jr., Bob\" <jr@example.com>",
            ]
        );
    }

    #[test]
    fn unsubscribe_info_extracts_safe_https_and_mailto_and_ignores_unsafe_schemes() {
        let raw = concat!(
            "From: News <news@example.test>\r\n",
            "Subject: Weekly\r\n",
            "List-Unsubscribe: <javascript:alert(1)>, <mailto:unsub@example.test?subject=stop>, <https://example.test/unsub?id=42>\r\n",
            "List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n",
            "Hello\r\n",
        );
        let info = unsubscribe_info(raw.as_bytes()).expect("unsubscribe info");
        assert_eq!(info.web.as_deref(), Some("https://example.test/unsub?id=42"));
        assert_eq!(info.mailto.as_deref(), Some("mailto:unsub@example.test?subject=stop"));
        assert!(info.one_click);

        let evil = b"From: a@b\r\nList-Unsubscribe: <javascript:alert(1)>, <file:///etc/passwd>\r\n\r\nhi\r\n";
        assert!(unsubscribe_info(evil).is_none());
    }
}
