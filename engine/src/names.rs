//! Folder names. IMAP servers spell names outside plain ASCII in "modified
//! UTF-7" ("Entw&APw-rfe" for "Entwürfe"). These turn that into text people
//! can read, and back.

use base64::engine::general_purpose::STANDARD_NO_PAD;
use base64::Engine;

/// A folder name as the server spells it, made readable. Text that is not
/// valid modified UTF-7 is returned as it came.
pub fn decode(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('-') else { return raw.to_string() };
        let coded = &after[..end];
        if coded.is_empty() {
            out.push('&');
        } else {
            let Ok(bytes) = STANDARD_NO_PAD.decode(coded.replace(',', "/")) else { return raw.to_string() };
            if bytes.len() % 2 != 0 {
                return raw.to_string();
            }
            let units: Vec<u16> = bytes.chunks(2).map(|p| u16::from_be_bytes([p[0], p[1]])).collect();
            let Ok(text) = String::from_utf16(&units) else { return raw.to_string() };
            out.push_str(&text);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Readable text spelled the way the server wants a folder name.
pub fn encode(name: &str) -> String {
    let mut out = String::new();
    let mut run: Vec<u16> = Vec::new();
    let flush = |run: &mut Vec<u16>, out: &mut String| {
        if !run.is_empty() {
            let bytes: Vec<u8> = run.iter().flat_map(|u| u.to_be_bytes()).collect();
            out.push('&');
            out.push_str(&STANDARD_NO_PAD.encode(bytes).replace('/', ","));
            out.push('-');
            run.clear();
        }
    };
    for c in name.chars() {
        if (' '..='~').contains(&c) {
            flush(&mut run, &mut out);
            if c == '&' {
                out.push_str("&-");
            } else {
                out.push(c);
            }
        } else {
            let mut buf = [0u16; 2];
            run.extend_from_slice(c.encode_utf16(&mut buf));
        }
    }
    flush(&mut run, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::{decode, encode};

    #[test]
    fn folder_names_round_trip() {
        for (raw, readable) in [
            ("INBOX", "INBOX"),
            ("Entw&APw-rfe", "Entwürfe"),
            ("&ZeVnLIqe-", "日本語"),
            ("Tom &- Jerry", "Tom & Jerry"),
            ("[Gmail]/Enviados", "[Gmail]/Enviados"),
        ] {
            assert_eq!(decode(raw), readable);
            assert_eq!(encode(readable), raw);
        }
        // Characters outside the basic plane take two units each.
        assert_eq!(decode(&encode("Reise 🌋")), "Reise 🌋");
        assert!(encode("Reise 🌋").is_ascii());
        // Broken spellings are shown as they came, not dropped.
        assert_eq!(decode("Half &AP"), "Half &AP");
        assert_eq!(decode("Odd &AA-"), "Odd &AA-");
    }
}
