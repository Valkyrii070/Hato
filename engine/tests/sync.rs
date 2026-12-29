//! End-to-end tests: the engine against a small IMAP server that runs inside
//! the test, on this computer only. No real account or password is involved.

use hato_engine::{fetch_body, sync_inbox, Error, Security, Store};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const TEST_PASSWORD: &str = "test-pass";

#[derive(Clone)]
struct Msg {
    uid: u32,
    flags: &'static str,
    raw: Vec<u8>,
}

struct Server {
    uid_validity: u32,
    messages: Vec<Msg>,
}

fn message(uid: u32, flags: &'static str, from: &str, subject: &str, date: &str, body: &str) -> Msg {
    let raw = format!(
        "From: {from}\r\nTo: You <you@example.test>\r\nSubject: {subject}\r\nDate: {date}\r\n\
         Message-ID: <{uid}@example.test>\r\nMIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n"
    );
    Msg { uid, flags, raw: raw.into_bytes() }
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

async fn serve(listener: TcpListener, state: Arc<Mutex<Server>>) {
    loop {
        let Ok((sock, _)) = listener.accept().await else { return };
        let state = state.clone();
        tokio::spawn(async move {
            let (rd, mut wr) = sock.into_split();
            let mut lines = BufReader::new(rd).lines();
            let _ = wr.write_all(b"* OK mock server ready\r\n").await;
            while let Ok(Some(line)) = lines.next_line().await {
                let mut parts = line.splitn(2, ' ');
                let tag = parts.next().unwrap_or("").to_string();
                let rest = parts.next().unwrap_or("").to_string();
                let upper = rest.to_uppercase();
                let mut out: Vec<u8> = Vec::new();
                if upper.starts_with("CAPABILITY") {
                    out.extend(format!("* CAPABILITY IMAP4rev1\r\n{tag} OK done\r\n").bytes());
                } else if upper.starts_with("LOGIN") {
                    if rest.contains(TEST_PASSWORD) {
                        out.extend(format!("{tag} OK signed in\r\n").bytes());
                    } else {
                        out.extend(format!("{tag} NO [AUTHENTICATIONFAILED] wrong password\r\n").bytes());
                    }
                } else if upper.starts_with("SELECT") {
                    let s = state.lock().unwrap();
                    let next = s.messages.iter().map(|m| m.uid).max().unwrap_or(0) + 1;
                    out.extend(
                        format!(
                            "* {} EXISTS\r\n* 0 RECENT\r\n* FLAGS (\\Seen \\Flagged \\Deleted)\r\n\
                             * OK [UIDVALIDITY {}] ok\r\n* OK [UIDNEXT {next}] ok\r\n\
                             {tag} OK [READ-WRITE] selected\r\n",
                            s.messages.len(),
                            s.uid_validity
                        )
                        .bytes(),
                    );
                } else if upper.starts_with("UID FETCH") {
                    let s = state.lock().unwrap();
                    let mut it = rest.splitn(4, ' ');
                    let set = it.nth(2).unwrap_or("");
                    let items = it.next().unwrap_or("").to_uppercase();
                    let max = s.messages.iter().map(|m| m.uid).max().unwrap_or(0);
                    for (i, m) in s.messages.iter().enumerate() {
                        if !in_set(set, m.uid, max) {
                            continue;
                        }
                        out.extend(format!("* {} FETCH (UID {} FLAGS ({})", i + 1, m.uid, m.flags).bytes());
                        if items.contains("INTERNALDATE") {
                            out.extend(b" INTERNALDATE \"18-Dec-2026 09:42:00 +0000\"");
                        }
                        if items.contains("RFC822.SIZE") {
                            out.extend(format!(" RFC822.SIZE {}", m.raw.len()).bytes());
                        }
                        if items.contains("BODY.PEEK[HEADER]") {
                            let end = m.raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                            out.extend(format!(" BODY[HEADER] {{{end}}}\r\n").bytes());
                            out.extend(&m.raw[..end]);
                        }
                        if items.contains("BODY.PEEK[]") {
                            out.extend(format!(" BODY[] {{{}}}\r\n", m.raw.len()).bytes());
                            out.extend(&m.raw);
                        }
                        out.extend(b")\r\n");
                    }
                    out.extend(format!("{tag} OK fetch done\r\n").bytes());
                } else if upper.starts_with("LOGOUT") {
                    out.extend(format!("* BYE bye\r\n{tag} OK done\r\n").bytes());
                    let _ = wr.write_all(&out).await;
                    return;
                } else {
                    out.extend(format!("{tag} OK done\r\n").bytes());
                }
                if wr.write_all(&out).await.is_err() {
                    return;
                }
            }
        });
    }
}

async fn start() -> (u16, Arc<Mutex<Server>>) {
    let state = Arc::new(Mutex::new(Server {
        uid_validity: 7,
        messages: vec![
            message(1, "\\Seen", "Jonas Weber <jonas@example.test>", "Lunch next week?",
                "Mon, 14 Dec 2026 16:10:00 -0600", "I am in town Wednesday through Friday."),
            message(2, "", "Mateo Rivera <mateo@example.test>", "Re: Build fails on the new runner",
                "Fri, 18 Dec 2026 08:15:00 -0600", "Found it. The cache key was stale."),
            message(3, "\\Flagged", "Ingrid Solheim <ingrid@example.test>",
                "=?UTF-8?Q?Cabin_weekend=2C_final_plan_=E2=9C=93?=",
                "Fri, 18 Dec 2026 09:42:00 -0600", "The cabin is booked from Friday to Sunday."),
        ],
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve(listener, state.clone()));
    (port, state)
}

#[tokio::test]
async fn first_sync_then_changes_then_offline_reading() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();

    // First sync copies the whole inbox.
    let r = sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.added, r.removed, r.flags_changed, r.total_on_server), (3, 0, 0, 3));
    let inbox = store.inbox(&account, 50).unwrap();
    assert_eq!(inbox.len(), 3);
    assert_eq!(inbox[0].uid, 3, "newest first");
    assert_eq!(inbox[0].subject, "Cabin weekend, final plan \u{2713}", "encoded subject is decoded");
    assert_eq!(inbox[0].from_name, "Ingrid Solheim");
    assert_eq!(inbox[0].from_addr, "ingrid@example.test");
    assert!(inbox[0].flagged && !inbox[0].seen);
    assert_eq!(store.unread_count(&account).unwrap(), 2);
    assert!(store.last_sync(&account).unwrap().is_some());

    // A second sync with nothing changed does nothing.
    let r = sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.added, r.removed, r.flags_changed), (0, 0, 0));

    // On the server: one message is read elsewhere, one deleted, one arrives.
    {
        let mut s = server.lock().unwrap();
        s.messages[1].flags = "\\Seen";
        s.messages.remove(0);
        s.messages.push(message(4, "", "City Library <library@example.test>",
            "Your hold is ready for pickup", "Fri, 18 Dec 2026 11:00:00 -0600", "It is at the front desk."));
    }
    let r = sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.added, r.removed, r.flags_changed, r.rebuilt), (1, 1, 1, false));
    let uids: Vec<u32> = store.inbox(&account, 50).unwrap().iter().map(|m| m.uid).collect();
    assert_eq!(uids, vec![4, 3, 2]);
    assert_eq!(store.unread_count(&account).unwrap(), 2);

    // A body is downloaded once, then readable with no connection.
    assert!(store.body(&account, 3).unwrap().is_none());
    let b = fetch_body(&store, &account, TEST_PASSWORD, 3).await.unwrap();
    assert!(b.text.contains("The cabin is booked"));
    let saved = store.body(&account, 3).unwrap().expect("saved for offline");
    assert!(saved.text.contains("The cabin is booked"));
    assert!(store.inbox(&account, 50).unwrap().iter().find(|m| m.uid == 3).unwrap().has_body);
}

#[tokio::test]
async fn mailbox_reset_rebuilds_the_local_copy() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    {
        let mut s = server.lock().unwrap();
        s.uid_validity = 8;
        s.messages.truncate(1);
    }
    let r = sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    assert!(r.rebuilt);
    assert_eq!(r.added, 1);
    assert_eq!(store.inbox(&account, 50).unwrap().len(), 1);
}

#[tokio::test]
async fn wrong_password_is_reported_as_a_sign_in_problem() {
    let (port, _server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    let err = sync_inbox(&store, &account, "not-the-password").await.unwrap_err();
    assert!(matches!(err, Error::SignIn(_)), "got {err:?}");
    assert!(store.inbox(&account, 50).unwrap().is_empty());
}

#[tokio::test]
async fn unencrypted_connections_to_other_machines_are_refused() {
    let store = Store::open_in_memory().unwrap();
    let err = store
        .add_account("bad", "imap.example.test", 143, "you", Security::PlainLocalOnly)
        .unwrap_err();
    assert!(err.to_string().contains("only allowed"));
}
