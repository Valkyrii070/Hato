//! Parsing RFC 5545 iCalendar (`text/calendar`) invitations from messages
//! and building RFC 6047 iTIP `METHOD:REPLY` RSVP responses.

use crate::store::{Account, RemoteAttachment, Store};
use mail_parser::{MessageParser, MimeHeaders};

/// The iTIP method of a calendar invitation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalendarMethod {
    Request,
    Reply,
    Cancel,
    Publish,
    Other(String),
}

impl CalendarMethod {
    fn parse(s: &str) -> Self {
        match s.trim().to_ascii_uppercase().as_str() {
            "REQUEST" => Self::Request,
            "REPLY" => Self::Reply,
            "CANCEL" => Self::Cancel,
            "PUBLISH" => Self::Publish,
            other => Self::Other(other.to_string()),
        }
    }
}

/// An attendee's RSVP response to an invitation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RsvpStatus {
    Accepted,
    Tentative,
    Declined,
}

impl RsvpStatus {
    pub fn partstat(self) -> &'static str {
        match self {
            Self::Accepted => "ACCEPTED",
            Self::Tentative => "TENTATIVE",
            Self::Declined => "DECLINED",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Accepted => "Accepted",
            Self::Tentative => "Tentative",
            Self::Declined => "Declined",
        }
    }
}

/// A parsed `DTSTART` / `DTEND` value from an iCalendar event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarDateTime {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub all_day: bool,
    pub utc: bool,
    pub tzid: Option<String>,
    /// Original RFC 5545 property value (e.g. `20261223T123000Z`).
    pub raw: String,
}

impl CalendarDateTime {
    /// Parses an RFC 5545 DATE (`YYYYMMDD`) or DATE-TIME (`YYYYMMDDTHHMMSS[Z]`).
    pub fn parse(value: &str, tzid: Option<String>, force_date: bool) -> Option<Self> {
        let trimmed = value.trim();
        let bytes = trimmed.as_bytes();
        if bytes.len() < 8 || !bytes[..8].iter().all(u8::is_ascii_digit) {
            return None;
        }
        let year: i32 = trimmed.get(0..4)?.parse().ok()?;
        let month: u8 = trimmed.get(4..6)?.parse().ok()?;
        let day: u8 = trimmed.get(6..8)?.parse().ok()?;
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let last_day = match month {
            2 if leap => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            1..=12 => 31,
            _ => return None,
        };
        if year == 0 || !(1..=last_day).contains(&day) {
            return None;
        }
        if bytes.len() == 8 {
            return Some(Self {
                year,
                month,
                day,
                hour: 0,
                minute: 0,
                second: 0,
                all_day: true,
                utc: false,
                tzid: None,
                raw: trimmed.to_string(),
            });
        }
        if force_date
            || !matches!(bytes.len(), 15 | 16)
            || !matches!(bytes[8], b'T' | b't')
            || !bytes[9..15].iter().all(u8::is_ascii_digit)
            || (bytes.len() == 16 && !matches!(bytes[15], b'Z' | b'z'))
        {
            return None;
        }
        let hour: u8 = trimmed.get(9..11)?.parse().ok()?;
        let minute: u8 = trimmed.get(11..13)?.parse().ok()?;
        let second: u8 = trimmed.get(13..15)?.parse().ok()?;
        if hour > 23 || minute > 59 || second > 60 {
            return None;
        }
        let utc = bytes.get(15).is_some_and(|&b| b == b'Z' || b == b'z');
        Some(Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
            all_day: false,
            utc,
            tzid: if utc { None } else { tzid },
            raw: trimmed.to_string(),
        })
    }

    /// Formats this timestamp as an RFC 5545 property line (`DTSTART...`).
    fn to_ics_line(&self, prop: &str) -> String {
        if self.all_day {
            format!("{prop};VALUE=DATE:{:04}{:02}{:02}", self.year, self.month, self.day)
        } else if let Some(tz) = &self.tzid {
            let safe_tz = sanitize_param(tz);
            format!(
                "{prop};TZID={safe_tz}:{:04}{:02}{:02}T{:02}{:02}{:02}",
                self.year, self.month, self.day, self.hour, self.minute, self.second
            )
        } else if self.utc {
            format!(
                "{prop}:{:04}{:02}{:02}T{:02}{:02}{:02}Z",
                self.year, self.month, self.day, self.hour, self.minute, self.second
            )
        } else {
            format!(
                "{prop}:{:04}{:02}{:02}T{:02}{:02}{:02}",
                self.year, self.month, self.day, self.hour, self.minute, self.second
            )
        }
    }

    /// Converts a UTC calendar date/time to Unix epoch seconds.
    pub fn to_unix_utc(&self) -> i64 {
        let days = days_from_civil(self.year, self.month as u32, self.day as u32);
        days * 86_400 + self.hour as i64 * 3600 + self.minute as i64 * 60 + self.second as i64
    }
}

/// A parsed calendar invitation extracted from an email's `text/calendar` part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarInvite {
    pub uid: String,
    pub method: CalendarMethod,
    pub summary: String,
    /// Original occurrence of a rescheduled event, distinct from its new start.
    pub recurrence_id: Option<CalendarDateTime>,
    pub start: CalendarDateTime,
    pub end: Option<CalendarDateTime>,
    pub location: Option<String>,
    pub organizer_name: Option<String>,
    pub organizer_email: Option<String>,
    pub sequence: Option<u32>,
    pub description: Option<String>,
    /// For `METHOD:REPLY`, the attendee's reported `PARTSTAT` (e.g. `"ACCEPTED"`).
    pub attendee_status: Option<String>,
    /// Original `.ics` payload, ready to pass to a calendar app such as Kotori.
    pub raw_ics: String,
}

/// Keep opening an invitation independent of the size of the other files.
pub(crate) const MAX_CALENDAR_SECTION: u32 = 128 * 1024;

pub(crate) fn is_calendar_part(mime: &str, name: &str) -> bool {
    let kind = mime.split(';').next().unwrap_or_default().trim();
    kind.eq_ignore_ascii_case("text/calendar")
        || kind.eq_ignore_ascii_case("application/ics")
        || name.to_ascii_lowercase().ends_with(".ics")
}

pub(crate) fn small_calendar(parts: &[RemoteAttachment]) -> Option<&RemoteAttachment> {
    parts.iter().find(|part| {
        (1..=MAX_CALENDAR_SECTION).contains(&part.size) && is_calendar_part(&part.mime, &part.name)
    })
}

/// Looks up the first small invitation from a partially downloaded message.
/// The returned section identifies the specific file represented by the card.
/// No network request is made, and unrelated attachments are never read.
pub fn cached_calendar_invite(
    store: &Store,
    account: &Account,
    folder: &str,
    uid: u32,
    parts: &[RemoteAttachment],
) -> Option<(String, CalendarInvite)> {
    let part = small_calendar(parts)?;
    let data = store.cached_part_data(account, folder, uid, &part.section).ok()??;
    if data.len() > MAX_CALENDAR_SECTION as usize {
        return None;
    }
    let method = part.mime.split(';').skip(1).find_map(|param| {
        let (key, value) = param.split_once('=')?;
        key.trim().eq_ignore_ascii_case("method").then(|| value.trim().trim_matches('"'))
    });
    let invite = parse_ics(&String::from_utf8_lossy(&data), method)?;
    Some((part.section.clone(), invite))
}

/// Extracts the first calendar invitation (`text/calendar` or `.ics`) from a
/// raw RFC 5322 email message, if one is present.
pub fn calendar_invite(raw: &[u8]) -> Option<CalendarInvite> {
    let msg = MessageParser::default().parse(raw)?;
    for part in &msg.parts {
        let (is_cal, mime_method) = match part.content_type() {
            Some(ct) => {
                let ctype = ct.ctype().to_ascii_lowercase();
                let subtype = ct.subtype().map(|s| s.to_ascii_lowercase()).unwrap_or_default();
                let is_type = (ctype == "text" && subtype == "calendar")
                    || (ctype == "application" && subtype == "ics");
                let method = ct.attribute("method").map(|m| m.to_string());
                (is_type, method)
            }
            None => (false, None),
        };
        let is_ics_name = part
            .attachment_name()
            .is_some_and(|n| n.to_ascii_lowercase().ends_with(".ics"));
        if !is_cal && !is_ics_name {
            continue;
        }
        let text = String::from_utf8_lossy(part.contents()).into_owned();
        if let Some(invite) = parse_ics(&text, mime_method.as_deref()) {
            return Some(invite);
        }
    }
    None
}

/// Parses an RFC 5545 iCalendar string into a `CalendarInvite`.
pub fn parse_ics(ics: &str, mime_method: Option<&str>) -> Option<CalendarInvite> {
    let lines = unfold_lines(ics);
    let mut method: Option<CalendarMethod> = mime_method.map(CalendarMethod::parse);
    let mut in_event = false;
    let mut alarm_depth: usize = 0;

    let mut uid = String::new();
    let mut summary = String::new();
    let mut recurrence_id = None;
    let mut start: Option<CalendarDateTime> = None;
    let mut end: Option<CalendarDateTime> = None;
    let mut location: Option<String> = None;
    let mut organizer_name: Option<String> = None;
    let mut organizer_email: Option<String> = None;
    let mut sequence: Option<u32> = None;
    let mut description: Option<String> = None;
    let mut attendee_status: Option<String> = None;

    for line in &lines {
        let Some((name, params, value)) = split_content_line(line) else { continue };
        let upper = name.to_ascii_uppercase();
        if upper == "BEGIN" {
            let block = value.trim().to_ascii_uppercase();
            if block == "VEVENT" && !in_event {
                in_event = true;
            } else if in_event && block == "VALARM" {
                alarm_depth += 1;
            }
            continue;
        }
        if upper == "END" {
            let block = value.trim().to_ascii_uppercase();
            if block == "VALARM" && alarm_depth > 0 {
                alarm_depth -= 1;
            } else if block == "VEVENT" && in_event {
                break;
            }
            continue;
        }
        if !in_event {
            if upper == "METHOD" {
                method = Some(CalendarMethod::parse(value));
            }
            continue;
        }
        if alarm_depth > 0 {
            continue;
        }

        match upper.as_str() {
            "UID" => uid = value.trim().to_string(),
            "SUMMARY" => summary = unescape_ics_text(value),
            "DESCRIPTION" => {
                let d = unescape_ics_text(value);
                if !d.trim().is_empty() {
                    description = Some(d);
                }
            }
            "LOCATION" => {
                let loc = unescape_ics_text(value);
                if !loc.trim().is_empty() {
                    location = Some(loc);
                }
            }
            "SEQUENCE" => {
                if let Ok(seq) = value.trim().parse::<u32>() {
                    sequence = Some(seq);
                }
            }
            "DTSTART" | "DTEND" | "RECURRENCE-ID" => {
                let tzid = param_value(&params, "TZID");
                let is_date = param_value(&params, "VALUE")
                    .is_some_and(|v| v.eq_ignore_ascii_case("DATE"));
                let date = CalendarDateTime::parse(value, tzid, is_date);
                match upper.as_str() {
                    "DTSTART" => start = date,
                    "DTEND" => end = date,
                    // Do not turn an invalid occurrence into a series-wide reply.
                    _ => recurrence_id = Some(date?),
                }
            }
            "ORGANIZER" => {
                if let Some(cn) = param_value(&params, "CN") {
                    if !cn.is_empty() {
                        organizer_name = Some(cn);
                    }
                }
                let addr = strip_mailto(value);
                if !addr.is_empty() {
                    organizer_email = Some(addr);
                }
            }
            "ATTENDEE" if attendee_status.is_none() => {
                if let Some(stat) = param_value(&params, "PARTSTAT") {
                    attendee_status = Some(stat.to_ascii_uppercase());
                }
            }
            _ => {}
        }
    }

    let start = start?;
    if summary.trim().is_empty() {
        summary = "Calendar Event".to_string();
    }
    Some(CalendarInvite {
        uid,
        method: method.unwrap_or(CalendarMethod::Publish),
        summary,
        recurrence_id,
        start,
        end,
        location,
        organizer_name,
        organizer_email,
        sequence,
        description,
        attendee_status,
        raw_ics: ics.to_string(),
    })
}

/// Builds an RFC 5545 / RFC 6047 iTIP `METHOD:REPLY` `.ics` payload for an RSVP.
pub fn build_rsvp_ics(
    invite: &CalendarInvite,
    attendee_email: &str,
    attendee_name: &str,
    status: RsvpStatus,
    now_unix: i64,
) -> String {
    let dtstamp = format_unix_utc_ics(now_unix);
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_string(),
        "PRODID:-//Hato//Mail//EN".to_string(),
        "VERSION:2.0".to_string(),
        "METHOD:REPLY".to_string(),
        "BEGIN:VEVENT".to_string(),
        format!("UID:{}", sanitize_line(&invite.uid)),
        format!("DTSTAMP:{dtstamp}"),
        invite.start.to_ics_line("DTSTART"),
    ];
    if let Some(id) = &invite.recurrence_id {
        lines.push(id.to_ics_line("RECURRENCE-ID"));
    }
    if let Some(end) = &invite.end {
        lines.push(end.to_ics_line("DTEND"));
    }
    if let Some(seq) = invite.sequence {
        lines.push(format!("SEQUENCE:{seq}"));
    }
    lines.push(format!("SUMMARY:{}", escape_ics_text(&invite.summary)));
    if let Some(loc) = &invite.location {
        lines.push(format!("LOCATION:{}", escape_ics_text(loc)));
    }
    if let Some(org_email) = &invite.organizer_email {
        let safe_email = sanitize_line(org_email);
        if let Some(org_name) = &invite.organizer_name {
            lines.push(format!(
                "ORGANIZER;CN=\"{}\":mailto:{safe_email}",
                sanitize_quoted_param(org_name)
            ));
        } else {
            lines.push(format!("ORGANIZER:mailto:{safe_email}"));
        }
    }
    let safe_att_email = sanitize_line(attendee_email);
    let safe_att_name = sanitize_quoted_param(attendee_name);
    if safe_att_name.is_empty() {
        lines.push(format!("ATTENDEE;PARTSTAT={}:mailto:{safe_att_email}", status.partstat()));
    } else {
        lines.push(format!(
            "ATTENDEE;CN=\"{safe_att_name}\";PARTSTAT={}:mailto:{safe_att_email}",
            status.partstat()
        ));
    }
    lines.push("END:VEVENT".to_string());
    lines.push("END:VCALENDAR".to_string());
    // RFC 5545 folds after at most 75 octets, counting the continuation
    // space. Never split the UTF-8 representation of a character.
    let mut out = String::new();
    for line in lines {
        let mut width = 0;
        for ch in line.chars() {
            if width + ch.len_utf8() > 75 {
                out.push_str("\r\n ");
                width = 1;
            }
            out.push(ch);
            width += ch.len_utf8();
        }
        out.push_str("\r\n");
    }
    out
}

/// Unfolds RFC 5545 folded lines (CRLF/LF followed by a single space or tab).
fn unfold_lines(ics: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in ics.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(cont) = line.strip_prefix(' ').or_else(|| line.strip_prefix('\t')) {
            if let Some(last) = out.last_mut() {
                last.push_str(cont);
                continue;
            }
        }
        if !line.is_empty() {
            out.push(line.to_string());
        }
    }
    out
}

type ContentLine<'a> = (&'a str, Vec<(&'a str, &'a str)>, &'a str);

/// Splits an RFC 5545 content line into `(name, params, value)`, respecting
/// double-quoted parameter values that may contain `:` or `;`.
fn split_content_line(line: &str) -> Option<ContentLine<'_>> {
    let bytes = line.as_bytes();
    let mut in_quotes = false;
    let mut colon = None;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if b == b':' && !in_quotes {
            colon = Some(i);
            break;
        }
    }
    let colon = colon?;
    let head = &line[..colon];
    let value = &line[colon + 1..];

    let mut parts: Vec<&str> = Vec::new();
    let mut start = 0;
    in_quotes = false;
    for (i, &b) in head.as_bytes().iter().enumerate() {
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if b == b';' && !in_quotes {
            parts.push(&head[start..i]);
            start = i + 1;
        }
    }
    parts.push(&head[start..]);

    let name = parts.first()?.trim();
    if name.is_empty() {
        return None;
    }
    let mut params = Vec::new();
    for p in parts.iter().skip(1) {
        if let Some((k, v)) = p.split_once('=') {
            params.push((k.trim(), v.trim()));
        }
    }
    Some((name, params, value))
}

fn param_value(params: &[(&str, &str)], key: &str) -> Option<String> {
    params
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.trim().trim_matches('"').to_string())
}

fn strip_mailto(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("mailto:")) {
        trimmed[7..].trim().to_string()
    } else {
        trimmed.to_string()
    }
}

fn unescape_ics_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') | Some('N') => out.push('\n'),
                Some(',') => out.push(','),
                Some(';') => out.push(';'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn escape_ics_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            _ => out.push(c),
        }
    }
    out
}

fn sanitize_line(s: &str) -> String {
    s.chars().filter(|&c| c != '\r' && c != '\n').collect::<String>().trim().to_string()
}

fn sanitize_quoted_param(s: &str) -> String {
    sanitize_line(s).replace('"', "")
}

fn sanitize_param(s: &str) -> String {
    s.chars()
        .filter(|&c| !matches!(c, '\r' | '\n' | '"' | ';' | ':'))
        .collect::<String>()
        .trim()
        .to_string()
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = year as i64 - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Formats a Unix timestamp in seconds as RFC 5545 UTC `YYYYMMDDTHHMMSSZ`.
fn format_unix_utc_ics(unix: i64) -> String {
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    let hour = secs / 3600;
    let minute = (secs % 3600) / 60;
    let second = secs % 60;
    format!("{year:04}{m:02}{d:02}T{hour:02}{minute:02}{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multipart_calendar_invitation_with_folded_lines_and_valarm() {
        let raw = concat!(
            "From: Jonas Weber <jonas@example.test>\r\n",
            "To: you@example.test\r\n",
            "Subject: Lunch next week?\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n",
            "--b\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Hi, see invite attached.\r\n",
            "--b\r\n",
            "Content-Type: text/calendar; charset=utf-8; method=REQUEST\r\n\r\n",
            "BEGIN:VCALENDAR\r\n",
            "VERSION:2.0\r\n",
            "METHOD:REQUEST\r\n",
            "BEGIN:VEVENT\r\n",
            "UID:lunch-42@example.test\r\n",
            "SEQUENCE:2\r\n",
            "DTSTART;TZID=America/Los_Angeles:20261223T123000\r\n",
            "DTEND;TZID=America/Los_Angeles:20261223T133000\r\n",
            "SUMMARY:Lunch with \r\n Jonas\\, downtown\r\n",
            "LOCATION:Café Nord\\, 4th Ave\r\n",
            "ORGANIZER;CN=\"Jonas Weber\":mailto:jonas@example.test\r\n",
            "BEGIN:VALARM\r\n",
            "ACTION:DISPLAY\r\n",
            "SUMMARY:Alarm summary must be ignored\r\n",
            "DESCRIPTION:Alarm description must be ignored\r\n",
            "END:VALARM\r\n",
            "END:VEVENT\r\n",
            "END:VCALENDAR\r\n",
            "--b--\r\n",
        );

        let inv = calendar_invite(raw.as_bytes()).expect("invite parsed");
        assert_eq!(inv.uid, "lunch-42@example.test");
        assert_eq!(inv.method, CalendarMethod::Request);
        assert_eq!(inv.sequence, Some(2));
        assert_eq!(inv.summary, "Lunch with Jonas, downtown");
        assert_eq!(inv.location.as_deref(), Some("Café Nord, 4th Ave"));
        assert_eq!(inv.organizer_name.as_deref(), Some("Jonas Weber"));
        assert_eq!(inv.organizer_email.as_deref(), Some("jonas@example.test"));
        assert_eq!((inv.start.year, inv.start.month, inv.start.day, inv.start.hour, inv.start.minute), (2026, 12, 23, 12, 30));
        assert_eq!(inv.start.tzid.as_deref(), Some("America/Los_Angeles"));
        assert!(!inv.start.all_day);
        assert!(inv.description.is_none());
    }

    #[test]
    fn parses_all_day_event_and_builds_valid_rsvp_reply() {
        let ics = concat!(
            "BEGIN:VCALENDAR\r\n",
            "VERSION:2.0\r\n",
            "METHOD:REQUEST\r\n",
            "BEGIN:VEVENT\r\n",
            "UID:cabin-2026@example.test\r\n",
            "DTSTART;VALUE=DATE:20261225\r\n",
            "DTEND;VALUE=DATE:20261227\r\n",
            "SUMMARY:Cabin Weekend\r\n",
            "ORGANIZER;CN=Ingrid Solheim:MAILTO:ingrid@example.test\r\n",
            "END:VEVENT\r\n",
            "END:VCALENDAR\r\n",
        );
        let inv = parse_ics(ics, None).expect("all-day invite");
        assert!(inv.start.all_day);
        assert_eq!((inv.start.year, inv.start.month, inv.start.day), (2026, 12, 25));

        let reply_ics = build_rsvp_ics(&inv, "you@icloud.com", "Alex", RsvpStatus::Accepted, 1_798_720_000);
        assert!(reply_ics.contains("METHOD:REPLY\r\n"), "{reply_ics}");
        assert!(reply_ics.contains("UID:cabin-2026@example.test\r\n"), "{reply_ics}");
        assert!(reply_ics.contains("DTSTART;VALUE=DATE:20261225\r\n"), "{reply_ics}");
        assert!(reply_ics.contains("ATTENDEE;CN=\"Alex\";PARTSTAT=ACCEPTED:mailto:you@icloud.com\r\n"), "{reply_ics}");

        // Round-trip our generated reply through parse_ics.
        let parsed_reply = parse_ics(&reply_ics, None).expect("reply round-trips");
        assert_eq!(parsed_reply.method, CalendarMethod::Reply);
        assert_eq!(parsed_reply.attendee_status.as_deref(), Some("ACCEPTED"));
    }
}
