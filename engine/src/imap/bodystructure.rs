//! MIME header parsing, IMAP `BODYSTRUCTURE` lazy-part fetching, transfer
//! decoding, inline image (`cid:`) resolution, and HTML-to-plain conversion.

use super::{Session, UidScope, BODY_DOWNLOAD_MAX_BYTES};
use crate::calendar::{is_calendar_part, small_calendar, MAX_CALENDAR_SECTION};
use crate::error::{Error, Result};
use crate::store::{Account, MessageBody, RemoteAttachment, Role, Store};
use async_imap::imap_proto::{
    BodyContentCommon, BodyContentSinglePart, BodyParams, BodyStructure, ContentEncoding, SectionPath,
};
use async_imap::types::Flag;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine;
use futures::TryStreamExt;
use mail_parser::{HeaderValue, MessageParser};
use std::collections::HashMap;
use std::fmt::Debug;
use tokio::io::{AsyncRead, AsyncWrite};

pub(super) fn flags_of(f: &async_imap::types::Fetch) -> (bool, bool) {
    let mut seen = false;
    let mut flagged = false;
    for flag in f.flags() {
        match flag {
            Flag::Seen => seen = true,
            Flag::Flagged => flagged = true,
            _ => {}
        }
    }
    (seen, flagged)
}

// Older syncs could save the change counter after an incomplete FETCH.
// Reconcile those caches once before trusting the incremental shortcut.
pub(super) fn format_seen_state(modseq: u64, exists: u32, uid_next: u32, uid_validity: Option<u32>, floor: u32) -> String {
    format!("v2:{modseq}/{exists}/{uid_next}/{}/{floor}", uid_validity.unwrap_or(0))
}

pub(super) fn parse_seen_state(s: &str) -> Option<(u64, u32, u32, u32, u32)> {
    let mut parts = s.strip_prefix("v2:")?.split('/');
    let modseq: u64 = parts.next()?.parse().ok()?;
    let exists: u32 = parts.next()?.parse().ok()?;
    let uid_next: u32 = parts.next()?.parse().ok()?;
    let uid_validity: u32 = parts.next()?.parse().ok()?;
    let floor: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((modseq, exists, uid_next, uid_validity, floor))
}


pub(super) struct ParsedHeaders {
    pub(super) subject: String,
    pub(super) from_name: String,
    pub(super) from_addr: String,
    pub(super) date: i64,
    pub(super) message_id: Option<String>,
    pub(super) root: Option<String>,
    pub(super) recipients: String,
    pub(super) seen: bool,
    pub(super) flagged: bool,
    pub(super) size: u32,
}

pub(super) fn parse_header_fetch(f: &async_imap::types::Fetch) -> ParsedHeaders {
    let (seen, flagged) = flags_of(f);
    let header = f.header().unwrap_or_default();
    let parsed = MessageParser::default().parse_headers(header);
    let recipients = parsed
        .as_ref()
        .and_then(|m| m.to())
        .map(|a| a.iter().filter_map(|x| x.address()).collect::<Vec<_>>().join(", "))
        .unwrap_or_default();
    let (subject, from_name, from_addr, date, message_id, root) = match &parsed {
        Some(m) => {
            let from = m.from().and_then(|l| l.first());
            (
                m.subject().unwrap_or("").to_string(),
                from.as_ref().and_then(|a| a.name()).unwrap_or("").to_string(),
                from.as_ref().and_then(|a| a.address()).unwrap_or("").to_string(),
                m.date().map(|d| d.to_timestamp()),
                m.message_id().map(|s| s.to_string()),
                // The first entry in References is the message that started
                // the conversation; In-Reply-To is the fallback.
                first_id(m.references()).or_else(|| first_id(m.in_reply_to())),
            )
        }
        None => (String::new(), String::new(), String::new(), None, None, None),
    };
    let date = date
        .or_else(|| f.internal_date().map(|d| d.timestamp()))
        .unwrap_or(0);
    ParsedHeaders {
        subject,
        from_name,
        from_addr,
        date,
        message_id,
        root,
        recipients,
        seen,
        flagged,
        size: f.size.unwrap_or(0),
    }
}

const MAX_INLINE_CID_BYTES: u32 = 256 * 1024;
const MAX_INLINE_CID_PARTS: usize = 8;

pub(super) async fn fetch_body_session<S>(
    store: &Store,
    account: &Account,
    s: &mut Session<S>,
    folder: &str,
    uid: u32,
    scope: UidScope,
) -> Result<MessageBody>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    scope.select(store, s, folder).await?;

    // For large non-Draft messages, inspect BODYSTRUCTURE first so we can open
    // the email immediately by fetching headers, readable parts and a small
    // invitation, deferring multi-MB attachments until clicked.
    let is_drafts = store
        .folder_with_role(account, Role::Drafts)?
        .map(|d| d == folder)
        .unwrap_or(false);
    let known_size = store
        .message_in(account, folder, uid)?
        .map(|m| m.size)
        .unwrap_or(0);
    if !is_drafts && known_size > BODY_DOWNLOAD_MAX_BYTES {
        if let Some(body) = fetch_body_bodystructure_session(store, scope, s, uid).await? {
            return Ok(body);
        }
    }

    // BODY.PEEK leaves the message unread on the server.
    let fetches: Vec<_> = s
        .uid_fetch(uid.to_string(), "(UID BODY.PEEK[])")
        .await?
        .try_collect()
        .await?;
    let raw = fetches
        .iter()
        .find(|f| f.uid == Some(uid))
        .and_then(|f| f.body())
        .ok_or_else(|| Error::Other(format!("message {uid} is no longer on the server")))?
        .to_vec();
    let (text, html) = parse_body(&raw);
    scope.write(store, || store.save_body(scope.id, uid, &text, html.as_deref(), &raw))?;
    Ok(MessageBody { text, html, raw })
}

#[derive(Debug, Clone)]
struct BodyPartRef {
    section: Vec<u32>,
    mime: String,
    charset: Option<String>,
    encoding: String,
    cid: Option<String>,
}

#[derive(Debug, Default)]
struct BodyPlan {
    plain: Option<BodyPartRef>,
    html: Option<BodyPartRef>,
    inlines: Vec<BodyPartRef>,
    attachments: Vec<RemoteAttachment>,
}

async fn fetch_body_bodystructure_session<S>(
    store: &Store,
    scope: UidScope,
    s: &mut Session<S>,
    uid: u32,
) -> Result<Option<MessageBody>>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let bs_fetches: Vec<_> = match s.uid_fetch(uid.to_string(), "(UID BODYSTRUCTURE)").await {
        Ok(stream) => stream.try_collect().await.unwrap_or_default(),
        Err(_) => return Ok(None),
    };
    let Some(bs) = bs_fetches
        .iter()
        .find(|f| f.uid == Some(uid))
        .and_then(|f| f.bodystructure())
    else {
        return Ok(None);
    };
    let plan = plan_bodystructure(bs);
    // A calendar may be the only body. Leave oversized calendars available
    // for manual download rather than fetching the entire message.
    if plan.attachments.is_empty()
        || (plan.plain.is_none() && plan.html.is_none()
            && !plan.attachments.iter().any(|part| is_calendar_part(&part.mime, &part.name)))
    {
        return Ok(None);
    }
    let calendar = small_calendar(&plan.attachments);

    let mut items = vec!["UID".to_string(), "BODY.PEEK[HEADER]".to_string()];
    let mut seen_sections: std::collections::HashSet<Vec<u32>> = std::collections::HashSet::new();
    for part in plan
        .plain
        .iter()
        .chain(plan.html.iter())
        .chain(plan.inlines.iter().take(MAX_INLINE_CID_PARTS))
    {
        if seen_sections.insert(part.section.clone()) {
            items.push(format!("BODY.PEEK[{}]", format_section_nums(&part.section)));
        }
    }
    if let Some(part) = calendar {
        // One extra byte distinguishes an oversized section from a complete
        // section exactly at the limit, even if BODYSTRUCTURE understates it.
        items.push(format!("BODY.PEEK[{}]<0.{}>", part.section, MAX_CALENDAR_SECTION + 1));
    }
    let query = format!("({})", items.join(" "));
    let fetches: Vec<_> = s
        .uid_fetch(uid.to_string(), query)
        .await?
        .try_collect()
        .await?;
    let Some(fetch) = fetches.iter().find(|f| f.uid == Some(uid)) else {
        return Err(Error::Other(format!("message {uid} is no longer on the server")));
    };

    let header_raw = fetch.header().unwrap_or_default().to_vec();
    let plain_text = plan.plain.as_ref().and_then(|p| {
        let bytes = fetch.section(&SectionPath::Part(p.section.clone(), None))?;
        Some(decode_text_part(bytes, "plain", p.charset.as_deref(), &p.encoding))
    });
    let mut html_text = plan.html.as_ref().and_then(|p| {
        let bytes = fetch.section(&SectionPath::Part(p.section.clone(), None))?;
        Some(decode_text_part(bytes, "html", p.charset.as_deref(), &p.encoding))
    });
    if let Some(html) = html_text.as_mut() {
        let images = plan.inlines.iter().take(MAX_INLINE_CID_PARTS).filter_map(|inline| {
            let cid = inline.cid.as_deref()?;
            let bytes = fetch.section(&SectionPath::Part(inline.section.clone(), None))?;
            let decoded = decode_transfer_encoding(bytes, &inline.encoding);
            Some((cid, inline.mime.clone(), std::borrow::Cow::Owned(decoded)))
        });
        *html = crate::parts::inline_images(html, images);
    }
    let calendar_data = calendar.and_then(|part| {
        let path = SectionPath::Part(parse_section_nums(&part.section)?, None);
        let bytes = fetch.section(&path)?;
        if bytes.len() != part.size as usize {
            return None; // Never cache a truncated attachment.
        }
        Some((&part.section, decode_transfer_encoding(bytes, &part.encoding)))
    });
    let text = plain_text.unwrap_or_else(|| html_text.as_deref().map(html_to_plain).unwrap_or_default());
    scope.write(store, || {
        store.save_light_body(scope.id, uid, &text, html_text.as_deref(), &header_raw, &plan.attachments)?;
        if let Some((section, data)) = &calendar_data {
            store.save_part_data(scope.id, uid, section, data)?;
        }
        Ok(())
    })?;
    Ok(Some(MessageBody {
        text,
        html: html_text,
        raw: header_raw,
    }))
}

fn plan_bodystructure(bs: &BodyStructure<'_>) -> BodyPlan {
    let mut plan = BodyPlan::default();
    match bs {
        BodyStructure::Multipart { bodies, .. } => {
            for (i, child) in bodies.iter().enumerate() {
                walk_bodystructure(child, &[i as u32 + 1], &mut plan);
            }
        }
        other => walk_bodystructure(other, &[1], &mut plan),
    }
    plan
}

fn walk_bodystructure(bs: &BodyStructure<'_>, section: &[u32], plan: &mut BodyPlan) {
    match bs {
        BodyStructure::Multipart { bodies, .. } => {
            for (i, child) in bodies.iter().enumerate() {
                let mut child_sec = section.to_vec();
                child_sec.push(i as u32 + 1);
                walk_bodystructure(child, &child_sec, plan);
            }
        }
        BodyStructure::Text { common, other, .. } => {
            record_leaf(common, other, section, true, plan);
        }
        BodyStructure::Basic { common, other, .. } | BodyStructure::Message { common, other, .. } => {
            record_leaf(common, other, section, false, plan);
        }
    }
}

fn record_leaf(
    common: &BodyContentCommon<'_>,
    other: &BodyContentSinglePart<'_>,
    section: &[u32],
    is_text: bool,
    plan: &mut BodyPlan,
) {
    let ty = common.ty.ty.to_ascii_lowercase();
    let subtype = common.ty.subtype.to_ascii_lowercase();
    let mime = format!("{ty}/{subtype}");
    let encoding = encoding_name(&other.transfer_encoding);
    let disp_ty = common
        .disposition
        .as_ref()
        .map(|d| d.ty.to_ascii_lowercase())
        .unwrap_or_default();
    let filename = common
        .disposition
        .as_ref()
        .and_then(|d| param_value(&d.params, "filename"))
        .or_else(|| param_value(&common.ty.params, "name"))
        .map(|n| decode_header_value(&n));
    let cid = other
        .id
        .as_deref()
        .map(|s| s.trim().trim_matches(|c| c == '<' || c == '>').to_string())
        .filter(|s| !s.is_empty());

    // Some calendar alternatives carry both a Content-ID and an inline
    // disposition. Keep them as downloadable files, not embedded pictures.
    let calendar = is_calendar_part(&mime, filename.as_deref().unwrap_or_default());
    let is_attachment_disp = disp_ty == "attachment" || calendar;
    if is_text && !is_attachment_disp && (subtype == "plain" || subtype == "html") {
        let part = BodyPartRef {
            section: section.to_vec(),
            mime,
            charset: param_value(&common.ty.params, "charset"),
            encoding,
            cid,
        };
        if subtype == "plain" && plan.plain.is_none() {
            plan.plain = Some(part);
            return;
        }
        if subtype == "html" && plan.html.is_none() {
            plan.html = Some(part);
            return;
        }
        return;
    }

    // Inline cid: image referenced by HTML body.
    if !is_attachment_disp && cid.is_some() && (disp_ty == "inline" || ty == "image") {
        if other.octets <= MAX_INLINE_CID_BYTES {
            plan.inlines.push(BodyPartRef {
                section: section.to_vec(),
                mime,
                charset: None,
                encoding,
                cid,
            });
        }
        return;
    }

    let name = sanitize_attachment_name(filename.as_deref(), &mime, plan.attachments.len() + 1);
    // The only copy of METHOD may be in Content-Type, not the .ics payload.
    let mut mime = mime;
    if calendar {
        if let Some(method) = param_value(&common.ty.params, "method")
            .filter(|v| !v.is_empty() && v.len() <= 32 && v.bytes().all(|c| c.is_ascii_alphabetic() || c == b'-'))
        {
            mime.push_str(&format!("; method={method}"));
        }
    }
    plan.attachments.push(RemoteAttachment {
        section: format_section_nums(section),
        name,
        mime,
        size: other.octets,
        encoding,
    });
}

fn param_value(params: &BodyParams<'_>, key: &str) -> Option<String> {
    let list = params.as_ref()?;
    list.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.to_string())
}

fn encoding_name(enc: &ContentEncoding<'_>) -> String {
    match enc {
        ContentEncoding::SevenBit => "7bit".into(),
        ContentEncoding::EightBit => "8bit".into(),
        ContentEncoding::Binary => "binary".into(),
        ContentEncoding::Base64 => "base64".into(),
        ContentEncoding::QuotedPrintable => "quoted-printable".into(),
        ContentEncoding::Other(s) => s.to_ascii_lowercase(),
    }
}

fn decode_header_value(raw: &str) -> String {
    if !raw.contains("=?") {
        return raw.to_string();
    }
    let synthetic = format!("Subject: {raw}\r\n\r\n");
    MessageParser::default()
        .parse_headers(synthetic.as_bytes())
        .and_then(|m| m.subject().map(|s| s.to_string()))
        .unwrap_or_else(|| raw.to_string())
}

fn sanitize_attachment_name(raw: Option<&str>, mime: &str, ordinal: usize) -> String {
    if let Some(name) = raw.and_then(crate::parts::clean_attachment_name) {
        return name;
    }
    let ext = match mime {
        "application/pdf" => ".pdf",
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "text/calendar" | "application/ics" => ".ics",
        "text/plain" => ".txt",
        "text/csv" => ".csv",
        "message/rfc822" => ".eml",
        _ => "",
    };
    format!("attachment-{ordinal}{ext}")
}

fn format_section_nums(nums: &[u32]) -> String {
    nums.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(".")
}

pub(super) fn parse_section_nums(section: &str) -> Option<Vec<u32>> {
    if section.is_empty() {
        return None;
    }
    let mut nums = Vec::new();
    for part in section.split('.') {
        let n: u32 = part.parse().ok()?;
        if n == 0 {
            return None;
        }
        nums.push(n);
    }
    Some(nums)
}

fn decode_text_part(raw: &[u8], subtype: &str, charset: Option<&str>, encoding: &str) -> String {
    let charset_param = charset
        .map(|c| c.chars().filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.')).collect::<String>())
        .filter(|c| !c.is_empty())
        .map(|c| format!("; charset=\"{c}\""))
        .unwrap_or_default();
    let enc_clean: String = encoding
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let mut synthetic = format!(
        "Content-Type: text/{subtype}{charset_param}\r\nContent-Transfer-Encoding: {}\r\n\r\n",
        if enc_clean.is_empty() { "7bit" } else { &enc_clean }
    )
    .into_bytes();
    synthetic.extend_from_slice(raw);
    if let Some(m) = MessageParser::default().parse(&synthetic) {
        if subtype == "html" {
            if let Some(h) = m.body_html(0) {
                return h.into_owned();
            }
        }
        if let Some(t) = m.body_text(0) {
            return t.into_owned();
        }
    }
    let decoded = decode_transfer_encoding(raw, encoding);
    String::from_utf8_lossy(&decoded).into_owned()
}

pub(super) fn decode_transfer_encoding(raw: &[u8], encoding: &str) -> Vec<u8> {
    match encoding.trim().to_ascii_lowercase().as_str() {
        "base64" => {
            let compact: Vec<u8> = raw
                .iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace())
                .collect();
            if let Ok(bytes) = STANDARD.decode(&compact) {
                bytes
            } else if let Ok(bytes) = STANDARD_NO_PAD.decode(compact.trim_ascii_end()) {
                bytes
            } else {
                // Trim trailing '=' and retry leniently if padding was truncated.
                let stripped = compact.strip_suffix(b"==").or_else(|| compact.strip_suffix(b"=")).unwrap_or(&compact);
                STANDARD_NO_PAD.decode(stripped).unwrap_or_else(|_| raw.to_vec())
            }
        }
        "quoted-printable" => decode_quoted_printable(raw),
        _ => raw.to_vec(),
    }
}

fn decode_quoted_printable(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'=' {
            if i + 2 < input.len() && input[i + 1] == b'\r' && input[i + 2] == b'\n' {
                i += 3;
                continue;
            }
            if i + 1 < input.len() && input[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < input.len() {
                if let (Some(hi), Some(lo)) = (hex_val(input[i + 1]), hex_val(input[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Converts HTML to readable plain text for previews and search, inserting
/// breaks at block boundaries and stripping `<style>` / `<script>` / `<head>`.
fn html_to_plain(html: &str) -> String {
    const SKIP_TAGS: &[&str] = &["style", "script", "head", "title"];
    const BLOCK_TAGS: &[&str] = &[
        "p", "div", "br", "li", "tr", "blockquote", "hr", "section", "article", "header", "footer",
        "h1", "h2", "h3", "h4", "h5", "h6", "td", "th",
    ];
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len() / 2);
    let mut i = 0;
    let mut skip_until: Option<&str> = None;

    let push_sep = |out: &mut String| {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
    };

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

    while i < bytes.len() {
        if let Some(end_tag) = skip_until {
            let needle = format!("</{end_tag}");
            if let Some(rel) = html[i..].to_ascii_lowercase().find(&needle) {
                let close_start = i + rel;
                i = html[close_start..].find('>').map(|p| close_start + p + 1).unwrap_or(bytes.len());
                skip_until = None;
                continue;
            }
            break;
        }
        if bytes[i] == b'<' {
            if bytes[i..].starts_with(b"<!--") {
                i = html[i + 4..].find("-->").map(|p| i + 4 + p + 3).unwrap_or(bytes.len());
                continue;
            }
            let Some(gt) = find_gt(i) else { break };
            let raw_tag = html[i + 1..gt].trim();
            let (closing, name_part) = match raw_tag.strip_prefix('/') {
                Some(rest) => (true, rest.trim_start()),
                None => (false, raw_tag),
            };
            let tag_name: String = name_part
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .collect();
            if !closing {
                if let Some(&skip) = SKIP_TAGS.iter().find(|&&s| s == tag_name) {
                    skip_until = Some(skip);
                    i = gt + 1;
                    continue;
                }
            }
            if BLOCK_TAGS.contains(&tag_name.as_str()) {
                push_sep(&mut out);
            }
            i = gt + 1;
            continue;
        }
        if bytes[i] == b'&' {
            if let Some(semi) = html[i + 1..].find(';').filter(|&p| p <= 10) {
                let ent = &html[i + 1..i + 1 + semi];
                let decoded = match ent {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" | "#39" => Some('\''),
                    "nbsp" => Some(' '),
                    s if s.starts_with("#x") || s.starts_with("#X") => {
                        u32::from_str_radix(&s[2..], 16).ok().and_then(char::from_u32)
                    }
                    s if s.starts_with('#') => s[1..].parse::<u32>().ok().and_then(char::from_u32),
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i = i + 1 + semi + 1;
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

pub(super) fn parse_body(raw: &[u8]) -> (String, Option<String>) {
    match MessageParser::default().parse(raw) {
        Some(m) => {
            let html = m.body_html(0).map(|c| c.into_owned());
            let text = if m.text_body_count() > 0 {
                m.body_text(0).map(|c| c.into_owned()).unwrap_or_default()
            } else if let Some(h) = html.as_deref() {
                html_to_plain(h)
            } else {
                m.body_text(0).map(|c| c.into_owned()).unwrap_or_default()
            };
            (text, html)
        }
        None => (String::from_utf8_lossy(raw).into_owned(), None),
    }
}

/// The first message ID in a References or In-Reply-To header, without brackets.
fn first_id(v: &HeaderValue<'_>) -> Option<String> {
    let id = match v {
        HeaderValue::Text(t) => t.split_whitespace().next().map(|s| s.to_string()),
        HeaderValue::TextList(l) => l.first().map(|s| s.to_string()),
        _ => None,
    }?;
    let id = id.trim_matches(|c| c == '<' || c == '>').to_string();
    if id.is_empty() {
        None
    } else {
        Some(id)
    }
}

/// Intersects a `VANISHED` UID set against the locally stored UIDs so even a
/// malformed server range cannot cause unbounded allocation.
pub(super) fn expand_vanished_in(ranges: &[std::ops::RangeInclusive<u32>], local: &HashMap<u32, (bool, bool)>) -> Vec<u32> {
    let mut out = Vec::new();
    for range in ranges {
        let (lo, hi) = if range.start() <= range.end() {
            (*range.start(), *range.end())
        } else {
            (*range.end(), *range.start())
        };
        if lo == hi {
            if local.contains_key(&lo) {
                out.push(lo);
            }
        } else {
            for &u in local.keys() {
                if u >= lo && u <= hi {
                    out.push(u);
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::{decode_transfer_encoding, expand_vanished_in, html_to_plain, parse_section_nums};
    use std::collections::HashMap;

    #[test]
    fn section_numbers_validate_strictly() {
        assert_eq!(parse_section_nums("1"), Some(vec![1]));
        assert_eq!(parse_section_nums("1.2.3"), Some(vec![1, 2, 3]));
        assert_eq!(parse_section_nums(""), None);
        assert_eq!(parse_section_nums("0"), None);
        assert_eq!(parse_section_nums("1.0"), None);
        assert_eq!(parse_section_nums("1.2] (FLAGS)"), None);
        assert_eq!(parse_section_nums("HEADER"), None);
    }

    #[test]
    fn transfer_encodings_decode_cleanly() {
        assert_eq!(
            decode_transfer_encoding(b"SGVs\r\nbG8g\nV29ybGQ=", "BASE64"),
            b"Hello World"
        );
        assert_eq!(
            decode_transfer_encoding(b"Caf=C3=A9=\r\n time", "quoted-printable"),
            "Café time".as_bytes()
        );
        assert_eq!(decode_transfer_encoding(b"plain", "7bit"), b"plain");
    }

    #[test]
    fn cid_replacement_is_case_insensitive() {
        let html = r#"<img src="CID:Logo@Example.Test"><img src="cid:logo@example.test">"#;
        let out = crate::parts::inline_images(
            html, [("logo@example.test", "image/png".into(), std::borrow::Cow::Owned(vec![0]))],
        );
        assert_eq!(
            out,
            r#"<img src="data:image/png;base64,AA=="><img src="data:image/png;base64,AA==">"#
        );
    }

    #[test]
    fn expand_vanished_bounds_huge_ranges_to_local_uids() {
        let local: HashMap<u32, (bool, bool)> = [(2, (false, false)), (5, (true, false)), (10, (false, true))]
            .into_iter()
            .collect();
        let vanished = expand_vanished_in(&[2..=2, 4..=u32::MAX], &local);
        assert_eq!(vanished, vec![2, 5, 10]);
    }

    #[test]
    fn html_to_plain_separates_block_elements_and_strips_style() {
        let html = "<html><head><style>h1{color:blue}</style></head><body>\
            <h1>Winter rides are open</h1><p>Three new <b>Sunday routes</b> start in January.</p>\
            <a href=\"https://example.test\">See &amp; join</a></body></html>";
        let preview = html_to_plain(html).split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(preview, "Winter rides are open Three new Sunday routes start in January. See & join");
    }

    #[test]
    fn html_to_plain_respects_quoted_gt_in_attributes_and_utf8_style() {
        let html = "<style>/* café */ a { color: red; }</style>\
            <a title=\"x > y\" href=\"https://example.test\">Click</a><p>Done</p>";
        let preview = html_to_plain(html).split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(preview, "Click Done");
    }
}
