//! Drafts on the server, so a message started on one device can be finished
//! on another.
//!
//! Drafts are saved locally first. At each sync the engine uploads changed
//! drafts to the account's Drafts folder and removes the copies it made
//! before. A draft that came from another device is never removed by an
//! edit here, only once it has been sent, because the copy made here does
//! not carry attached files.

use crate::parts;
use crate::store::{Account, Draft, MessageBody, MessageSummary};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use mail_parser::MessageParser;

/// Turns a message from the server's Drafts folder into a draft that can be
/// opened for writing. Attached files are read separately, with
/// `attachments` and `attachment_data`.
pub fn draft_from_message(summary: &MessageSummary, body: &MessageBody) -> Draft {
    let sent_to = parts::recipients(&body.raw);
    let references = parts::references(&body.raw);
    let in_reply_to = MessageParser::default()
        .parse_headers(&body.raw[..])
        .and_then(|m| match m.in_reply_to() {
            mail_parser::HeaderValue::Text(t) => t.split_whitespace().next().map(|s| s.to_string()),
            mail_parser::HeaderValue::TextList(l) => l.first().map(|s| s.to_string()),
            _ => None,
        })
        .map(|id| id.trim_matches(|c| c == '<' || c == '>').to_string())
        .or_else(|| references.last().cloned());
    Draft {
        id: 0,
        account: summary.account.clone(),
        to: sent_to.to.join(", "),
        cc: sent_to.cc.join(", "),
        bcc: MessageParser::default()
            .parse_headers(&body.raw[..])
            .and_then(|m| {
                m.bcc().map(|a| a.iter().filter_map(|x| x.address().map(|s| s.to_string())).collect::<Vec<_>>().join(", "))
            })
            .unwrap_or_default(),
        subject: summary.subject.clone(),
        body: body.text.replace("\r\n", "\n").trim_end().to_string(),
        in_reply_to,
        references,
        updated: summary.date,
        remote_id: None,
        origin_id: summary.message_id.clone(),
    }
}

/// A header value, encoded when it holds more than plain ASCII.
fn header_text(text: &str) -> String {
    let text = text.replace(['\r', '\n'], " ");
    if text.is_ascii() {
        return text;
    }
    // Short encoded words, never splitting a character.
    let mut words = Vec::new();
    let mut chunk = String::new();
    for c in text.chars() {
        if chunk.len() + c.len_utf8() > 39 {
            words.push(format!("=?UTF-8?B?{}?=", STANDARD.encode(&chunk)));
            chunk.clear();
        }
        chunk.push(c);
    }
    if !chunk.is_empty() {
        words.push(format!("=?UTF-8?B?{}?=", STANDARD.encode(&chunk)));
    }
    words.join("\r\n ")
}

/// A date as mail headers spell it, in UTC.
fn mail_date(unix: i64) -> String {
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    // Days since 1970-01-01 to a calendar date (Howard Hinnant's method).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} +0000",
        DAYS[days.rem_euclid(7) as usize],
        day,
        MONTHS[(month - 1) as usize],
        year,
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// A new Message-ID for a draft's copy on the server.
pub(crate) fn new_copy_id(account: &Account, draft: &Draft, now_nanos: u128) -> String {
    let domain = account
        .smtp
        .as_ref()
        .and_then(|s| s.from_addr.rsplit_once('@').map(|p| p.1.to_string()))
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "hato.invalid".to_string());
    format!("hato-draft-{}-{:x}@{}", draft.id, now_nanos, domain)
}

/// Strips CR/LF so untrusted values can never inject extra mail headers.
fn sanitize_header_atom(text: &str) -> String {
    text.chars().filter(|c| *c != '\r' && *c != '\n').collect()
}

/// Encodes a comma-separated recipient header without RFC 2047-encoding the
/// email addresses themselves (which RFC 2047 forbids).
fn header_addresses(text: &str) -> String {
    let cleaned = text.replace(['\r', '\n'], " ");
    if cleaned.is_ascii() {
        return cleaned;
    }
    cleaned
        .split(',')
        .map(|entry| {
            let entry = entry.trim();
            if entry.is_ascii() {
                return entry.to_string();
            }
            if let (Some(lt), Some(gt)) = (entry.rfind('<'), entry.rfind('>')) {
                if lt < gt {
                    let display = entry[..lt].trim().trim_matches('"');
                    let addr = entry[lt..=gt].trim();
                    if addr.is_ascii() {
                        return if display.is_empty() {
                            addr.to_string()
                        } else {
                            format!("{} {addr}", header_text(display))
                        };
                    }
                }
            }
            header_text(entry)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The draft as a message, for the Drafts folder. Unlike mail being sent it
/// may have no recipient or a half-typed one, so nothing is checked.
pub(crate) fn draft_raw(account: &Account, draft: &Draft, copy_id: &str, now: i64) -> Vec<u8> {
    let bracket = |id: &str| {
        let clean = sanitize_header_atom(id);
        format!("<{}>", clean.trim().trim_matches(|c| c == '<' || c == '>'))
    };
    let mut head = String::new();
    if let Some(s) = &account.smtp {
        let from_addr = sanitize_header_atom(s.from_addr.trim());
        if s.from_name.is_empty() {
            head.push_str(&format!("From: {from_addr}\r\n"));
        } else {
            head.push_str(&format!("From: {} <{from_addr}>\r\n", header_text(&s.from_name)));
        }
    }
    if !draft.to.trim().is_empty() {
        head.push_str(&format!("To: {}\r\n", header_addresses(draft.to.trim())));
    }
    if !draft.cc.trim().is_empty() {
        head.push_str(&format!("Cc: {}\r\n", header_addresses(draft.cc.trim())));
    }
    if !draft.bcc.trim().is_empty() {
        head.push_str(&format!("Bcc: {}\r\n", header_addresses(draft.bcc.trim())));
    }
    head.push_str(&format!("Subject: {}\r\n", header_text(&draft.subject)));
    head.push_str(&format!("Date: {}\r\n", mail_date(now)));
    head.push_str(&format!("Message-ID: {}\r\n", bracket(copy_id)));
    if let Some(id) = &draft.in_reply_to {
        head.push_str(&format!("In-Reply-To: {}\r\n", bracket(id)));
    }
    if !draft.references.is_empty() {
        let chain: Vec<String> = draft.references.iter().map(|r| bracket(r)).collect();
        head.push_str(&format!("References: {}\r\n", chain.join("\r\n ")));
    }
    head.push_str("X-Mailer: Hato\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n");
    let coded = STANDARD.encode(draft.body.replace("\r\n", "\n").replace('\n', "\r\n"));
    let mut raw = head.into_bytes();
    for line in coded.as_bytes().chunks(76) {
        raw.extend_from_slice(line);
        raw.extend_from_slice(b"\r\n");
    }
    raw
}

#[cfg(test)]
mod tests {
    use super::{draft_raw, header_addresses, header_text, mail_date};
    use crate::store::{Account, Draft, Security, Smtp, SmtpSecurity};

    #[test]
    fn dates_and_headers_are_spelled_for_mail() {
        assert_eq!(mail_date(0), "Thu, 01 Jan 1970 00:00:00 +0000");
        assert_eq!(mail_date(1_798_632_000), "Wed, 30 Dec 2026 12:00:00 +0000");
        assert_eq!(mail_date(951_782_400), "Tue, 29 Feb 2000 00:00:00 +0000");
        assert_eq!(header_text("Plain"), "Plain");
        assert_eq!(header_text("Grüße"), "=?UTF-8?B?R3LDvMOfZQ==?=");
        assert!(header_text(&"é".repeat(60)).lines().all(|l| l.len() <= 76));
        assert_eq!(
            header_addresses("Müller <m@example.test>, plain@example.test"),
            "=?UTF-8?B?TcO8bGxlcg==?= <m@example.test>, plain@example.test"
        );
    }

    #[test]
    fn draft_raw_blocks_crlf_header_injection() {
        let account = Account {
            id: 1,
            name: "test".into(),
            host: "127.0.0.1".into(),
            port: 143,
            username: "you".into(),
            security: Security::PlainLocalOnly,
            smtp: Some(Smtp {
                host: "127.0.0.1".into(),
                port: 25,
                security: SmtpSecurity::PlainLocalOnly,
                from_addr: "you@example.test\r\nBcc: evil@example.test".into(),
                from_name: "You".into(),
            }),
            oauth: false,
            signature: String::new(),
            save_sent: true,
        };
        let draft = Draft {
            account: "test".into(),
            to: "Müller <m@example.test>".into(),
            subject: "Hi".into(),
            body: "Hello".into(),
            in_reply_to: Some("id@x>\r\nX-Injected: yes".into()),
            references: vec!["ref1@x>\r\nX-Injected-Ref: yes".into()],
            ..Draft::default()
        };
        let raw = String::from_utf8(draft_raw(&account, &draft, "copy@x\r\nX-Evil: 1", 0)).unwrap();
        let headers = raw.split("\r\n\r\n").next().unwrap();
        assert!(!headers.contains("\r\nX-Injected:"), "{headers}");
        assert!(!headers.contains("\r\nX-Injected-Ref:"), "{headers}");
        assert!(!headers.contains("\r\nX-Evil:"), "{headers}");
        assert!(!headers.contains("\r\nBcc: evil@example.test"), "{headers}");
        assert!(headers.contains("To: =?UTF-8?B?TcO8bGxlcg==?= <m@example.test>"), "{headers}");
    }
}
