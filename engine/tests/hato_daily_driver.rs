//! Hato daily-use regression checks for f3fb2c1 and f3dd339.
//! Place this file in engine/tests/ beside common/. Run from engine/ with
//! cargo test --locked --test hato_daily_driver -- --nocapture
//! Only loopback fixtures and in-memory stores are used. Each assertion describes
//! the desired outcome. The affected revisions fail the six negative cases.

mod common;

use common::{message, start, Msg, TEST_PASSWORD};
use hato_engine::{sync_inbox, Account, Action, Security, Store};

fn sync_test_account(store: &Store, imap: u16) -> Account {
    store
        .add_account("test", "127.0.0.1", imap, "you", Security::PlainLocalOnly)
        .unwrap()
}

#[tokio::test]
async fn undo_archive_preserves_deferred_attachment_metadata_and_cached_bytes() {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;

    let (imap, server) = start().await;
    let uid = 42u32;
    let pdf_payload = b"%PDF-1.7\nLarge attachment payload!\x00\x01\x02".to_vec();
    let pdf_b64 = STANDARD.encode(&pdf_payload).into_bytes();
    let png_payload = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4];
    let png_b64 = STANDARD.encode(&png_payload).into_bytes();

    // Build a >512 KB raw message so sync skips eager body download and
    // fetch_body_in triggers the BODYSTRUCTURE lazy path.
    let mut raw = b"From: Alice <alice@example.test>\r\n\
To: You <you@example.test>, Bob <bob@example.test>\r\n\
Subject: Huge Report\r\n\
Date: Mon, 21 Dec 2026 12:00:00 +0000\r\n\
Message-ID: <huge-42@example.test>\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n"
        .to_vec();
    raw.resize(600 * 1024, b'A');

    // RFC 3501 BODYSTRUCTURE:
    //  1   multipart/alternative
    //   1.1 text/plain (7bit)
    //   1.2 text/html (quoted-printable, references cid:logo@example.test)
    //  2   image/png (inline, Content-ID <logo@example.test>, base64)
    //  3   application/pdf (attachment, filename "huge.pdf", base64)
    let bs = r#"((("TEXT" "PLAIN" ("CHARSET" "UTF-8") NIL NIL "7BIT" 25 1)("TEXT" "HTML" ("CHARSET" "UTF-8") NIL NIL "QUOTED-PRINTABLE" 55 1) "ALTERNATIVE")("IMAGE" "PNG" ("NAME" "logo.png") "<logo@example.test>" NIL "BASE64" 12 NIL ("INLINE" ("FILENAME" "logo.png")))("APPLICATION" "PDF" ("NAME" "huge.pdf") NIL NIL "BASE64" 600000 NIL ("ATTACHMENT" ("FILENAME" "huge.pdf"))) "MIXED")"#;
    {
        let mut s = server.lock().unwrap();
        s.inbox().push(Msg {
            uid,
            flags: vec![],
            raw,
        });
        s.next_uid = uid + 1;
        s.custom_bodystructure.insert(uid, bs.to_string());
        s.custom_sections
            .insert((uid, "1.1".into()), b"Plain body from section 1.1".to_vec());
        s.custom_sections.insert(
            (uid, "1.2".into()),
            b"<p>Caf=C3=A9 <img src=\"cid:logo@example.test\"></p>".to_vec(),
        );
        s.custom_sections.insert((uid, "2".into()), png_b64.clone());
        s.custom_sections.insert((uid, "3".into()), pdf_b64);
    }

    let store = Store::open_in_memory().unwrap();
    let a = sync_test_account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    // Sync should NOT have eagerly downloaded the 600 KB body.
    let summary = store.message(&a, uid).unwrap().unwrap();
    assert!(!summary.has_body);

    {
        let mut s = server.lock().unwrap();
        s.full_body_fetches = 0;
        s.bodystructure_fetches = 0;
        s.section_fetches = 0;
    }

    // Opening the large message fetches BODYSTRUCTURE + text/HTML/inline parts only.
    let body = hato_engine::fetch_body_in(&store, &a, TEST_PASSWORD, "INBOX", uid)
        .await
        .unwrap();
    assert_eq!(body.text.trim(), "Plain body from section 1.1");
    let html = body.html.as_deref().unwrap();
    assert!(
        html.contains("Café"),
        "expected QP UTF-8 decoded HTML, got: {html}"
    );
    assert!(
        html.contains(&format!(
            "data:image/png;base64,{}",
            String::from_utf8_lossy(&png_b64)
        )),
        "expected inline cid image substituted, got: {html}"
    );
    // Reply-All headers remain intact in body.raw.
    let recips = hato_engine::recipients(&body.raw);
    assert!(recips.to.iter().any(|r| r == "bob@example.test"));

    {
        let s = server.lock().unwrap();
        assert_eq!(s.bodystructure_fetches, 1, "should inspect BODYSTRUCTURE");
        assert_eq!(
            s.full_body_fetches, 0,
            "must NOT download full BODY.PEEK[] for large email"
        );
    }

    // Deferred attachment metadata is saved and searchable via has:attachment.
    let parts = store.message_parts(&a, "INBOX", uid).unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].section, "3");
    assert_eq!(parts[0].name, "huge.pdf");
    assert_eq!(parts[0].mime, "application/pdf");
    assert!(store.message(&a, uid).unwrap().unwrap().has_attachments);
    let hits = store.search("has:attachment", 10).unwrap();
    assert!(hits.iter().any(|m| m.uid == uid));

    // Downloading the attachment on demand fetches ONLY section 3 and decodes base64.
    let sections_before = server.lock().unwrap().section_fetches;
    let downloaded = hato_engine::fetch_attachment_in(&store, &a, TEST_PASSWORD, "INBOX", uid, "3")
        .await
        .unwrap();
    assert_eq!(downloaded, pdf_payload);
    let sections_after_first = server.lock().unwrap().section_fetches;
    assert_eq!(sections_after_first, sections_before + 1);

    // Second request is served directly from local SQLite cache (no network fetch).
    let cached = hato_engine::fetch_attachment_in(&store, &a, TEST_PASSWORD, "INBOX", uid, "3")
        .await
        .unwrap();
    assert_eq!(cached, pdf_payload);
    assert_eq!(server.lock().unwrap().section_fetches, sections_after_first);
    // Reuse the lazy attachment fixture from audit_regressions.rs. Undo must
    // restore the attachment metadata and cached file as well as the text.
    let ticket = store.queue(&a, Action::Archive { uid }).unwrap();
    assert_eq!(store.undo(&[ticket]).unwrap(), 1);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    let msg = store.message(&a, uid).unwrap().unwrap();
    let count = store.message_parts(&a, "INBOX", uid).unwrap().len();
    let cached = store
        .cached_part_data(&a, "INBOX", uid, "3")
        .unwrap()
        .is_some();
    eprintln!(
        "post-undo + sync: has_body={} has_attachments={} parts={} has_cached_pdf={}",
        msg.has_body, msg.has_attachments, count, cached
    );
    assert_eq!(count, 1, "Undo should retain the deferred PDF metadata");
    assert_eq!(
        store
            .cached_part_data(&a, "INBOX", uid, "3")
            .unwrap()
            .as_deref(),
        Some(pdf_payload.as_slice()),
        "Undo should retain the cached PDF"
    );
}

#[tokio::test]
async fn body_fetch_rejects_a_reused_uid_after_mailbox_reset() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = sync_test_account(&store, imap);
    let date = "Fri, 18 Dec 2026 12:00:00 -0600";
    {
        let mut s = server.lock().unwrap();
        s.next_uid = 6;
        s.inbox().push(message(
            5,
            "",
            "Alice <alice@example.test>",
            "original",
            date,
            &"x".repeat(600 * 1024),
        ));
    }
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(store.body(&a, 5).unwrap().is_none());
    {
        let mut s = server.lock().unwrap();
        s.uid_validity = 8;
        s.inbox().retain(|m| m.uid != 5);
        s.inbox().push(message(
            5,
            "",
            "Bob <bob@example.test>",
            "replacement",
            date,
            "changed body",
        ));
    }
    // The cached header still points at Alice. The server now reuses its UID for Bob.
    let result = hato_engine::fetch_body_in(&store, &a, TEST_PASSWORD, "INBOX", 5).await;
    if let Ok(body) = &result {
        eprintln!(
            "post-reset subject={} body={}",
            store.message(&a, 5).unwrap().unwrap().subject,
            body.text
        );
    }
    assert!(
        result.is_err(),
        "Direct fetch must reject a UID from an earlier UIDVALIDITY epoch"
    );
    assert!(
        store.body(&a, 5).unwrap().is_none(),
        "The replacement body should not be associated with the old header"
    );
}

#[tokio::test]
async fn trashing_one_message_does_not_expunge_another_clients_pending_deletion() {
    for uidplus in [true, false] {
        let (imap, server) = start().await;
        let store = Store::open_in_memory().unwrap();
        let a = sync_test_account(&store, imap);
        {
            let mut s = server.lock().unwrap();
            s.has_move = false;
            s.has_uidplus = uidplus;
        }
        sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
        // A second client has marked UID 1 deleted, but has not expunged it yet.
        {
            let mut s = server.lock().unwrap();
            s.inbox()
                .iter_mut()
                .find(|m| m.uid == 1)
                .unwrap()
                .flags
                .push("\\Deleted".into());
        }
        store.queue(&a, Action::Delete { uid: 2 }).unwrap();
        sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
        let s = server.lock().unwrap();
        let left: Vec<u32> = s.folder("INBOX").messages.iter().map(|m| m.uid).collect();
        let trashed = s.folder("Deleted Messages").messages.len();
        eprintln!("UIDPLUS={uidplus} inbox={left:?} trash={trashed}");
        assert!(
            left.contains(&1),
            "A different client's pending deletion was expunged when UIDPLUS={uidplus}"
        );
        assert!(left.contains(&3), "Untouched mail should stay in the inbox");
        if uidplus {
            assert_eq!(left, vec![1, 3]);
            assert_eq!(trashed, 1);
        }
    }
}

fn test_letter(subject: &str) -> hato_engine::Outgoing {
    hato_engine::Outgoing {
        to: vec!["reader@example.test".to_owned()],
        subject: subject.to_owned(),
        body: "Synthetic local delivery check.".to_owned(),
        ..Default::default()
    }
}

#[tokio::test]
async fn stale_editor_must_not_requeue_a_message_already_sent() {
    use hato_engine::{flush_outbox, SmtpSecurity};
    let (imap, _server) = start().await;
    let (smtp, mailbox) = common::start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    sync_test_account(&store, imap);
    let a = store
        .set_smtp(
            "test",
            "127.0.0.1",
            smtp,
            SmtpSecurity::PlainLocalOnly,
            "you@example.test",
            "You",
        )
        .unwrap();
    let original = test_letter("Original");
    store
        .queue_outgoing_at("test", &original, 100, Some(101))
        .unwrap();
    // The editor holds a copy of the item. Background sync sends it while the
    // window is open, before the user finishes editing and chooses Update Outbox.
    let mut edit = store.outbox().unwrap().remove(0);
    let first = flush_outbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(first.sent, 1);
    assert!(store.outbox().unwrap().is_empty());
    edit.message.subject = "Revision".to_owned();
    let update = store.replace_outgoing(edit.id, &edit.account, &edit.message, 102);
    let due = store.due_outbox_count(102).unwrap();
    let next = flush_outbox(&store, &a, TEST_PASSWORD).await.unwrap();
    let mail = mailbox.lock().unwrap();
    let subjects: Vec<_> = mail
        .iter()
        .filter_map(|m| m.data.lines().find(|s| s.starts_with("Subject:")))
        .collect();
    eprintln!("Stale Outbox update {update:?}, newly due {due}, captured {subjects:?}");
    assert_eq!(
        mail.len(),
        1,
        "Updating an already-sent row caused another delivery"
    );
    assert_eq!(next.sent, 0);
    assert_eq!(due, 0);
}

#[tokio::test]
async fn invalid_recipient_must_not_stay_due_forever() {
    use hato_engine::{flush_outbox, SmtpSecurity};
    let (imap, _server) = start().await;
    let (smtp, _mailbox) = common::start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    sync_test_account(&store, imap);
    let a = store
        .set_smtp(
            "test",
            "127.0.0.1",
            smtp,
            SmtpSecurity::PlainLocalOnly,
            "you@example.test",
            "You",
        )
        .unwrap();
    let mut mail = test_letter("Invalid recipient");
    mail.to = vec!["not an address".to_owned()];
    store.queue_outgoing("test", &mail, 100).unwrap();
    let first = flush_outbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(first.refused, 1);
    assert!(store.outbox().unwrap()[0].error.is_some());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let due = store.due_outbox_count(now).unwrap();
    let second = flush_outbox(&store, &a, TEST_PASSWORD).await.unwrap();
    eprintln!("Invalid address, due {due}, first report {first:?}, second report {second:?}");
    assert_eq!(due, 0, "Invalid address should wait for a user correction");
    assert_eq!(
        second.refused, 0,
        "Background sync should skip permanently invalid messages"
    );
}

#[test]
fn editing_a_still_queued_message_preserves_the_scheduled_time() {
    let store = Store::open_in_memory().unwrap();
    sync_test_account(&store, 12345);
    let id = store
        .queue_outgoing_at("test", &test_letter("Original"), 100, Some(500))
        .unwrap();
    store
        .replace_outgoing(id, "test", &test_letter("Revision"), 110)
        .unwrap();
    let queue = store.outbox().unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].message.subject, "Revision");
    assert_eq!(queue[0].send_at, Some(500));
    assert_eq!(store.due_outbox_count(111).unwrap(), 0);
}

#[tokio::test]
async fn stale_editor_must_not_replace_an_unrelated_scheduled_message() {
    use hato_engine::{flush_outbox, SmtpSecurity};
    let (imap, _server) = start().await;
    let (smtp, mailbox) = common::start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    sync_test_account(&store, imap);
    let a = store
        .set_smtp(
            "test",
            "127.0.0.1",
            smtp,
            SmtpSecurity::PlainLocalOnly,
            "you@example.test",
            "You",
        )
        .unwrap();
    let original = test_letter("First");
    let first_id = store.queue_outgoing("test", &original, 100).unwrap();
    // Open message 1. While the editor stays open, the queue drains.
    assert_eq!(
        flush_outbox(&store, &a, TEST_PASSWORD).await.unwrap().sent,
        1
    );
    assert_eq!(mailbox.lock().unwrap().len(), 1);
    let mut other = test_letter("Unrelated scheduled mail");
    other.to = vec!["other@example.test".to_owned()];
    let scheduled = 4_102_444_800;
    let next_id = store
        .queue_outgoing_at("test", &other, 101, Some(scheduled))
        .unwrap();
    // Saving the old editor must not replace the newly queued message.
    let update = store.replace_outgoing(first_id, "test", &test_letter("Edited first"), 102);
    let queue = store.outbox().unwrap();
    let subjects: Vec<_> = queue
        .iter()
        .map(|item| item.message.subject.as_str())
        .collect();
    eprintln!("First id {first_id}, unrelated id {next_id}, stale update {update:?}, remaining {subjects:?}");
    assert!(
        queue
            .iter()
            .any(|item| item.message.subject == other.subject
                && item.message.to == other.to
                && item.send_at == Some(scheduled)),
        "Stale save erased an unrelated queued message"
    );
}
