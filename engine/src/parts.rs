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
        "attachment".into()
    } else {
        cleaned
    }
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

/// A message's HTML with the pictures that travel inside the message put in
/// place, so they show without fetching anything. `html` is the message's
/// HTML part as stored.
pub fn html_with_inline_images(raw: &[u8], html: &str) -> String {
    use base64::Engine;
    let Some(m) = MessageParser::default().parse(raw) else { return html.to_string() };
    let mut out = html.to_string();
    let mut budget: usize = 12 * 1024 * 1024;
    for part in m.parts.iter() {
        let Some(id) = part.content_id() else { continue };
        let id = id.trim_matches(|c| c == '<' || c == '>');
        let reference = format!("cid:{id}");
        if id.is_empty() || !out.contains(&reference) {
            continue;
        }
        let kind = part
            .content_type()
            .map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("octet-stream")))
            .unwrap_or_default();
        let data = part.contents();
        // Pictures only, and not without limit.
        if !kind.starts_with("image/") || data.len() > budget {
            continue;
        }
        budget -= data.len();
        let uri = format!("data:{kind};base64,{}", base64::engine::general_purpose::STANDARD.encode(data));
        out = out.replace(&reference, &uri);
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

#[cfg(test)]
mod tests {
    use super::safe_name;

    #[test]
    fn attachment_names_cannot_leave_the_folder() {
        assert_eq!(safe_name("../../.bashrc"), "bashrc");
        assert_eq!(safe_name("C:\\Users\\me\\report.pdf"), "report.pdf");
        assert_eq!(safe_name("/etc/passwd"), "passwd");
        assert_eq!(safe_name(".."), "attachment");
        assert_eq!(safe_name(""), "attachment");
        assert_eq!(safe_name("plan.pdf"), "plan.pdf");
    }
}
