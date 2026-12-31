//! Email HTML sanitization, strict CSP wrapping, print document formatting,
//! remote-image detection, and `mailto:` URI parsing.

use crate::{compose, long_date};
use hato_engine::{MessageBody, MessageSummary};

/// Finds the end index (past `>`) of an HTML tag starting at `start`,
/// respecting single- and double-quoted attribute values.
pub(crate) fn find_tag_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return i + 1,
            None => {}
        }
        i += 1;
    }
    bytes.len()
}

/// Strips dangerous HTML elements (such as `<meta http-equiv="refresh">`,
/// `<base>`, `<link>`, `<script>`, `<iframe>`, `<object>`, `<embed>`,
/// `<applet>`) and outer document wrappers (`<!DOCTYPE>`, `<html>`, `<head>`,
/// `<body>`) so the email sits safely inside one strict CSP wrapper.
pub(crate) fn sanitize_email_html(html: &str) -> String {
    const BLOCK_TAGS: &[&str] = &["script", "iframe", "object", "applet"];
    const STRIP_TAGS: &[&str] = &["meta", "base", "link", "embed", "html", "head", "body"];

    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Strip HTML comments (which could smuggle conditional tags in weird parsers).
            if bytes[i..].starts_with(b"<!--") {
                if let Some(rel) = html[i + 4..].find("-->") {
                    i = i + 4 + rel + 3;
                    continue;
                }
                break;
            }
            // Strip <!DOCTYPE ...>
            if bytes[i..].len() >= 9 && bytes[i..i + 9].eq_ignore_ascii_case(b"<!doctype") {
                i = find_tag_end(bytes, i);
                continue;
            }
            let mut j = i + 1;
            let closing = if j < bytes.len() && bytes[j] == b'/' {
                j += 1;
                true
            } else {
                false
            };
            let name_start = j;
            while j < bytes.len() && bytes[j].is_ascii_alphanumeric() {
                j += 1;
            }
            let name = html[name_start..j].to_ascii_lowercase();
            let valid_delim = j >= bytes.len() || !bytes[j].is_ascii_alphabetic();
            if valid_delim && !name.is_empty() {
                if !closing && BLOCK_TAGS.contains(&name.as_str()) {
                    let tag_end = find_tag_end(bytes, i);
                    // Skip until matching </tag> (or EOF if unclosed).
                    let close_needle = format!("</{name}");
                    let rest_lower = html[tag_end..].to_ascii_lowercase();
                    if let Some(rel) = rest_lower.find(&close_needle) {
                        i = find_tag_end(bytes, tag_end + rel);
                    } else {
                        i = bytes.len();
                    }
                    continue;
                }
                if STRIP_TAGS.contains(&name.as_str()) || (closing && BLOCK_TAGS.contains(&name.as_str())) {
                    i = find_tag_end(bytes, i);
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

/// Wraps a message's HTML so that it cannot run scripts, redirect via
/// meta-refresh, or fetch anything from the internet, except pictures once
/// they have been allowed.
pub(crate) fn safe_page(html: &str, pictures: bool) -> String {
    let img = if pictures { "img-src data: cid: https: http:;" } else { "img-src data: cid:;" };
    let cleaned = sanitize_email_html(html);
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
         base-uri 'none'; form-action 'none'; style-src 'unsafe-inline'; {img}\">\
         <meta name=\"color-scheme\" content=\"light\">\
         <style>body{{font-family:sans-serif;font-size:15px;color:#1c1c1e;background:#ffffff;\
         margin:0;padding:16px 18px;overflow-wrap:anywhere}}\
         img{{max-width:100%;height:auto}}</style></head><body>{cleaned}</body></html>"
    )
}

pub(crate) fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Builds a print-ready HTML document containing the message headers and body,
/// wrapped under the same strict CSP as `safe_page`.
pub(crate) fn printable_page(m: &MessageSummary, body: Option<&MessageBody>, pictures: bool) -> String {
    let img = if pictures { "img-src data: cid: https: http:;" } else { "img-src data: cid:;" };
    let subject = escape_html(if m.subject.is_empty() { "(No subject)" } else { &m.subject });
    let from = if m.from_name.is_empty() {
        escape_html(&m.from_addr)
    } else if m.from_addr.is_empty() {
        escape_html(&m.from_name)
    } else {
        format!("{} &lt;{}&gt;", escape_html(&m.from_name), escape_html(&m.from_addr))
    };
    let to_line = if m.to.trim().is_empty() {
        String::new()
    } else {
        format!("<div><strong>To:</strong> {}</div>", escape_html(&m.to))
    };
    let date = escape_html(&long_date(m.date));
    let content = match body {
        Some(MessageBody { html: Some(html), raw, .. }) if !html.trim().is_empty() => {
            let inlined = hato_engine::html_with_inline_images(raw, html);
            sanitize_email_html(&inlined)
        }
        Some(b) => format!(
            "<pre style=\"white-space:pre-wrap;font-family:sans-serif;font-size:14px;margin:0\">{}</pre>",
            escape_html(b.text.trim_end())
        ),
        None => "<p><em>Message body has not been downloaded.</em></p>".into(),
    };
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
         base-uri 'none'; form-action 'none'; style-src 'unsafe-inline'; {img}\">\
         <meta name=\"color-scheme\" content=\"light\">\
         <style>body{{font-family:sans-serif;font-size:14px;color:#111;margin:20px;overflow-wrap:anywhere}}\
         h1{{font-size:20px;margin:0 0 8px 0}}.hdr{{font-size:12px;color:#444;line-height:1.5;margin-bottom:14px;padding-bottom:10px;border-bottom:1px solid #ccc}}\
         img{{max-width:100%;height:auto}}</style></head><body>\
         <h1>{subject}</h1>\
         <div class=\"hdr\"><div><strong>From:</strong> {from}</div>{to_line}<div><strong>Date:</strong> {date}</div></div>\
         {content}</body></html>"
    )
}

/// True when `uri` is the internal `about:blank` document loaded by `load_html`.
pub(crate) fn is_allowed_internal_navigation(uri: &str) -> bool {
    uri.eq_ignore_ascii_case("about:blank")
}

/// True when `uri` uses an allowed external scheme (`http:`, `https:`, `mailto:`).
pub(crate) fn is_allowed_external_uri(uri: &str) -> bool {
    let lower = uri.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

pub(crate) fn has_remote_pictures(html: &str) -> bool {
    // Normalize whitespace so `src = "https://..."` and `url( https://... )` match.
    let compact: String = html
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    [
        "src=\"http",
        "src='http",
        "src=http",
        "src=\"//",
        "src='//",
        "src=//",
        "srcset=\"http",
        "srcset='http",
        "srcset=http",
        "srcset=\"//",
        "srcset='//",
        "url(http",
        "url(\"http",
        "url('http",
        "url(//",
        "url(\"//",
        "url('//",
        "background=\"http",
        "background='http",
        "background=http",
        "background=\"//",
        "background='//",
    ]
    .iter()
    .any(|p| compact.contains(p))
}


pub(crate) fn percent_decode_uri(input: &str) -> String {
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

pub(crate) fn strip_header_breaks(s: &str) -> String {
    s.replace(['\r', '\n'], " ").trim().to_string()
}

pub(crate) fn parse_mailto(uri: &str) -> Option<compose::Start> {
    let trimmed = uri.trim();
    if trimmed.len() < 7 || !trimmed[..7].eq_ignore_ascii_case("mailto:") {
        return None;
    }
    let rest = &trimmed[7..];
    let (raw_to, query) = match rest.split_once('?') {
        Some((to, q)) => (to, Some(q)),
        None => (rest, None),
    };
    let mut to = strip_header_breaks(&percent_decode_uri(raw_to));
    let mut cc = String::new();
    let mut bcc = String::new();
    let mut subject = String::new();
    let mut body = String::new();
    if let Some(q) = query {
        for pair in q.split('&') {
            let Some((k, v)) = pair.split_once('=') else { continue };
            let decoded = percent_decode_uri(v);
            match k.to_ascii_lowercase().as_str() {
                "to" => {
                    let extra = strip_header_breaks(&decoded);
                    if !extra.is_empty() {
                        if !to.is_empty() {
                            to.push_str(", ");
                        }
                        to.push_str(&extra);
                    }
                }
                "cc" => cc = strip_header_breaks(&decoded),
                "bcc" => bcc = strip_header_breaks(&decoded),
                "subject" => subject = strip_header_breaks(&decoded),
                "body" => body = decoded,
                _ => {}
            }
        }
    }
    Some(compose::Start::Mailto { to, cc, bcc, subject, body })
}

#[cfg(test)]
mod tests {
    use super::{
        has_remote_pictures, is_allowed_external_uri, is_allowed_internal_navigation, parse_mailto,
        printable_page, safe_page,
    };
    use crate::compose;

    #[test]
    fn safe_page_strips_meta_refresh_base_link_and_scripts() {
        let evil = "<!DOCTYPE html><html><head>\
            <META HTTP-EQUIV=\"refresh\" CONTENT=\"0;url=https://evil.example/track\">\
            <base href=\"https://evil.example/\">\
            <link rel=\"dns-prefetch\" href=\"https://evil.example\">\
            <style>p{color:blue}</style>\
            </head><body><p>Hello</p><script>alert(1)</script><iframe src=\"https://evil.example\">x</iframe></body></html>";
        let page = safe_page(evil, false);
        assert!(page.contains("base-uri 'none'"), "{page}");
        assert!(page.contains("form-action 'none'"), "{page}");
        assert!(!page.to_ascii_lowercase().contains("http-equiv=\"refresh\""), "{page}");
        assert!(!page.to_ascii_lowercase().contains("<base "), "{page}");
        assert!(!page.to_ascii_lowercase().contains("<link "), "{page}");
        assert!(!page.to_ascii_lowercase().contains("<script"), "{page}");
        assert!(!page.to_ascii_lowercase().contains("<iframe"), "{page}");
        assert!(page.contains("<style>p{color:blue}</style>"), "{page}");
        assert!(page.contains("<p>Hello</p>"), "{page}");
    }

    #[test]
    fn navigation_policy_helpers_restrict_internal_and_external_uris() {
        assert!(is_allowed_internal_navigation("about:blank"));
        assert!(!is_allowed_internal_navigation("https://evil.example/track"));
        assert!(!is_allowed_internal_navigation("file:///etc/passwd"));
        assert!(is_allowed_external_uri("HTTPS://example.com"));
        assert!(is_allowed_external_uri("mailto:a@example.com"));
        assert!(!is_allowed_external_uri("javascript:alert(1)"));
        assert!(!is_allowed_external_uri("file:///etc/passwd"));
    }

    #[test]
    fn remote_picture_detection_handles_spaces_srcset_and_protocol_relative() {
        assert!(has_remote_pictures("<img src = \"https://example.com/a.png\">"));
        assert!(has_remote_pictures("<img srcset=\"https://example.com/a.png 2x\">"));
        assert!(has_remote_pictures("<img src=\"//cdn.example.com/a.png\">"));
        assert!(has_remote_pictures("<div style=\"background: url( https://example.com/bg.jpg )\">"));
        assert!(!has_remote_pictures("<img src=\"data:image/png;base64,AAAA\">"));
    }

    #[test]
    fn parse_mailto_decodes_fields_and_strips_header_newlines() {
        let Some(compose::Start::Mailto { to, cc, bcc, subject, body }) =
            parse_mailto("MAILTO:alice@example.test?cc=bob%40example.test&subject=Hello%20World%0D%0ABcc:evil&body=Line%201%0ALine%202")
        else {
            panic!("expected Mailto start");
        };
        assert_eq!(to, "alice@example.test");
        assert_eq!(cc, "bob@example.test");
        assert_eq!(bcc, "");
        assert_eq!(subject, "Hello World  Bcc:evil");
        assert_eq!(body, "Line 1\nLine 2");
        assert!(parse_mailto("https://example.com").is_none());
    }

    #[test]
    fn printable_page_escapes_headers_and_sanitizes_html() {
        let summary = hato_engine::MessageSummary {
            account: "icloud".into(),
            folder: "INBOX".into(),
            uid: 1,
            from_name: "Alice <Boss>".into(),
            from_addr: "alice@example.test".into(),
            to: "you@icloud.com".into(),
            subject: "Q1 & Q2 <Plan>".into(),
            preview: String::new(),
            date: 1_700_000_000,
            seen: true,
            flagged: false,
            has_attachments: false,
            size: 120,
            has_body: true,
            message_id: None,
            thread_key: "t".into(),
        };
        let html_body = hato_engine::MessageBody {
            text: "Fallback".into(),
            html: Some("<p>Hello <b>world</b></p><script>alert(1)</script>".into()),
            raw: Vec::new(),
        };
        let doc = printable_page(&summary, Some(&html_body), false);
        assert!(doc.contains("<h1>Q1 &amp; Q2 &lt;Plan&gt;</h1>"), "{doc}");
        assert!(doc.contains("Alice &lt;Boss&gt; &lt;alice@example.test&gt;"), "{doc}");
        assert!(doc.contains("<strong>To:</strong> you@icloud.com"), "{doc}");
        assert!(doc.contains("default-src 'none'"), "{doc}");
        assert!(!doc.contains("<script"), "{doc}");
        assert!(doc.contains("<p>Hello <b>world</b></p>"), "{doc}");

        let plain_body = hato_engine::MessageBody {
            text: "Line 1 <tag>\nLine 2".into(),
            html: None,
            raw: Vec::new(),
        };
        let plain_doc = printable_page(&summary, Some(&plain_body), false);
        assert!(plain_doc.contains("Line 1 &lt;tag&gt;\nLine 2"), "{plain_doc}");
    }
}
