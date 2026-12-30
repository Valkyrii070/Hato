//! Reading the parts of a downloaded message: who it was sent to and what
//! files are attached.

use mail_parser::{MessageParser, MimeHeaders};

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
                size: part.contents().len(),
            }
        })
        .collect()
}

/// The contents of one attachment.
pub fn attachment_data(raw: &[u8], index: usize) -> Option<Vec<u8>> {
    let m = MessageParser::default().parse(raw)?;
    let part = m.attachments().nth(index)?;
    Some(part.contents().to_vec())
}

/// A file name from a message is not to be trusted as a path: keep only the
/// last component and drop anything that could step outside a folder.
fn safe_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = last.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim().trim_start_matches('.').to_string();
    if cleaned.is_empty() {
        return "attachment".into();
    }
    if cleaned.len() <= 200 {
        return cleaned;
    }
    let mut end = 200;
    while !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    cleaned[..end].to_string()
}

/// The addresses a message was sent to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recipients {
    pub to: Vec<String>,
    pub cc: Vec<String>,
}

pub fn recipients(raw: &[u8]) -> Recipients {
    let Some(m) = MessageParser::default().parse(raw) else { return Recipients::default() };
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
    use base64::Engine;
    let Some(m) = MessageParser::default().parse(raw) else { return html.to_string() };
    let mut by_id: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut budget: usize = 12 * 1024 * 1024;
    for part in m.parts.iter() {
        let Some(id) = part.content_id() else { continue };
        let id = id.trim().trim_matches(|c| c == '<' || c == '>');
        if id.is_empty() {
            continue;
        }
        let kind = part
            .content_type()
            .map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("octet-stream")))
            .unwrap_or_default();
        let data = part.contents();
        // Safe raster pictures only, and not without limit.
        if !is_safe_raster_image(&kind) || data.len() > budget {
            continue;
        }
        budget -= data.len();
        let uri = format!(
            "data:{};base64,{}",
            kind.to_ascii_lowercase(),
            base64::engine::general_purpose::STANDARD.encode(data)
        );
        by_id.insert(id.to_string(), uri);
    }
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
            let decoded = percent_decode(raw_id);
            if let Some(uri) = by_id.get(raw_id).or_else(|| by_id.get(&decoded)) {
                out.push_str(uri);
                i = end;
                continue;
            }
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

#[cfg(test)]
mod tests {
    use super::{html_with_inline_images, safe_name, split_addresses};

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
}
