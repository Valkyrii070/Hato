//! Tests of the smaller things a mail program is expected to get right.

mod common;

use common::{start, start_smtp, Msg, TEST_PASSWORD};
use hato_engine::{
    html_with_inline_images, send_message, sync_inbox, Account, Outgoing, Security, SmtpSecurity, Store,
};

async fn setup() -> (Store, Account, std::sync::Arc<std::sync::Mutex<common::Server>>, std::sync::Arc<std::sync::Mutex<Vec<common::Sent>>>) {
    let (imap, server) = start().await;
    let (smtp, sent) = start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    store.add_account("test", "127.0.0.1", imap, "you", Security::PlainLocalOnly).unwrap();
    let a = store
        .set_smtp("test", "127.0.0.1", smtp, SmtpSecurity::PlainLocalOnly, "you@example.test", "You")
        .unwrap();
    (store, a, server, sent)
}

#[tokio::test]
async fn bcc_recipients_get_the_message_without_being_named_in_it() {
    let (store, a, server, sent) = setup().await;
    let out = Outgoing {
        to: vec!["sam@example.test".into()],
        bcc: vec!["secret@example.test".into()],
        subject: "Hello".into(),
        body: "Hi".into(),
        ..Outgoing::default()
    };
    send_message(&a, TEST_PASSWORD, &out).await.unwrap();
    let got = sent.lock().unwrap()[0].clone();
    assert!(got.recipients.iter().any(|r| r.contains("secret@example.test")), "{:?}", got.recipients);
    assert!(!got.data.contains("secret@example.test"), "the others cannot see it");
    let copy = String::from_utf8_lossy(&server.lock().unwrap().folder("Sent Messages").messages[0].raw).to_string();
    assert!(copy.contains("sam@example.test"));
    // It survives a wait in the outbox.
    store.queue_outgoing("test", &out, 1).unwrap();
    assert_eq!(store.outbox().unwrap()[0].message.bcc, out.bcc);
}

#[tokio::test]
async fn replies_go_where_the_sender_asked_and_gmail_keeps_its_own_copies() {
    let (store, a, server, _sent) = setup().await;
    let list = "From: Ana <ana@example.test>\r\nReply-To: The List <list@lists.example>\r\nTo: you@example.test\r\nSubject: News\r\nDate: Sat, 19 Dec 2026 10:00:00 +0000\r\nMessage-ID: <n1@x>\r\n\r\nHello all\r\n";
    let same = list.replace("The List <list@lists.example>", "ana@example.test").replace("n1@x", "n2@x");
    {
        let mut s = server.lock().unwrap();
        s.inbox().push(Msg { uid: 10, flags: vec![], raw: list.as_bytes().to_vec() });
        s.inbox().push(Msg { uid: 11, flags: vec![], raw: same.into_bytes() });
        s.next_uid = 12;
    }
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    let reply = |uid: u32| {
        let m = store.message(&a, uid).unwrap().unwrap();
        Outgoing::reply_to(&m, "").in_conversation(&store.body(&a, uid).unwrap().unwrap().raw)
    };
    assert_eq!(reply(10).to, vec!["list@lists.example".to_string()]);
    assert_eq!(reply(11).to, vec!["ana@example.test".to_string()]);

    // Sent copies: made by default, but not for Gmail, and the choice can be set.
    assert!(a.save_sent);
    let gmail = store.add_account("g", "imap.gmail.com", 993, "me@gmail.com", Security::Tls).unwrap();
    assert!(!gmail.save_sent);
    store.set_save_sent("g", true).unwrap();
    assert!(store.account("g").unwrap().unwrap().save_sent);
    store.set_save_sent("test", false).unwrap();
    let quiet = store.account("test").unwrap().unwrap();
    let out = Outgoing { to: vec!["sam@example.test".into()], subject: "x".into(), ..Outgoing::default() };
    let report = send_message(&quiet, TEST_PASSWORD, &out).await.unwrap();
    assert_eq!(report.saved_copy, Ok(String::new()));
    assert!(server.lock().unwrap().folder("Sent Messages").messages.is_empty());
}

#[test]
fn pictures_inside_a_message_are_shown_without_fetching_anything() {
    let raw = "From: a@x\r\nSubject: s\r\nMIME-Version: 1.0\r\nContent-Type: multipart/related; boundary=\"r\"\r\n\r\n--r\r\nContent-Type: text/html\r\n\r\n<p>Logo: <img src=\"cid:logo@x\"> and <img src=\"cid:doc@x\"></p>\r\n--r\r\nContent-Type: image/png\r\nContent-ID: <logo@x>\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n--r\r\nContent-Type: text/html\r\nContent-ID: <doc@x>\r\n\r\n<script>x</script>\r\n--r--\r\n";
    let html = "<p>Logo: <img src=\"cid:logo@x\"> and <img src=\"cid:doc@x\"></p>";
    let shown = html_with_inline_images(raw.as_bytes(), html);
    assert!(shown.contains("src=\"data:image/png;base64,iVBORw0KGgo=\""), "{shown}");
    assert!(shown.contains("cid:doc@x"), "only pictures are put in place");
    assert_eq!(html_with_inline_images(b"not a message", html), html);
}

#[tokio::test]
async fn search_can_be_narrowed() {
    let (store, a, _server, _sent) = setup().await;
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    let uids = |q: &str| -> Vec<u32> {
        let mut v: Vec<u32> = store.search(q, 50).unwrap().into_iter().map(|m| m.uid).collect();
        v.sort();
        v
    };
    assert_eq!(uids("from:ingrid"), vec![3]);
    assert_eq!(uids("FROM:mateo@example"), vec![2]);
    assert_eq!(uids("subject:lunch"), vec![1]);
    assert_eq!(uids("is:flagged"), vec![3]);
    assert_eq!(uids("is:unread"), vec![2, 3]);
    assert_eq!(uids("is:read"), vec![1]);
    assert_eq!(uids("is:unread from:ingrid cabin"), vec![3]);
    assert!(uids("is:unread from:jonas").is_empty());
    assert_eq!(uids("to:you@example.test").len(), 3);
    // Something that only looks like a filter is searched as words.
    assert!(uids("cabin: plan").contains(&3));
}

#[tokio::test]
async fn formatted_mail_carries_plain_text_too() {
    let (store, a, _server, sent) = setup().await;
    let out = Outgoing {
        to: vec!["sam@example.test".into()],
        subject: "Styled".into(),
        body: "Very important".into(),
        html: Some("<p>Very <b>important</b></p>".into()),
        attachments: vec![hato_engine::Attachment { name: "a.txt".into(), mime: "text/plain".into(), data: b"file".to_vec() }],
        ..Outgoing::default()
    };
    send_message(&a, TEST_PASSWORD, &out).await.unwrap();
    let data = sent.lock().unwrap()[0].data.clone();
    assert!(data.contains("multipart/alternative") && data.contains("multipart/mixed"));
    assert!(data.contains("text/plain") && data.contains("text/html"));
    assert!(data.contains("<b>important</b>"));
    // Read back: both forms and the file are there.
    {
        let server = _server.lock().unwrap();
        let raw = &server.folder("Sent Messages").messages[0].raw;
        assert_eq!(hato_engine::attachments(raw).len(), 1);
    }
    // And it survives the outbox.
    store.queue_outgoing("test", &out, 1).unwrap();
    assert_eq!(store.outbox().unwrap()[0].message.html, out.html);
    // Without formatting it stays a plain message.
    let plain = Outgoing { html: Some("  ".into()), attachments: vec![], ..out };
    send_message(&a, TEST_PASSWORD, &plain).await.unwrap();
    assert!(!sent.lock().unwrap()[1].data.contains("text/html"));
}
