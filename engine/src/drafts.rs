//! Drafts on the server, so a message started on one device can be finished
//! on another.
//!
//! Drafts are saved locally first, along with any attached files. At each
//! sync the engine uploads changed drafts to the account's Drafts folder and
//! removes the copies it made before. A draft that came from another device
//! is kept until it has been sent.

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
        revision: 0,
        account: summary.account.clone(),
        from_addr: (!summary.from_addr.is_empty()).then(|| summary.from_addr.clone()),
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
        html: body.html.clone(),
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
    parts::split_addresses(&cleaned)
        .into_iter()
        .map(|entry| {
            let entry = entry.trim();
            if entry.is_ascii() {
                return entry.to_string();
            }
            if let (Some(lt), Some(gt)) = (entry.rfind('<'), entry.rfind('>')) {
                if lt < gt {
                    let display = entry[..lt].trim();
                    let addr = &entry[lt..=gt];
                    if display.is_ascii() {
                        return entry.to_string();
                    }
                    let name = header_text(display.trim_matches('"'));
                    return format!("{name} {addr}");
                }
            }
            // An internationalized mailbox must remain a UTF-8 addr-spec.
            // Encoding the whole entry makes it parse as a name with no address.
            if entry.contains('@') { entry.to_string() } else { header_text(entry) }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Escapes a MIME parameter value for use inside double quotes, stripping
/// CR/LF and RFC 2047-encoding non-ASCII filenames.
fn quoted_param(value: &str) -> String {
    let cleaned = sanitize_header_atom(value);
    let encoded = if cleaned.is_ascii() {
        cleaned
    } else {
        header_text(&cleaned).replace("\r\n ", " ")
    };
    encoded.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Sanitizes a MIME type (`type/subtype`) so headers cannot be corrupted.
fn safe_mime(mime: &str) -> String {
    let cleaned: String = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '+' | '.'))
        .collect();
    if cleaned.contains('/') && !cleaned.starts_with('/') && !cleaned.ends_with('/') {
        cleaned
    } else {
        "application/octet-stream".into()
    }
}

/// Appends base64-encoded bytes wrapped to 76-character CRLF lines.
fn push_base64_lines(out: &mut Vec<u8>, data: &[u8]) {
    let coded = STANDARD.encode(data);
    for line in coded.as_bytes().chunks(76) {
        out.extend_from_slice(line);
        out.extend_from_slice(b"\r\n");
    }
}

/// The draft as a message, for the Drafts folder. Unlike mail being sent it
/// may have no recipient or a half-typed one, so nothing is checked.
pub(crate) fn draft_raw(
    account: &Account,
    draft: &Draft,
    attachments: &[crate::send::Attachment],
    copy_id: &str,
    now: i64,
) -> Vec<u8> {
    let bracket = |id: &str| {
        let clean = sanitize_header_atom(id);
        format!("<{}>", clean.trim().trim_matches(|c| c == '<' || c == '>'))
    };
    let mut head = String::new();
    if let Some(address) = draft.from_addr.as_deref().filter(|s| !s.trim().is_empty()) {
        head.push_str(&format!("From: {}\r\n", sanitize_header_atom(address.trim())));
    } else if let Some(s) = &account.smtp {
        let from_addr = sanitize_header_atom(s.from_addr.trim());
        if s.from_name.is_empty() {
            head.push_str(&format!("From: {from_addr}\r\n"));
        } else {
            let mut name = header_text(&s.from_name);
            if s.from_name.is_ascii() && name.contains([',', ';', '<', '>', '@', ':', '"', '\\', '(', ')']) {
                name = format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""));
            }
            head.push_str(&format!("From: {name} <{from_addr}>\r\n"));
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
    let body_crlf = draft.body.replace("\r\n", "\n").replace('\n', "\r\n");
    let html_part = draft.html.as_deref().filter(|h| !h.trim().is_empty());
    // Standard base64 never emits `-` or `_`, so these boundaries cannot
    // collide with any encoded part body.
    let alt_boundary = format!("----hato_alt_{}_{}", draft.id, now);
    let mix_boundary = format!("----hato_draft_{}_{}", draft.id, now);

    let push_alt_body = |raw: &mut Vec<u8>, html: &str| {
        raw.extend_from_slice(
            format!(
                "--{alt_boundary}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n"
            )
            .as_bytes(),
        );
        push_base64_lines(raw, body_crlf.as_bytes());
        raw.extend_from_slice(
            format!(
                "--{alt_boundary}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n"
            )
            .as_bytes(),
        );
        push_base64_lines(raw, html.as_bytes());
        raw.extend_from_slice(format!("--{alt_boundary}--\r\n").as_bytes());
    };

    if attachments.is_empty() {
        if let Some(html) = html_part {
            head.push_str(&format!(
                "X-Mailer: Hato\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=\"{alt_boundary}\"\r\n\r\n"
            ));
            let mut raw = head.into_bytes();
            push_alt_body(&mut raw, html);
            return raw;
        }
        head.push_str(
            "X-Mailer: Hato\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n",
        );
        let mut raw = head.into_bytes();
        push_base64_lines(&mut raw, body_crlf.as_bytes());
        return raw;
    }

    head.push_str(&format!(
        "X-Mailer: Hato\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"{mix_boundary}\"\r\n\r\n"
    ));
    let mut raw = head.into_bytes();
    if let Some(html) = html_part {
        raw.extend_from_slice(
            format!(
                "--{mix_boundary}\r\nContent-Type: multipart/alternative; boundary=\"{alt_boundary}\"\r\n\r\n"
            )
            .as_bytes(),
        );
        push_alt_body(&mut raw, html);
    } else {
        raw.extend_from_slice(
            format!(
                "--{mix_boundary}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n"
            )
            .as_bytes(),
        );
        push_base64_lines(&mut raw, body_crlf.as_bytes());
    }

    for att in attachments {
        let mime = safe_mime(&att.mime);
        let name = if att.name.trim().is_empty() {
            "attachment".to_string()
        } else {
            quoted_param(&att.name)
        };
        raw.extend_from_slice(
            format!(
                "--{mix_boundary}\r\nContent-Type: {mime}; name=\"{name}\"\r\nContent-Disposition: attachment; filename=\"{name}\"\r\nContent-Transfer-Encoding: base64\r\n\r\n"
            )
            .as_bytes(),
        );
        push_base64_lines(&mut raw, &att.data);
    }
    raw.extend_from_slice(format!("--{mix_boundary}--\r\n").as_bytes());
    raw
}

#[cfg(test)]
mod tests {
    use super::{draft_raw, header_addresses, header_text, mail_date};
    use crate::parts;
    use crate::send::Attachment;
    use crate::store::{Account, Draft, Security, Smtp, SmtpSecurity};

    fn test_account() -> Account {
        Account {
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
                from_addr: "you@example.test".into(),
                from_name: "You".into(),
            }),
            oauth: false,
            goa: false,
            signature: String::new(),
            save_sent: true,
        }
    }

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
        let mut account = test_account();
        account.smtp.as_mut().unwrap().from_addr = "you@example.test\r\nBcc: evil@example.test".into();
        let draft = Draft {
            account: "test".into(),
            to: "Müller <m@example.test>".into(),
            subject: "Hi".into(),
            body: "Hello".into(),
            in_reply_to: Some("id@x>\r\nX-Injected: yes".into()),
            references: vec!["ref1@x>\r\nX-Injected-Ref: yes".into()],
            ..Draft::default()
        };
        let raw = String::from_utf8(draft_raw(&account, &draft, &[], "copy@x\r\nX-Evil: 1", 0)).unwrap();
        let headers = raw.split("\r\n\r\n").next().unwrap();
        assert!(!headers.contains("\r\nX-Injected:"), "{headers}");
        assert!(!headers.contains("\r\nX-Injected-Ref:"), "{headers}");
        assert!(!headers.contains("\r\nX-Evil:"), "{headers}");
        assert!(!headers.contains("\r\nBcc: evil@example.test"), "{headers}");
        assert!(headers.contains("To: =?UTF-8?B?TcO8bGxlcg==?= <m@example.test>"), "{headers}");
    }

    #[test]
    fn draft_raw_round_trips_attachments() {
        let account = test_account();
        let draft = Draft {
            id: 42,
            account: "test".into(),
            to: "a@example.test".into(),
            subject: "Report".into(),
            body: "See attached PDF.".into(),
            ..Draft::default()
        };
        let pdf = b"%PDF-1.7\nhello binary \x00\xff".to_vec();
        let files = vec![
            Attachment {
                name: "report.pdf".into(),
                mime: "application/pdf".into(),
                data: pdf.clone(),
            },
            Attachment {
                name: "notes.txt".into(),
                mime: "text/plain".into(),
                data: b"Line 1\nLine 2".to_vec(),
            },
        ];
        let raw = draft_raw(&account, &draft, &files, "draft-42@example.test", 1_700_000_000);
        let listed = parts::attachments(&raw);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].name, "report.pdf");
        assert_eq!(listed[0].mime, "application/pdf");
        assert_eq!(parts::attachment_data(&raw, listed[0].index).unwrap(), pdf);
        assert_eq!(listed[1].name, "notes.txt");
        assert_eq!(parts::attachment_data(&raw, listed[1].index).unwrap(), b"Line 1\nLine 2");
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        assert_eq!(parsed.body_text(0).unwrap().trim(), "See attached PDF.");
    }

    #[test]
    fn draft_raw_round_trips_html_and_attachments() {
        let account = test_account();
        let html = "<!doctype html><html><body><div>Hello <b>world</b></div></body></html>";
        let draft = Draft {
            id: 43,
            account: "test".into(),
            to: "a@example.test".into(),
            subject: "Styled".into(),
            body: "Hello world".into(),
            html: Some(html.into()),
            ..Draft::default()
        };

        // 1. HTML-only draft -> multipart/alternative
        let raw_alt = draft_raw(&account, &draft, &[], "draft-43a@example.test", 1_700_000_001);
        let alt_text = String::from_utf8_lossy(&raw_alt);
        assert!(alt_text.contains("Content-Type: multipart/alternative;"), "{alt_text}");
        let parsed = mail_parser::MessageParser::default().parse(&raw_alt).unwrap();
        assert_eq!(parsed.body_text(0).unwrap().trim(), "Hello world");
        assert_eq!(parsed.body_html(0).unwrap().trim(), html);

        // 2. HTML + attachment draft -> multipart/mixed wrapping multipart/alternative + file
        let files = vec![Attachment {
            name: "note.txt".into(),
            mime: "text/plain".into(),
            data: b"Attached note".to_vec(),
        }];
        let raw_mix = draft_raw(&account, &draft, &files, "draft-43b@example.test", 1_700_000_002);
        let mix_text = String::from_utf8_lossy(&raw_mix);
        assert!(mix_text.contains("Content-Type: multipart/mixed;"), "{mix_text}");
        assert!(mix_text.contains("Content-Type: multipart/alternative;"), "{mix_text}");
        let parsed_mix = mail_parser::MessageParser::default().parse(&raw_mix).unwrap();
        assert_eq!(parsed_mix.body_text(0).unwrap().trim(), "Hello world");
        assert_eq!(parsed_mix.body_html(0).unwrap().trim(), html);
        let listed = parts::attachments(&raw_mix);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "note.txt");
        assert_eq!(parts::attachment_data(&raw_mix, listed[0].index).unwrap(), b"Attached note");
    }
}
