//! Small IMAP and SMTP servers that run inside the tests, on this computer
//! only. No real account or password is involved.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

pub const TEST_PASSWORD: &str = "test-pass";
/// The access token the test server accepts from the user "you".
#[allow(dead_code)]
pub const TEST_TOKEN: &str = "test-token";
const TEST_TOKEN_REPLY: &str = "dXNlcj15b3UBYXV0aD1CZWFyZXIgdGVzdC10b2tlbgEB";

#[derive(Clone, Debug)]
pub struct Msg {
    pub uid: u32,
    pub flags: Vec<String>,
    pub raw: Vec<u8>,
}

impl Msg {
    pub fn has(&self, flag: &str) -> bool {
        self.flags.iter().any(|f| f.eq_ignore_ascii_case(flag))
    }
}

pub struct Folder {
    pub name: &'static str,
    /// The role the server reports, such as "\\Archive", or "" for none.
    pub role: &'static str,
    pub messages: Vec<Msg>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ListFault {
    Refuse,
    RejectStatus,
    Disconnect,
}

pub struct Server {
    pub uid_validity: u32,
    pub folders: Vec<Folder>,
    pub has_move: bool,
    pub has_uidplus: bool,
    pub has_idle: bool,
    /// Signals that the next IDLE snapshot has been established.
    pub idle_ready: Option<tokio::sync::oneshot::Sender<()>>,
    /// When set, the server stops answering, like a connection gone dead.
    pub stall: bool,
    /// Whether the server reports a change counter when a folder is opened.
    pub has_modseq: bool,
    /// Whether the server advertises and supports RFC 7162 QRESYNC.
    pub has_qresync: bool,
    /// Whether the server advertises and supports RFC 5819 LIST-STATUS.
    pub has_list_status: bool,
    /// Whether the server advertises and supports RFC 4978 COMPRESS=DEFLATE.
    pub has_compress: bool,
    /// UIDs reported in `* VANISHED (EARLIER)` when a client issues `CHANGEDSINCE ... VANISHED`.
    pub vanished_uids: Vec<u32>,
    /// How many times a client has asked for message data.
    pub uid_fetches: u32,
    /// How many times a client has signed out properly.
    pub logouts: u32,
    /// When set, searches that name a character set are refused, as strict
    /// servers do for text beyond plain ASCII.
    pub refuse_charset_search: bool,
    /// When set, advertises COMPRESS=DEFLATE (when has_compress is true) but
    /// refuses the COMPRESS DEFLATE command with NO.
    pub refuse_compress: bool,
    /// When set, refuses UID SEARCH HEADER Message-ID with NO.
    pub refuse_message_id_search: bool,
    /// Reject writes or targeted deletions despite advertising the command.
    pub refuse_uid_store: bool,
    pub refuse_uid_expunge: bool,
    /// Interrupt LIST after one row, with NO or a dropped connection.
    pub list_fault: Option<ListFault>,
    /// Return a plausible UID before rejecting a search.
    pub partial_search: bool,
    /// Return only one matching FETCH row and then a tagged NO in INBOX.
    pub partial_uid_fetch: Option<&'static str>,
    /// How many UID FETCH commands used CONDSTORE CHANGEDSINCE.
    pub changedsince_fetches: u32,
    /// How many UID FETCH commands used QRESYNC CHANGEDSINCE ... VANISHED.
    pub qresync_fetches: u32,
    /// How many per-folder STATUS commands were received.
    pub status_calls: u32,
    /// How many LIST ... RETURN (... STATUS ...) commands were received.
    pub list_status_calls: u32,
    /// How many COMPRESS DEFLATE handshakes completed.
    pub compress_calls: u32,
    /// How many UID FETCH commands requested the full `BODY.PEEK[]`.
    pub full_body_fetches: u32,
    /// How many UID FETCH commands requested `BODYSTRUCTURE`.
    pub bodystructure_fetches: u32,
    /// How many UID FETCH commands requested a specific MIME section `BODY.PEEK[<digits>]`.
    pub section_fetches: u32,
    /// Optional per-UID IMAP BODYSTRUCTURE strings returned on `BODYSTRUCTURE` fetches.
    pub custom_bodystructure: std::collections::HashMap<u32, String>,
    /// Optional per-(UID, section) raw MIME section bytes returned on `BODY.PEEK[<section>]`.
    pub custom_sections: std::collections::HashMap<(u32, String), Vec<u8>>,
    /// How many successful IMAP LOGIN / AUTHENTICATE handshakes occurred.
    pub logins: u32,
    pub next_uid: u32,
}

impl Server {
    pub fn folder(&self, name: &str) -> &Folder {
        self.folders.iter().find(|f| f.name == name).expect("folder exists")
    }
    pub fn folder_mut(&mut self, name: &str) -> &mut Folder {
        self.folders.iter_mut().find(|f| f.name == name).expect("folder exists")
    }
    pub fn inbox(&mut self) -> &mut Vec<Msg> {
        &mut self.folder_mut("INBOX").messages
    }
}

pub fn message(uid: u32, flags: &str, from: &str, subject: &str, date: &str, body: &str) -> Msg {
    let raw = format!(
        "From: {from}\r\nTo: You <you@example.test>\r\nSubject: {subject}\r\nDate: {date}\r\n\
         Message-ID: <{uid}@example.test>\r\nMIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n"
    );
    Msg {
        uid,
        flags: flags.split_whitespace().map(|s| s.to_string()).collect(),
        raw: raw.into_bytes(),
    }
}

/// A reply: like `message`, with the headers that link it to earlier mail.
pub fn reply(uid: u32, flags: &str, from: &str, subject: &str, date: &str, body: &str, references: &[u32]) -> Msg {
    let refs: Vec<String> = references.iter().map(|r| format!("<{r}@example.test>")).collect();
    let raw = format!(
        "From: {from}\r\nTo: You <you@example.test>\r\nSubject: {subject}\r\nDate: {date}\r\n\
         Message-ID: <{uid}@example.test>\r\nIn-Reply-To: {}\r\nReferences: {}\r\nMIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n",
        refs.last().cloned().unwrap_or_default(),
        refs.join(" ")
    );
    Msg {
        uid,
        flags: flags.split_whitespace().map(|s| s.to_string()).collect(),
        raw: raw.into_bytes(),
    }
}

fn in_set(set: &str, uid: u32, max: u32) -> bool {
    set.split(',').any(|part| {
        let num = |s: &str| if s == "*" { max } else { s.parse().unwrap_or(0) };
        match part.split_once(':') {
            Some((a, b)) => {
                let (a, b) = (num(a), num(b));
                uid >= a.min(b) && uid <= a.max(b)
            }
            None => uid == num(part),
        }
    })
}

fn unquote(s: &str) -> String {
    s.trim().trim_matches('"').to_string()
}

fn tokenize_search(query: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in query.chars() {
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
                tokens.push(std::mem::take(&mut cur));
            } else {
                cur.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch.is_whitespace() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn matches_imap_search(msg: &Msg, query: &str) -> bool {
    let tokens = tokenize_search(query);
    let raw_str = String::from_utf8_lossy(&msg.raw).to_lowercase();
    let header_end = raw_str.find("\r\n\r\n").unwrap_or(raw_str.len());
    let headers = &raw_str[..header_end];
    let header_line = |name: &str| -> String {
        headers
            .lines()
            .filter(|l| l.starts_with(name))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut i = 0;
    while i < tokens.len() {
        match tokens[i].to_uppercase().as_str() {
            "CHARSET" => i += 2,
            "UNSEEN" => {
                if msg.has("\\Seen") {
                    return false;
                }
                i += 1;
            }
            "SEEN" => {
                if !msg.has("\\Seen") {
                    return false;
                }
                i += 1;
            }
            "FLAGGED" => {
                if !msg.has("\\Flagged") {
                    return false;
                }
                i += 1;
            }
            "FROM" => {
                let needle = tokens.get(i + 1).map(|s| s.to_lowercase()).unwrap_or_default();
                if !header_line("from:").contains(&needle) {
                    return false;
                }
                i += 2;
            }
            "TO" => {
                let needle = tokens.get(i + 1).map(|s| s.to_lowercase()).unwrap_or_default();
                if !header_line("to:").contains(&needle) {
                    return false;
                }
                i += 2;
            }
            "SUBJECT" => {
                let needle = tokens.get(i + 1).map(|s| s.to_lowercase()).unwrap_or_default();
                if !header_line("subject:").contains(&needle) {
                    return false;
                }
                i += 2;
            }
            "TEXT" => {
                let needle = tokens.get(i + 1).map(|s| s.to_lowercase()).unwrap_or_default();
                if !raw_str.contains(&needle) {
                    return false;
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    true
}

async fn imap_connection(sock: tokio::net::TcpStream, state: Arc<Mutex<Server>>) {
    use async_compression::tokio::bufread::DeflateDecoder;
    use async_compression::tokio::write::DeflateEncoder;
    use std::pin::Pin;
    use tokio::io::{AsyncBufRead, AsyncWrite};

    let (rd, wr) = sock.into_split();
    let mut rd: Pin<Box<dyn AsyncBufRead + Send>> = Box::pin(BufReader::new(rd));
    let mut wr: Pin<Box<dyn AsyncWrite + Send>> = Box::pin(wr);
    let mut selected = String::from("INBOX");
    let _ = wr.write_all(b"* OK mock server ready\r\n").await;
    let _ = wr.flush().await;
    loop {
        let mut line = String::new();
        match rd.read_line(&mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let line = line.trim_end_matches(['\r', '\n']).to_string();
        let mut parts = line.splitn(2, ' ');
        let tag = parts.next().unwrap_or("").to_string();
        let rest = parts.next().unwrap_or("").to_string();
        let upper = rest.to_uppercase();
        let mut disconnect = false;
        let mut out: Vec<u8> = Vec::new();

        if upper.starts_with("APPEND") {
            // APPEND "folder" (flags) {n}  then the message itself.
            let n: usize = rest
                .rsplit_once('{')
                .and_then(|(_, n)| n.trim_end_matches('}').parse().ok())
                .unwrap_or(0);
            let after = rest[6..].trim();
            let (name, tail) = if let Some(stripped) = after.strip_prefix('"') {
                let end = stripped.find('"').unwrap_or(0);
                (stripped[..end].to_string(), stripped[end + 1..].to_string())
            } else {
                let mut it = after.splitn(2, ' ');
                (it.next().unwrap_or("").to_string(), it.next().unwrap_or("").to_string())
            };
            let flags: Vec<String> = match (tail.find('('), tail.find(')')) {
                (Some(a), Some(b)) => tail[a + 1..b].split_whitespace().map(|s| s.to_string()).collect(),
                _ => Vec::new(),
            };
            let _ = wr.write_all(b"+ go ahead\r\n").await;
            let _ = wr.flush().await;
            let mut raw = vec![0u8; n];
            if rd.read_exact(&mut raw).await.is_err() {
                return;
            }
            let mut crlf = String::new();
            let _ = rd.read_line(&mut crlf).await;
            let mut s = state.lock().unwrap();
            let uid = s.next_uid;
            s.next_uid += 1;
            match s.folders.iter_mut().find(|f| f.name == name) {
                Some(f) => {
                    f.messages.push(Msg { uid, flags, raw });
                    out.extend(format!("{tag} OK appended\r\n").bytes());
                }
                None => out.extend(format!("{tag} NO [TRYCREATE] no such folder\r\n").bytes()),
            }
        } else if upper.starts_with("CAPABILITY") {
            let s = state.lock().unwrap();
            out.extend(
                format!(
                    "* CAPABILITY IMAP4rev1 SPECIAL-USE{}{}{}{}{}{}{}\r\n{tag} OK done\r\n",
                    if s.has_idle { " IDLE" } else { "" },
                    if s.has_move { " MOVE" } else { "" },
                    if s.has_uidplus { " UIDPLUS" } else { "" },
                    if s.has_modseq { " CONDSTORE" } else { "" },
                    if s.has_qresync { " QRESYNC" } else { "" },
                    if s.has_list_status { " LIST-STATUS" } else { "" },
                    if s.has_compress { " COMPRESS=DEFLATE" } else { "" }
                )
                .bytes(),
            );
        } else if upper.starts_with("ENABLE") {
            let s = state.lock().unwrap();
            if s.has_qresync && upper.contains("QRESYNC") {
                out.extend(format!("* ENABLED QRESYNC\r\n{tag} OK enabled\r\n").bytes());
            } else {
                out.extend(format!("{tag} OK enabled\r\n").bytes());
            }
        } else if upper.starts_with("COMPRESS DEFLATE") {
            let (allow, refuse) = {
                let s = state.lock().unwrap();
                (s.has_compress, s.refuse_compress)
            };
            if allow && !refuse {
                state.lock().unwrap().compress_calls += 1;
                if wr.write_all(format!("{tag} OK compressing\r\n").as_bytes()).await.is_err()
                    || wr.flush().await.is_err()
                {
                    return;
                }
                rd = Box::pin(BufReader::new(DeflateDecoder::new(rd)));
                wr = Box::pin(DeflateEncoder::new(wr));
                continue;
            } else {
                out.extend(format!("{tag} NO compression unsupported\r\n").bytes());
            }
        } else if upper.starts_with("AUTHENTICATE XOAUTH2") {
            let _ = wr.write_all(b"+ \r\n").await;
            let _ = wr.flush().await;
            let mut reply = String::new();
            let _ = rd.read_line(&mut reply).await;
            // "user=you\x01auth=Bearer test-token\x01\x01" in base64.
            if reply.trim() == TEST_TOKEN_REPLY {
                state.lock().unwrap().logins += 1;
                out.extend(format!("{tag} OK signed in\r\n").bytes());
            } else {
                // A real server sends an error and waits for an empty line.
                let _ = wr.write_all(b"+ eyJzdGF0dXMiOiI0MDEifQ==\r\n").await;
                let _ = wr.flush().await;
                let mut empty = String::new();
                let _ = rd.read_line(&mut empty).await;
                out.extend(format!("{tag} NO [AUTHENTICATIONFAILED] bad token\r\n").bytes());
            }
        } else if upper.starts_with("LOGIN") {
            if rest.contains(TEST_PASSWORD) {
                state.lock().unwrap().logins += 1;
                out.extend(format!("{tag} OK signed in\r\n").bytes());
            } else {
                out.extend(format!("{tag} NO [AUTHENTICATIONFAILED] wrong password\r\n").bytes());
            }
        } else if upper.starts_with("LIST") {
            let mut s = state.lock().unwrap();
            let want_status = s.has_list_status && upper.contains("RETURN") && upper.contains("STATUS");
            if want_status {
                s.list_status_calls += 1;
            }
            let fault = s.list_fault.filter(|&fault| fault != ListFault::RejectStatus || want_status);
            for f in &s.folders {
                out.extend(
                    format!(
                        "* LIST (\\HasNoChildren{}{}) \"/\" \"{}\"\r\n",
                        if f.role.is_empty() { "" } else { " " },
                        f.role,
                        f.name
                    )
                    .bytes(),
                );
                if want_status {
                    let unseen = f.messages.iter().filter(|m| !m.has("\\Seen")).count();
                    out.extend(
                        format!(
                            "* STATUS \"{}\" (MESSAGES {} UNSEEN {unseen})\r\n",
                            f.name,
                            f.messages.len()
                        )
                        .bytes(),
                    );
                }
                if fault.is_some() {
                    break;
                }
            }
            match fault {
                None => out.extend(format!("{tag} OK list done\r\n").bytes()),
                Some(ListFault::Disconnect) => disconnect = true,
                Some(ListFault::Refuse) => out.extend(format!("{tag} NO list interrupted\r\n").bytes()),
                Some(ListFault::RejectStatus) => out.extend(format!("{tag} BAD status unavailable\r\n").bytes()),
            }
        } else if upper.starts_with("STATUS") {
            let name = unquote(rest[6..].split('(').next().unwrap_or(""));
            let mut s = state.lock().unwrap();
            s.status_calls += 1;
            match s.folders.iter().find(|f| f.name == name) {
                Some(f) => {
                    let unseen = f.messages.iter().filter(|m| !m.has("\\Seen")).count();
                    out.extend(
                        format!("* STATUS \"{name}\" (MESSAGES {} UNSEEN {unseen})\r\n{tag} OK status done\r\n", f.messages.len())
                            .bytes(),
                    );
                }
                None => out.extend(format!("{tag} NO no such folder\r\n").bytes()),
            }
        } else if upper.starts_with("UID SEARCH") && state.lock().unwrap().partial_search {
            let uid = state.lock().unwrap().folder(&selected).messages[0].uid;
            out.extend(format!("* SEARCH {uid}\r\n{tag} NO search incomplete\r\n").bytes());
        } else if upper.starts_with("UID SEARCH HEADER MESSAGE-ID") {
            let s = state.lock().unwrap();
            if s.refuse_message_id_search {
                out.extend(format!("{tag} NO search temporarily unavailable\r\n").bytes());
            } else {
                let wanted = rest[28..].trim().trim_matches('"').to_string();
                let needle = format!("Message-ID: {wanted}").to_lowercase();
                let uids: Vec<String> = s
                    .folder(&selected)
                    .messages
                    .iter()
                    .filter(|m| String::from_utf8_lossy(&m.raw).to_lowercase().contains(&needle))
                    .map(|m| m.uid.to_string())
                    .collect();
                out.extend(format!("* SEARCH {}\r\n{tag} OK search done\r\n", uids.join(" ")).bytes());
            }
        } else if upper.starts_with("UID SEARCH CHARSET") && state.lock().unwrap().refuse_charset_search {
            out.extend(format!("{tag} BAD [BADCHARSET] cannot search that text\r\n").bytes());
        } else if upper.starts_with("UID SEARCH") {
            let query = rest[10..].trim();
            let s = state.lock().unwrap();
            let uids: Vec<String> = s
                .folder(&selected)
                .messages
                .iter()
                .filter(|m| matches_imap_search(m, query))
                .map(|m| m.uid.to_string())
                .collect();
            out.extend(format!("* SEARCH {}\r\n{tag} OK search done\r\n", uids.join(" ")).bytes());
        } else if upper.starts_with("FETCH ") {
            // FETCH <sequence set> (UID): positions in the folder, not UIDs.
            let s = state.lock().unwrap();
            let set = rest.split(' ').nth(1).unwrap_or("");
            let msgs = &s.folder(&selected).messages;
            for (i, m) in msgs.iter().enumerate() {
                if in_set(set, i as u32 + 1, msgs.len() as u32) {
                    out.extend(format!("* {} FETCH (UID {})\r\n", i + 1, m.uid).bytes());
                }
            }
            out.extend(format!("{tag} OK fetch done\r\n").bytes());
        } else if upper.starts_with("CREATE") {
            let name = unquote(&rest[6..]);
            let mut s = state.lock().unwrap();
            if s.folders.iter().any(|f| f.name == name) {
                out.extend(format!("{tag} NO that folder exists\r\n").bytes());
            } else {
                s.folders.push(Folder { name: Box::leak(name.into_boxed_str()), role: "", messages: vec![] });
                out.extend(format!("{tag} OK created\r\n").bytes());
            }
        } else if upper.starts_with("SUBSCRIBE") {
            out.extend(format!("{tag} OK subscribed\r\n").bytes());
        } else if upper.starts_with("RENAME") {
            let names: Vec<String> = rest[6..].trim().split("\" \"").map(|p| p.trim_matches('"').to_string()).collect();
            let names: Vec<String> = if names.len() == 2 { names } else { rest[6..].split_whitespace().map(unquote).collect() };
            let mut s = state.lock().unwrap();
            match s.folders.iter_mut().find(|f| names.len() == 2 && f.name == names[0]) {
                Some(f) => {
                    f.name = Box::leak(names[1].clone().into_boxed_str());
                    out.extend(format!("{tag} OK renamed\r\n").bytes());
                }
                None => out.extend(format!("{tag} NO no such folder\r\n").bytes()),
            }
        } else if upper.starts_with("DELETE") {
            let name = unquote(&rest[6..]);
            let mut s = state.lock().unwrap();
            let before = s.folders.len();
            s.folders.retain(|f| f.name != name);
            if s.folders.len() < before {
                out.extend(format!("{tag} OK deleted\r\n").bytes());
            } else {
                out.extend(format!("{tag} NO no such folder\r\n").bytes());
            }
        } else if upper.starts_with("SELECT") {
            if state.lock().unwrap().stall {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
            let arg = rest[6..].trim();
            let arg = arg
                .strip_suffix("(CONDSTORE)")
                .or_else(|| arg.strip_suffix("(condstore)"))
                .unwrap_or(arg);
            selected = unquote(arg);
            let s = state.lock().unwrap();
            match s.folders.iter().find(|f| f.name == selected) {
                Some(f) => {
                    // A change counter, as CONDSTORE servers give: here a
                    // fingerprint of the folder, so any change shows.
                    let counter = if s.has_modseq {
                        use std::hash::{Hash, Hasher};
                        let mut h = std::collections::hash_map::DefaultHasher::new();
                        for m in &f.messages {
                            (m.uid, &m.flags).hash(&mut h);
                        }
                        format!("* OK [HIGHESTMODSEQ {}] ok\r\n", (h.finish() >> 2).max(1))
                    } else {
                        String::new()
                    };
                    out.extend(
                        format!(
                            "* {} EXISTS\r\n* 0 RECENT\r\n* FLAGS (\\Seen \\Flagged \\Deleted)\r\n\
                             * OK [UIDVALIDITY {}] ok\r\n* OK [UIDNEXT {}] ok\r\n{counter}\
                             {tag} OK [READ-WRITE] selected\r\n",
                            f.messages.len(),
                            s.uid_validity,
                            s.next_uid
                        )
                        .bytes(),
                    )
                }
                None => out.extend(format!("{tag} NO no such folder\r\n").bytes()),
            }
        } else if upper.starts_with("UID FETCH") {
            let mut s = state.lock().unwrap();
            s.uid_fetches += 1;
            let mut it = rest.splitn(4, ' ');
            let set = it.nth(2).unwrap_or("");
            let items = it.next().unwrap_or("").to_uppercase();
            let partial = selected == "INBOX"
                && s.partial_uid_fetch.is_some_and(|prefix| items.starts_with(prefix));
            if items.contains("CHANGEDSINCE") {
                s.changedsince_fetches += 1;
            }
            if items.contains("VANISHED") {
                s.qresync_fetches += 1;
            }
            if items.contains("BODYSTRUCTURE") {
                s.bodystructure_fetches += 1;
            }
            if items.contains("BODY.PEEK[]") {
                s.full_body_fetches += 1;
            }
            // Extract any numeric BODY.PEEK[<section>] requests, e.g. 1.1 or 2.
            let mut requested_sections: Vec<String> = Vec::new();
            let mut rem = items.as_str();
            while let Some(pos) = rem.find("BODY.PEEK[") {
                let after = &rem[pos + 10..];
                if let Some(end) = after.find(']') {
                    let sec = &after[..end];
                    if !sec.is_empty() && sec.chars().all(|c| c.is_ascii_digit() || c == '.') {
                        requested_sections.push(sec.to_string());
                    }
                    rem = &after[end + 1..];
                } else {
                    break;
                }
            }
            if !requested_sections.is_empty() {
                s.section_fetches += requested_sections.len() as u32;
            }
            if items.contains("VANISHED") && !s.vanished_uids.is_empty() {
                let vanished = s
                    .vanished_uids
                    .iter()
                    .map(|u| u.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                out.extend(format!("* VANISHED (EARLIER) {vanished}\r\n").bytes());
            }
            let custom_bs = s.custom_bodystructure.clone();
            let custom_secs = s.custom_sections.clone();
            let msgs = &s.folder(&selected).messages;
            let max = msgs.iter().map(|m| m.uid).max().unwrap_or(0);
            for (i, m) in msgs.iter().enumerate() {
                if !in_set(set, m.uid, max) {
                    continue;
                }
                out.extend(
                    format!("* {} FETCH (UID {} FLAGS ({})", i + 1, m.uid, m.flags.join(" ")).bytes(),
                );
                if items.contains("INTERNALDATE") {
                    out.extend(b" INTERNALDATE \"18-Dec-2026 09:42:00 +0000\"");
                }
                if items.contains("RFC822.SIZE") {
                    out.extend(format!(" RFC822.SIZE {}", m.raw.len()).bytes());
                }
                if items.contains("BODYSTRUCTURE") {
                    if let Some(bs) = custom_bs.get(&m.uid) {
                        out.extend(format!(" BODYSTRUCTURE {bs}").bytes());
                    }
                }
                if items.contains("BODY.PEEK[HEADER]") {
                    let end = m.raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                    out.extend(format!(" BODY[HEADER] {{{end}}}\r\n").bytes());
                    out.extend(&m.raw[..end]);
                }
                for sec in &requested_sections {
                    if let Some(data) = custom_secs.get(&(m.uid, sec.clone())) {
                        out.extend(format!(" BODY[{sec}] {{{}}}\r\n", data.len()).bytes());
                        out.extend(data);
                    }
                }
                if items.contains("BODY.PEEK[]") {
                    out.extend(format!(" BODY[] {{{}}}\r\n", m.raw.len()).bytes());
                    out.extend(&m.raw);
                }
                out.extend(b")\r\n");
                if partial {
                    break;
                }
            }
            let status = if partial { "NO incomplete fetch" } else { "OK fetch done" };
            out.extend(format!("{tag} {status}\r\n").bytes());
        } else if upper.starts_with("UID STORE") && state.lock().unwrap().refuse_uid_store {
            out.extend(format!("{tag} NO flags read-only\r\n").bytes());
        } else if upper.starts_with("UID STORE") {
            // UID STORE <set> +FLAGS.SILENT (\Flag)
            let mut it = rest.splitn(5, ' ');
            let set = it.nth(2).unwrap_or("").to_string();
            let op = it.next().unwrap_or("").to_string();
            let flag = it.next().unwrap_or("").trim_matches(|c| c == '(' || c == ')').to_string();
            let mut s = state.lock().unwrap();
            let msgs = &mut s.folder_mut(&selected).messages;
            let max = msgs.iter().map(|m| m.uid).max().unwrap_or(0);
            for m in msgs.iter_mut().filter(|m| in_set(&set, m.uid, max)) {
                m.flags.retain(|f| !f.eq_ignore_ascii_case(&flag));
                if op.starts_with('+') {
                    m.flags.push(flag.clone());
                }
            }
            out.extend(format!("{tag} OK store done\r\n").bytes());
        } else if upper.starts_with("UID MOVE") || upper.starts_with("UID COPY") {
            let is_move = upper.starts_with("UID MOVE");
            let mut it = rest.splitn(4, ' ');
            let set = it.nth(2).unwrap_or("").to_string();
            let dest = unquote(it.next().unwrap_or(""));
            let mut s = state.lock().unwrap();
            if is_move && !s.has_move {
                out.extend(format!("{tag} BAD unknown command\r\n").bytes());
            } else if !s.folders.iter().any(|f| f.name == dest) {
                out.extend(format!("{tag} NO [TRYCREATE] no such folder\r\n").bytes());
            } else {
                let max = s.folder(&selected).messages.iter().map(|m| m.uid).max().unwrap_or(0);
                let picked: Vec<Msg> = s
                    .folder(&selected)
                    .messages
                    .iter()
                    .filter(|m| in_set(&set, m.uid, max))
                    .cloned()
                    .collect();
                if is_move {
                    s.folder_mut(&selected).messages.retain(|m| !in_set(&set, m.uid, max));
                }
                for mut m in picked {
                    m.uid = s.next_uid;
                    s.next_uid += 1;
                    s.folder_mut(&dest).messages.push(m);
                }
                out.extend(format!("{tag} OK done\r\n").bytes());
            }
        } else if upper.starts_with("UID EXPUNGE") && state.lock().unwrap().refuse_uid_expunge {
            out.extend(format!("{tag} NO expunge refused\r\n").bytes());
        } else if upper.starts_with("UID EXPUNGE") || upper.starts_with("EXPUNGE") {
            let set = if upper.starts_with("UID") {
                Some(rest.splitn(3, ' ').nth(2).unwrap_or("").to_string())
            } else {
                None
            };
            let mut s = state.lock().unwrap();
            if set.is_some() && !s.has_uidplus {
                out.extend(format!("{tag} BAD unknown command\r\n").bytes());
            } else {
                let msgs = &mut s.folder_mut(&selected).messages;
                let max = msgs.iter().map(|m| m.uid).max().unwrap_or(0);
                let mut seq = 1;
                msgs.retain(|m| {
                    let go = m.has("\\Deleted") && set.as_ref().is_none_or(|st| in_set(st, m.uid, max));
                    if go {
                        out.extend(format!("* {seq} EXPUNGE\r\n").bytes());
                    } else {
                        seq += 1;
                    }
                    !go
                });
                out.extend(format!("{tag} OK expunge done\r\n").bytes());
            }
        } else if upper.starts_with("IDLE") {
            // Announce changes to the selected folder until the client says DONE.
            let snapshot = |state: &Arc<Mutex<Server>>, selected: &str| -> (usize, Vec<Vec<String>>) {
                let s = state.lock().unwrap();
                match s.folders.iter().find(|f| f.name == selected) {
                    Some(f) => (f.messages.len(), f.messages.iter().map(|m| m.flags.clone()).collect()),
                    None => (0, Vec::new()),
                }
            };
            let before = snapshot(&state, &selected);
            let _ = wr.write_all(b"+ idling\r\n").await;
            let _ = wr.flush().await;
            if let Some(ready) = state.lock().unwrap().idle_ready.take() {
                let _ = ready.send(());
            }
            let mut announced = false;
            loop {
                let mut done = String::new();
                tokio::select! {
                    r = rd.read_line(&mut done) => {
                        if matches!(r, Ok(0) | Err(_)) {
                            return;
                        }
                        break;
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(40)) => {
                        let now = snapshot(&state, &selected);
                        if !announced && now != before {
                            announced = true;
                            let _ = wr.write_all(format!("* {} EXISTS\r\n", now.0).as_bytes()).await;
                            let _ = wr.flush().await;
                        }
                    }
                }
            }
            out.extend(format!("{tag} OK idle done\r\n").bytes());
        } else if upper.starts_with("LOGOUT") {
            state.lock().unwrap().logouts += 1;
            out.extend(format!("* BYE bye\r\n{tag} OK done\r\n").bytes());
            let _ = wr.write_all(&out).await;
            let _ = wr.flush().await;
            return;
        } else {
            out.extend(format!("{tag} OK done\r\n").bytes());
        }
        if wr.write_all(&out).await.is_err() || wr.flush().await.is_err() || disconnect {
            return;
        }
    }
}

/// Starts the test IMAP server with three messages in the inbox.
pub async fn start() -> (u16, Arc<Mutex<Server>>) {
    let state = Arc::new(Mutex::new(Server {
        uid_validity: 7,
        has_move: true,
        has_uidplus: true,
        has_idle: true,
        idle_ready: None,
        stall: false,
        has_modseq: true,
        has_qresync: false,
        has_list_status: false,
        has_compress: false,
        vanished_uids: Vec::new(),
        uid_fetches: 0,
        logouts: 0,
        refuse_charset_search: false,
        refuse_compress: false,
        refuse_message_id_search: false,
        refuse_uid_store: false,
        refuse_uid_expunge: false,
        list_fault: None,
        partial_search: false,
        partial_uid_fetch: None,
        changedsince_fetches: 0,
        qresync_fetches: 0,
        status_calls: 0,
        list_status_calls: 0,
        compress_calls: 0,
        full_body_fetches: 0,
        bodystructure_fetches: 0,
        section_fetches: 0,
        custom_bodystructure: std::collections::HashMap::new(),
        custom_sections: std::collections::HashMap::new(),
        logins: 0,
        next_uid: 4,
        folders: vec![
            Folder {
                name: "INBOX",
                role: "",
                messages: vec![
                    message(1, "\\Seen", "Jonas Weber <jonas@example.test>", "Lunch next week?",
                        "Mon, 14 Dec 2026 16:10:00 -0600", "I am in town Wednesday through Friday."),
                    message(2, "", "Mateo Rivera <mateo@example.test>", "Re: Build fails on the new runner",
                        "Fri, 18 Dec 2026 08:15:00 -0600", "Found it. The cache key was stale."),
                    message(3, "\\Flagged", "Ingrid Solheim <ingrid@example.test>",
                        "=?UTF-8?Q?Cabin_weekend=2C_final_plan_=E2=9C=93?=",
                        "Fri, 18 Dec 2026 09:42:00 -0600", "The cabin is booked from Friday to Sunday."),
                ],
            },
            Folder { name: "Archive", role: "\\Archive", messages: vec![] },
            // No role reported: found by its common name, as on iCloud.
            Folder { name: "Deleted Messages", role: "", messages: vec![] },
            Folder { name: "Sent Messages", role: "\\Sent", messages: vec![] },
            Folder { name: "Drafts", role: "", messages: vec![] },
            Folder { name: "Projects", role: "", messages: vec![] },
        ],
    }));
    let listener = TcpListener::bind(("127.0.0.1", fixed_port("HATO_TEST_IMAP_PORT"))).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let st = state.clone();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else { return };
            tokio::spawn(imap_connection(sock, st.clone()));
        }
    });
    (port, state)
}

/// One message as the test SMTP server received it.
#[derive(Clone, Debug)]
pub struct Sent {
    pub from: String,
    pub recipients: Vec<String>,
    pub data: String,
    /// The sign-in method the client used, for example "PLAIN".
    pub auth: String,
}

/// A fixed port from the environment, for running the servers by hand; any
/// free port otherwise.
fn fixed_port(var: &str) -> u16 {
    std::env::var(var).ok().and_then(|p| p.parse().ok()).unwrap_or(0)
}

/// Starts the test SMTP server. It accepts any sign-in and records what it is given.
pub async fn start_smtp() -> (u16, Arc<Mutex<Vec<Sent>>>) {
    let sent: Arc<Mutex<Vec<Sent>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind(("127.0.0.1", fixed_port("HATO_TEST_SMTP_PORT"))).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let store = sent.clone();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else { return };
            let store = store.clone();
            tokio::spawn(async move {
                let (rd, mut wr) = sock.into_split();
                let mut lines = BufReader::new(rd).lines();
                let _ = wr.write_all(b"220 mock ESMTP\r\n").await;
                let cur_auth = String::new();
                let mut cur = Sent { from: String::new(), recipients: vec![], data: String::new(), auth: cur_auth.clone() };
                while let Ok(Some(line)) = lines.next_line().await {
                    let upper = line.to_uppercase();
                    let reply: &[u8] = if upper.starts_with("EHLO") {
                        b"250-mock\r\n250-AUTH PLAIN XOAUTH2\r\n250 8BITMIME\r\n"
                    } else if upper.starts_with("AUTH") {
                        cur.auth = line.split_whitespace().nth(1).unwrap_or("").to_string();
                        b"235 signed in\r\n"
                    } else if upper.starts_with("MAIL FROM") {
                        cur.from = line[10..].to_string();
                        b"250 ok\r\n"
                    } else if upper.starts_with("RCPT TO") {
                        cur.recipients.push(line[8..].to_string());
                        b"250 ok\r\n"
                    } else if upper.starts_with("DATA") {
                        let _ = wr.write_all(b"354 go ahead\r\n").await;
                        while let Ok(Some(l)) = lines.next_line().await {
                            if l == "." {
                                break;
                            }
                            cur.data.push_str(&l);
                            cur.data.push('\n');
                        }
                        store.lock().unwrap().push(cur.clone());
                        cur = Sent { from: String::new(), recipients: vec![], data: String::new(), auth: cur.auth.clone() };
                        b"250 queued\r\n"
                    } else if upper.starts_with("QUIT") {
                        let _ = wr.write_all(b"221 bye\r\n").await;
                        return;
                    } else {
                        b"250 ok\r\n"
                    };
                    if wr.write_all(reply).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (port, sent)
}
