//! Regression tests for audit fixes across store, IMAP, SMTP, and replies.

mod common;

use common::{message, start, start_smtp, Folder, Msg, TEST_PASSWORD};
use hato_engine::{
    create_folder, recipients, rename_folder, send_message, sync_inbox, Account, Action, Attachment,
    Draft, Outgoing, Role, Security, SmtpSecurity, Store,
};

fn account(store: &Store, imap: u16) -> Account {
    store
        .add_account("test", "127.0.0.1", imap, "you", Security::PlainLocalOnly)
        .unwrap()
}

#[tokio::test]
async fn batched_pending_actions_mark_seen_and_delete() {
    let (imap, server) = start().await;
    {
        let mut s = server.lock().unwrap();
        s.inbox().push(message(
            4,
            "",
            "Alice <alice@example.test>",
            "Fourth",
            "Sat, 19 Dec 2026 10:00:00 +0000",
            "body 4",
        ));
        s.inbox().push(message(
            5,
            "",
            "Bob <bob@example.test>",
            "Fifth",
            "Sat, 19 Dec 2026 10:01:00 +0000",
            "body 5",
        ));
        s.next_uid = 10;
    }
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    // Queue a mix of consecutive flag updates and deletes to exercise batching.
    for uid in [1, 2, 3] {
        store.queue(&a, Action::SetSeen { uid, seen: true }).unwrap();
    }
    for uid in [4, 5] {
        store.queue(&a, Action::Delete { uid }).unwrap();
    }

    let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!((report.actions_sent, report.actions_failed), (5, 0));

    let s = server.lock().unwrap();
    for uid in [1, 2, 3] {
        let m = s.folder("INBOX").messages.iter().find(|m| m.uid == uid).unwrap();
        assert!(m.has("\\Seen"), "uid {uid} should be marked seen");
    }
    assert_eq!(s.folder("INBOX").messages.len(), 3);
    assert_eq!(s.folder("Deleted Messages").messages.len(), 2);
}

#[tokio::test]
async fn remove_account_cleans_undo_stash_draft_gone_and_lightweight_counts() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    // Verify new lightweight queries match full inbox state.
    assert_eq!(store.flagged_total().unwrap(), 1);
    assert_eq!(store.flagged_inboxes(10).unwrap().len(), 1);
    assert_eq!(store.unread_inboxes(10).unwrap().len(), 2);
    let unread_by_acct = store.account_unread_counts().unwrap();
    assert_eq!(unread_by_acct.get("test"), Some(&2));

    // Create undo_stash and draft_gone rows for this account.
    store.queue(&a, Action::Delete { uid: 1 }).unwrap();
    let mut draft = Draft {
        id: 0,
        revision: 0,
        account: "test".into(),
        to: "sam@example.test".into(),
        cc: String::new(),
        bcc: String::new(),
        remote_id: None,
        origin_id: None,
        from_addr: None,
        subject: "Draft".into(),
        body: "Hello".into(),
        html: None,
        in_reply_to: None,
        references: vec![],
        updated: 0,
    };
    draft.id = store.save_draft(&draft, 1).unwrap();
    // Upload the draft to the server so it gets a remote_id, then mark it sent
    // (which queues its remote_id into draft_gone).
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    let server_drafts_before = server.lock().unwrap().folder("Drafts").messages.len();
    assert_eq!(server_drafts_before, 1);
    store.draft_sent(draft.id).unwrap();

    // Also queue a delete so undo_stash has an entry for this account.
    let undo_id = store.queue(&a, Action::Delete { uid: 2 }).unwrap();

    // Removing the account must purge undo_stash and draft_gone.
    store.remove_account("test").unwrap();
    assert_eq!(store.flagged_total().unwrap(), 0);
    assert!(store.account_unread_counts().unwrap().is_empty());
    assert_eq!(store.undo(&[undo_id]).unwrap(), 0);

    // Re-adding an account with the same name must not replay stale draft_gone deletes.
    let a2 = account(&store, imap);
    sync_inbox(&store, &a2, TEST_PASSWORD).await.unwrap();
    assert_eq!(
        server.lock().unwrap().folder("Drafts").messages.len(),
        1,
        "stale draft_gone from removed account must not delete drafts after re-adding"
    );
}

#[tokio::test]
async fn rename_folder_updates_pending_move_target() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    create_folder(&store, &a, TEST_PASSWORD, "Work").await.unwrap();
    store.queue_move(&a, "INBOX", 1, "Work").unwrap();

    // Renaming the folder while a Move targeting it is still queued should
    // rewrite pending.target so the subsequent sync moves into the new name.
    rename_folder(&store, &a, TEST_PASSWORD, "Work", "ClientWork").await.unwrap();

    let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!((report.actions_sent, report.actions_failed), (1, 0));
    assert_eq!(server.lock().unwrap().folder("ClientWork").messages.len(), 1);
}

#[test]
fn reply_all_in_conversation_deduplicates_reply_to() {
    let raw = b"From: Alice <alice@example.test>\r\n\
Reply-To: Bob <bob@example.test>\r\n\
To: You <you@example.test>, Bob <bob@example.test>\r\n\
Cc: Carol <carol@example.test>, BOB@example.test\r\n\
Subject: Sync\r\n\
Message-ID: <m1@example.test>\r\n\
\r\n\
Hello\r\n";

    let summary = hato_engine::MessageSummary {
        uid: 1,
        subject: "Sync".into(),
        from_name: "Alice".into(),
        from_addr: "alice@example.test".into(),
        to: "You <you@example.test>, Bob <bob@example.test>".into(),
        date: 0,
        seen: true,
        flagged: false,
        size: raw.len() as u32,
        has_body: true,
        message_id: Some("m1@example.test".into()),
        account: "test".into(),
        thread_key: "m1@example.test".into(),
        preview: String::new(),
        folder: "INBOX".into(),
        has_attachments: false,
    };

    let out = Outgoing::reply_all(&summary, &recipients(raw), "you@example.test", "Hi")
        .in_conversation(raw);

    assert_eq!(out.to, vec!["bob@example.test"]);
    assert_eq!(out.cc, vec!["carol@example.test"]);
}

#[tokio::test]
async fn bcc_only_message_can_be_sent() {
    let (imap, _server) = start().await;
    let (smtp, sent) = start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    account(&store, imap);
    let a = store
        .set_smtp("test", "127.0.0.1", smtp, SmtpSecurity::PlainLocalOnly, "you@example.test", "You")
        .unwrap();

    let out = Outgoing {
        bcc: vec!["secret@example.test".into()],
        subject: "Quiet update".into(),
        body: "FYI".into(),
        ..Outgoing::default()
    };

    send_message(&a, TEST_PASSWORD, &out).await.unwrap();
    let messages = sent.lock().unwrap();
    assert_eq!(messages.len(), 1);
    assert!(messages[0].recipients.iter().any(|r| r.contains("secret@example.test")));
}

#[tokio::test]
async fn list_folders_recognizes_gmail_all_mail_and_prefixed_names() {
    let (imap, server) = start().await;
    {
        let mut s = server.lock().unwrap();
        s.folders = vec![
            Folder {
                name: "INBOX",
                role: "",
                messages: vec![Msg {
                    uid: 1,
                    flags: vec![],
                    raw: b"From: a@b.test\r\nSubject: Hi\r\nMessage-ID: <1@b.test>\r\n\r\nhi\r\n".to_vec(),
                }],
            },
            Folder { name: "[Gmail]/All Mail", role: "\\All", messages: vec![] },
            Folder { name: "INBOX.Sent", role: "", messages: vec![] },
            Folder { name: "INBOX/Trash", role: "", messages: vec![] },
        ];
    }
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    let folders = store.folders(&a).unwrap();
    let role_of = |name: &str| folders.iter().find(|f| f.name == name).map(|f| f.role);
    assert_eq!(role_of("[Gmail]/All Mail"), Some(Role::Archive));
    assert_eq!(role_of("INBOX.Sent"), Some(Role::Sent));
    assert_eq!(role_of("INBOX/Trash"), Some(Role::Trash));
}

#[test]
fn outbox_replace_preserves_row_and_updates_attachments() {
    let store = Store::open_in_memory().unwrap();
    let _ = store.add_account("test", "127.0.0.1", 143, "you", Security::PlainLocalOnly).unwrap();

    let initial = Outgoing {
        to: vec!["sam@example.test".into()],
        subject: "Initial".into(),
        body: "First draft".into(),
        attachments: vec![Attachment {
            name: "a.txt".into(),
            mime: "text/plain".into(),
            data: b"alpha".to_vec(),
        }],
        ..Outgoing::default()
    };
    let id = store.queue_outgoing("test", &initial, 100).unwrap();
    assert_eq!(store.outbox_count().unwrap(), 1);

    let updated = Outgoing {
        to: vec!["sam@example.test".into()],
        subject: "Updated".into(),
        body: "Edited text".into(),
        attachments: vec![Attachment {
            name: "b.txt".into(),
            mime: "text/plain".into(),
            data: b"beta".to_vec(),
        }],
        ..Outgoing::default()
    };
    let returned_id = store.replace_outgoing(id, "test", &updated, 200).unwrap();
    assert_eq!(returned_id, id);
    assert_eq!(store.outbox_count().unwrap(), 1);

    let items = store.outbox().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, id);
    assert_eq!(items[0].message.subject, "Updated");
    assert_eq!(items[0].message.attachments.len(), 1);
    assert_eq!(items[0].message.attachments[0].name, "b.txt");
    assert_eq!(items[0].message.attachments[0].data, b"beta");
}

#[tokio::test]
async fn read_queries_do_not_create_phantom_mailboxes() {
    let (imap, _server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);

    assert!(store.folder_messages(&a, "DoesNotExist", 10).unwrap().is_empty());
    assert!(store.message_in(&a, "DoesNotExist", 1).unwrap().is_none());
    assert!(store.body_in(&a, "DoesNotExist", 1).unwrap().is_none());
    assert!(store.conversation_in(&a, "DoesNotExist", "t1").unwrap().is_empty());
    assert_eq!(store.unread_count(&a).unwrap(), 0);

    let names: Vec<String> = store.folders(&a).unwrap().into_iter().map(|f| f.name).collect();
    assert!(!names.contains(&"DoesNotExist".to_string()), "read queries created phantom folder: {names:?}");
}

#[tokio::test]
async fn sql_search_filters_like_escaping_and_fts_rowid_sync() {
    let (imap, server) = start().await;
    {
        let mut s = server.lock().unwrap();
        s.inbox().push(message(
            10,
            "",
            "Pat <pat@example.test>",
            "50% discount_code Übung",
            "Sat, 19 Dec 2026 12:00:00 +0000",
            "UniqueSearchToken here",
        ));
        s.next_uid = 20;
    }
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    // LIKE metacharacters (%) must match literally, not as wildcards.
    let pct = store.search("subject:50%", 20).unwrap();
    assert_eq!(pct.len(), 1);
    assert_eq!(pct[0].uid, 10);
    assert!(store.search("subject:99%", 20).unwrap().is_empty());

    // Unicode case-insensitive subject filter + FTS body match.
    let uni = store.search("subject:übung UniqueSearchToken", 20).unwrap();
    assert_eq!(uni.len(), 1);
    assert_eq!(uni[0].uid, 10);

    // Deleting the message must remove its FTS rowid entry cleanly.
    store.queue(&a, Action::Delete { uid: 10 }).unwrap();
    assert!(store.search("UniqueSearchToken", 20).unwrap().is_empty());
}

#[tokio::test]
async fn contacts_sent_boost_applies_when_searching_by_display_name() {
    let (imap, server) = start().await;
    {
        let mut s = server.lock().unwrap();
        s.inbox().clear();
        // Received 3 messages from Alex Zero, 1 from Alex One (email doesn't start with "alex").
        for uid in 1..=3 {
            s.inbox().push(message(
                uid,
                "\\Seen",
                "Alex Zero <zero@example.test>",
                "Update",
                "Sat, 19 Dec 2026 10:00:00 +0000",
                "hi",
            ));
        }
        s.inbox().push(message(
            4,
            "\\Seen",
            "Alex One <z9@example.test>",
            "Hello",
            "Sat, 19 Dec 2026 10:01:00 +0000",
            "hi",
        ));
        // Sent a message to z9@example.test (no display name in Sent recipients column).
        s.folder_mut("Sent Messages").messages.push(Msg {
            uid: 100,
            flags: vec!["\\Seen".into()],
            raw: b"From: You <you@example.test>\r\nTo: z9@example.test\r\nSubject: Re: Hello\r\nDate: Sat, 19 Dec 2026 10:05:00 +0000\r\nMessage-ID: <s100@example.test>\r\n\r\nThanks\r\n".to_vec(),
        });
        s.next_uid = 200;
    }
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    let found = store.contacts("Alex", 10).unwrap();
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].address, "z9@example.test", "Sent boost must apply when searching by display name");
    assert_eq!(found[0].name, "Alex One");
}

#[tokio::test]
async fn wait_for_change_until_cancels_promptly() {
    let (imap, _server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    let (tx, rx) = tokio::sync::watch::channel(false);

    let start_time = std::time::Instant::now();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let _ = tx.send(true);
    });
    let changed = hato_engine::wait_for_change_until(
        &a,
        TEST_PASSWORD,
        std::time::Duration::from_secs(60),
        rx,
    )
    .await
    .unwrap();
    canceller.await.unwrap();

    assert!(!changed);
    assert!(
        start_time.elapsed() < std::time::Duration::from_secs(3),
        "IDLE should cancel promptly, took {:?}",
        start_time.elapsed()
    );
}

#[tokio::test]
async fn condstore_changedsince_syncs_flag_updates_incrementally() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);

    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(server.lock().unwrap().changedsince_fetches, 0);
    assert!(!store.message(&a, 2).unwrap().unwrap().seen);

    // Flip a flag on the server without deleting any messages:
    // the next sync must take the CONDSTORE CHANGEDSINCE path.
    server
        .lock()
        .unwrap()
        .inbox()
        .iter_mut()
        .find(|m| m.uid == 2)
        .unwrap()
        .flags
        .push("\\Seen".into());

    let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(report.flags_changed, 1);
    assert_eq!(report.removed, 0);
    assert!(store.message(&a, 2).unwrap().unwrap().seen);
    assert!(
        server.lock().unwrap().changedsince_fetches >= 1,
        "expected CONDSTORE CHANGEDSINCE fetch to be used"
    );
}

#[tokio::test]
async fn has_attachments_flag_and_rich_search_filters() {
    let (imap, _server) = start().await;
    let (smtp, _sent) = start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    account(&store, imap);
    let a = store
        .set_smtp("test", "127.0.0.1", smtp, SmtpSecurity::PlainLocalOnly, "you@example.test", "You")
        .unwrap();

    let with_file = Outgoing {
        to: vec!["sam@example.test".into()],
        subject: "Quarterly Report".into(),
        body: "Attached.".into(),
        attachments: vec![Attachment {
            name: "q4.pdf".into(),
            mime: "application/pdf".into(),
            data: b"%PDF-1.4".to_vec(),
        }],
        ..Outgoing::default()
    };
    send_message(&a, TEST_PASSWORD, &with_file).await.unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    let found = store.search("has:attachment in:Sent account:test", 20).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].subject, "Quarterly Report");
    assert!(found[0].has_attachments);

    // Inbox messages without attachments must not match has:attachment.
    assert!(store.search("has:attachment in:INBOX", 20).unwrap().is_empty());
    assert!(store.search("account:other", 20).unwrap().is_empty());
}

#[tokio::test]
async fn server_search_finds_messages_beyond_local_window() {
    let (imap, server) = start().await;
    {
        let mut s = server.lock().unwrap();
        s.inbox().clear();
        // Put an older message at UID 1 and 1,100 newer messages above it so UID 1
        // falls outside the 1,000-message initial local sync window.
        s.inbox().push(message(
            1,
            "",
            "Pat <pat@example.test>",
            "Secret archive note",
            "Sat, 19 Dec 2026 08:00:00 +0000",
            "Old message outside local window",
        ));
        for uid in 2..=1100u32 {
            s.inbox().push(message(
                uid,
                "\\Seen",
                "Bot <bot@example.test>",
                &format!("Noise {uid}"),
                "Sat, 19 Dec 2026 09:00:00 +0000",
                "routine",
            ));
        }
        s.next_uid = 1200;
    }
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(store.message(&a, 1).unwrap().is_none(), "UID 1 must be outside local window");

    let remote = hato_engine::search_server(
        &store,
        &a,
        TEST_PASSWORD,
        "INBOX",
        "from:pat subject:secret is:unread",
        10,
    )
    .await
    .unwrap();
    assert_eq!(remote.len(), 1);
    assert_eq!(remote[0].uid, 1);
    assert_eq!(remote[0].subject, "Secret archive note");
    assert!(!remote[0].seen);
}

#[test]
fn security_starttls_round_trips_through_store() {
    let store = Store::open_in_memory().unwrap();
    let added = store
        .add_account("work", "imap.example.org", 143, "me@example.org", Security::StartTls)
        .unwrap();
    assert_eq!(added.security, Security::StartTls);
    assert_eq!(added.port, 143);
    let loaded = store.account("work").unwrap().unwrap();
    assert_eq!(loaded.security, Security::StartTls);
}

#[tokio::test]
async fn session_pool_reuses_connection_and_isolates_credentials() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);

    // 5 consecutive operations (check_sign_in -> sync_inbox -> fetch_body ->
    // set_seen -> search_server) should reuse the single warm pooled session.
    hato_engine::check_sign_in(&a, TEST_PASSWORD).await.unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    hato_engine::fetch_body(&store, &a, TEST_PASSWORD, 1).await.unwrap();
    hato_engine::set_seen(&store, &a, TEST_PASSWORD, 2, true).await.unwrap();
    let found = hato_engine::search_server(&store, &a, TEST_PASSWORD, "INBOX", "lunch", 10)
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(
        server.lock().unwrap().logins,
        1,
        "consecutive operations should reuse the warm pooled IMAP session"
    );

    // A wrong password must still be rejected even while a valid session is pooled.
    assert!(hato_engine::check_sign_in(&a, "wrong-password").await.is_err());

    // Evicting pooled sessions forces a fresh login on the next operation.
    hato_engine::close_pooled_sessions(&a);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(server.lock().unwrap().logins, 2);

    hato_engine::close_all_pooled_sessions();
}

#[tokio::test]
async fn draft_attachments_persist_locally_and_upload_to_server_drafts() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    let draft = hato_engine::Draft {
        account: a.name.clone(),
        to: "friend@example.test".into(),
        subject: "Draft with PDF".into(),
        body: "See attached file.".into(),
        ..Default::default()
    };
    let pdf_bytes = b"%PDF-1.7\nquarterly-report-binary-\x00\xfe\xff".to_vec();
    let files = vec![
        hato_engine::Attachment {
            name: "q4-report.pdf".into(),
            mime: "application/pdf".into(),
            data: pdf_bytes.clone(),
        },
        hato_engine::Attachment {
            name: "notes.txt".into(),
            mime: "text/plain".into(),
            data: b"Draft notes".to_vec(),
        },
    ];

    let draft_id = store
        .save_draft_with_attachments(&draft, &files, 1_700_000_000)
        .unwrap();
    let reloaded_files = store.draft_attachments(draft_id).unwrap();
    assert_eq!(reloaded_files.len(), 2);
    assert_eq!(reloaded_files[0].name, "q4-report.pdf");
    assert_eq!(reloaded_files[0].data, pdf_bytes);
    assert_eq!(reloaded_files[1].name, "notes.txt");

    // Sync uploads the draft as multipart/mixed to the server's Drafts folder.
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    let server_drafts = server.lock().unwrap().folder("Drafts").messages.clone();
    assert_eq!(server_drafts.len(), 1);
    let uploaded_raw = &server_drafts[0].raw;
    let uploaded_attachments = hato_engine::attachments(uploaded_raw);
    assert_eq!(uploaded_attachments.len(), 2);
    assert_eq!(uploaded_attachments[0].name, "q4-report.pdf");
    assert_eq!(
        hato_engine::attachment_data(uploaded_raw, uploaded_attachments[0].index).unwrap(),
        pdf_bytes
    );
    assert_eq!(uploaded_attachments[1].name, "notes.txt");
    assert_eq!(
        hato_engine::attachment_data(uploaded_raw, uploaded_attachments[1].index).unwrap(),
        b"Draft notes"
    );

    // Deleting the draft also removes its draft_file rows.
    store.delete_draft(draft_id).unwrap();
    assert!(store.draft_attachments(draft_id).unwrap().is_empty());
}

#[tokio::test]
async fn large_message_uses_bodystructure_and_lazy_attachment_fetch() {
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
        s.inbox().push(Msg { uid, flags: vec![], raw });
        s.next_uid = uid + 1;
        s.custom_bodystructure.insert(uid, bs.to_string());
        s.custom_sections.insert((uid, "1.1".into()), b"Plain body from section 1.1".to_vec());
        s.custom_sections.insert(
            (uid, "1.2".into()),
            b"<p>Caf=C3=A9 <img src=\"cid:logo@example.test\"></p>".to_vec(),
        );
        s.custom_sections.insert((uid, "2".into()), png_b64.clone());
        s.custom_sections.insert((uid, "3".into()), pdf_b64);
    }

    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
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
    assert!(html.contains("Café"), "expected QP UTF-8 decoded HTML, got: {html}");
    assert!(
        html.contains(&format!("data:image/png;base64,{}", String::from_utf8_lossy(&png_b64))),
        "expected inline cid image substituted, got: {html}"
    );
    // Reply-All headers remain intact in body.raw.
    let recips = hato_engine::recipients(&body.raw);
    assert!(recips.to.iter().any(|r| r == "bob@example.test"));

    {
        let s = server.lock().unwrap();
        assert_eq!(s.bodystructure_fetches, 1, "should inspect BODYSTRUCTURE");
        assert_eq!(s.full_body_fetches, 0, "must NOT download full BODY.PEEK[] for large email");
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
}

#[tokio::test]
async fn qresync_vanished_removes_expunged_messages_incrementally() {
    let (imap, server) = start().await;
    server.lock().unwrap().has_qresync = true;

    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(store.inbox(&a, 20).unwrap().len(), 3);

    // Simulate another device expunging UID 2 and flagging UID 1.
    {
        let mut s = server.lock().unwrap();
        s.inbox().retain(|m| m.uid != 2);
        s.inbox()[0].flags.push("\\Flagged".into());
        s.vanished_uids = vec![2];
        s.qresync_fetches = 0;
    }

    let report = hato_engine::sync_folder(&store, &a, TEST_PASSWORD, "INBOX")
        .await
        .unwrap();
    assert_eq!(report.removed, 1, "VANISHED should remove expunged UID 2");
    assert_eq!(report.flags_changed, 1, "CHANGEDSINCE should update UID 1 flag");
    assert!(
        server.lock().unwrap().qresync_fetches >= 1,
        "should use QRESYNC (CHANGEDSINCE ... VANISHED) instead of full scan"
    );

    let msgs = store.inbox(&a, 20).unwrap();
    let uids: Vec<u32> = msgs.iter().map(|m| m.uid).collect();
    assert!(!uids.contains(&2), "UID 2 should be gone locally");
    assert!(msgs.iter().find(|m| m.uid == 1).unwrap().flagged);
}

#[tokio::test]
async fn list_status_populates_unopened_folder_counts_in_one_round_trip() {
    let (imap, server) = start().await;
    {
        let mut s = server.lock().unwrap();
        s.has_list_status = true;
        s.folder_mut("Projects").messages.push(common::message(
            10,
            "",
            "Alice <alice@example.test>",
            "Project alpha",
            "Tue, 22 Dec 2026 10:00:00 +0000",
            "Unread project note 1",
        ));
        s.folder_mut("Projects").messages.push(common::message(
            11,
            "\\Seen",
            "Bob <bob@example.test>",
            "Project beta",
            "Tue, 22 Dec 2026 11:00:00 +0000",
            "Read project note 2",
        ));
    }

    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    {
        let s = server.lock().unwrap();
        assert_eq!(s.list_status_calls, 1, "should fetch folder counts via LIST-STATUS");
        assert_eq!(s.status_calls, 0, "should not issue separate per-folder STATUS commands");
    }

    let folders = store.folders(&a).unwrap();
    let projects = folders.iter().find(|f| f.name == "Projects").unwrap();
    assert_eq!(projects.total, 2);
    assert_eq!(projects.unread, 1);
}

#[tokio::test]
async fn compress_deflate_syncs_and_fetches_over_compressed_stream() {
    let (imap, server) = start().await;
    server.lock().unwrap().has_compress = true;

    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(report.added, 3);

    // Second operation reuses the same DEFLATE-compressed pooled session.
    let body = hato_engine::fetch_body(&store, &a, TEST_PASSWORD, 1).await.unwrap();
    assert!(body.text.contains("Wednesday through Friday"));

    let s = server.lock().unwrap();
    assert_eq!(s.compress_calls, 1, "should negotiate COMPRESS DEFLATE once on connect");
    assert_eq!(s.logins, 1, "should reuse compressed pooled session");
}

#[tokio::test]
async fn junk_action_moves_to_junk_and_supports_undo() {
    let (imap, server) = start().await;
    server.lock().unwrap().folders.push(common::Folder {
        name: "Junk",
        role: "\\Junk",
        messages: vec![],
    });

    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(store.inbox(&a, 20).unwrap().len(), 3);

    // Queue Action::Junk offline, then verify Undo restores the message locally.
    let ticket = store.queue(&a, Action::Junk { uid: 2 }).unwrap();
    assert_eq!(store.inbox(&a, 20).unwrap().len(), 2);
    assert_eq!(store.undo(&[ticket]).unwrap(), 1);
    assert_eq!(store.inbox(&a, 20).unwrap().len(), 3);

    // Re-queue Action::Junk and sync: server moves UID 2 into Junk.
    store.queue(&a, Action::Junk { uid: 2 }).unwrap();
    let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(report.actions_sent, 1);
    assert_eq!(report.actions_failed, 0);
    assert_eq!(server.lock().unwrap().folder("Junk").messages.len(), 1);
    assert!(!server.lock().unwrap().folder("INBOX").messages.iter().any(|m| m.uid == 2));

    // Direct online hato_engine::junk moves UID 3 to Junk immediately.
    let dest = hato_engine::junk(&store, &a, TEST_PASSWORD, 3).await.unwrap();
    assert_eq!(dest, "Junk");
    assert_eq!(server.lock().unwrap().folder("Junk").messages.len(), 2);
}





#[tokio::test]
async fn sessions_let_go_from_the_pool_sign_out() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    hato_engine::sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    // The session is kept warm, so nothing has signed out yet.
    assert_eq!(server.lock().unwrap().logouts, 0);
    hato_engine::close_pooled_sessions(&a);
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(server.lock().unwrap().logouts, 1, "the server is told, not left to time the connection out");
}

#[tokio::test]
async fn a_server_that_cannot_search_non_ascii_text_says_so_plainly() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    hato_engine::sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    server.lock().unwrap().refuse_charset_search = true;
    let err = hato_engine::search_server(&store, &a, TEST_PASSWORD, "INBOX", "Grüße", 10).await.unwrap_err();
    assert!(err.to_string().contains("accented or non-English"), "{err}");
    // Plain text is unaffected.
    hato_engine::search_server(&store, &a, TEST_PASSWORD, "INBOX", "cabin", 10).await.unwrap();
}

#[tokio::test]
async fn compress_refusal_falls_back_cleanly_without_compression() {
    let (imap, server) = start().await;
    {
        let mut s = server.lock().unwrap();
        s.has_compress = true;
        s.refuse_compress = true;
    }

    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(report.added, 3);

    // The fallback uncompressed session is pooled and reused.
    let body = hato_engine::fetch_body(&store, &a, TEST_PASSWORD, 1).await.unwrap();
    assert!(body.text.contains("Wednesday through Friday"));

    let s = server.lock().unwrap();
    assert_eq!(s.compress_calls, 0, "compression was refused");
    assert_eq!(s.logins, 2, "first login tried compression, second fell back uncompressed and stayed pooled");
}

#[tokio::test]
async fn refused_draft_cleanup_search_keeps_stale_copy_for_retry() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    // Save a draft and upload it to the server's Drafts folder.
    let draft = hato_engine::Draft {
        account: a.name.clone(),
        to: "friend@example.test".into(),
        subject: "Temporary draft".into(),
        body: "Will be deleted.".into(),
        ..Default::default()
    };
    let id = store.save_draft(&draft, 1_700_000_000).unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(server.lock().unwrap().folder("Drafts").messages.len(), 1);

    // Delete locally, then simulate a server refusing UID SEARCH HEADER Message-ID.
    store.delete_draft(id).unwrap();
    server.lock().unwrap().refuse_message_id_search = true;
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    // Stale copy is still on the server because the search was refused.
    assert_eq!(server.lock().unwrap().folder("Drafts").messages.len(), 1);

    // Once the server accepts searches again, the queued cleanup retries and removes it.
    server.lock().unwrap().refuse_message_id_search = false;
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(
        server.lock().unwrap().folder("Drafts").messages.is_empty(),
        "draft_gone must stay queued after a refused search so the next sync cleans up the stale copy"
    );
}

#[tokio::test]
async fn html_draft_persists_and_syncs_as_multipart_alternative() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    let html = "<!doctype html><html><body><div><b>Important</b> <i>update</i></div></body></html>";
    let draft = hato_engine::Draft {
        account: a.name.clone(),
        to: "bob@example.test".into(),
        subject: "Formatted draft".into(),
        body: "Important update".into(),
        html: Some(html.into()),
        ..Default::default()
    };
    let id = store.save_draft(&draft, 1_700_000_100).unwrap();

    // 1. HTML survives local SQLite round-trip.
    let loaded = store.drafts().unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].id, id);
    assert_eq!(loaded[0].html.as_deref(), Some(html));

    // 2. HTML syncs to the IMAP Drafts folder as multipart/alternative and
    //    survives syncing back into another client + draft_from_message.
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    let raw = server.lock().unwrap().folder("Drafts").messages[0].raw.clone();
    let raw_str = String::from_utf8_lossy(&raw);
    assert!(raw_str.contains("Content-Type: multipart/alternative;"), "{raw_str}");

    let store2 = Store::open_in_memory().unwrap();
    let a2 = account(&store2, imap);
    sync_inbox(&store2, &a2, TEST_PASSWORD).await.unwrap();
    hato_engine::sync_folder(&store2, &a2, TEST_PASSWORD, "Drafts").await.unwrap();
    let remote = store2.server_drafts(&a2).unwrap();
    assert_eq!(remote.len(), 1);
    let body = store2.body_of(&remote[0]).unwrap().expect("draft body downloaded");
    let reopened = hato_engine::draft_from_message(&remote[0], &body);
    assert_eq!(reopened.body.trim(), "Important update");
    assert_eq!(reopened.html.as_deref().map(str::trim), Some(html));
}

#[tokio::test]
async fn calendar_rsvp_sends_itip_reply_as_multipart_alternative() {
    let (imap, _server) = start().await;
    let (smtp, sent) = start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    account(&store, imap);
    let a = store
        .set_smtp("test", "127.0.0.1", smtp, SmtpSecurity::PlainLocalOnly, "you@icloud.com", "Alex")
        .unwrap();

    let invite = hato_engine::parse_ics(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\n\
         BEGIN:VEVENT\r\nUID:evt-99@example.test\r\nDTSTART:20261223T123000Z\r\nDTEND:20261223T133000Z\r\n\
         SUMMARY:Lunch with Jonas\r\nLOCATION:Café Nord\r\n\
         ORGANIZER;CN=\"Jonas Weber\":mailto:jonas@example.test\r\n\
         END:VEVENT\r\nEND:VCALENDAR\r\n",
        None,
    )
    .expect("invite parses");

    let summary = hato_engine::MessageSummary {
        uid: 1,
        subject: "Lunch next week?".into(),
        from_name: "Jonas Weber".into(),
        from_addr: "jonas@example.test".into(),
        to: "you@icloud.com".into(),
        date: 1_798_000_000,
        seen: true,
        flagged: false,
        size: 100,
        has_body: true,
        message_id: Some("invite-1@example.test".into()),
        account: "test".into(),
        thread_key: "invite-1@example.test".into(),
        preview: String::new(),
        folder: "INBOX".into(),
        has_attachments: true,
    };

    let out = Outgoing::calendar_reply(
        &summary,
        &invite,
        "you@icloud.com",
        "Alex",
        hato_engine::RsvpStatus::Accepted,
        1_798_720_000,
    );
    send_message(&a, TEST_PASSWORD, &out).await.unwrap();

    let messages = sent.lock().unwrap();
    assert_eq!(messages.len(), 1);
    assert!(messages[0].recipients.iter().any(|r| r.contains("jonas@example.test")));
    let raw_str = &messages[0].data;
    assert!(raw_str.contains("Content-Type: multipart/alternative;"), "{raw_str}");
    assert!(raw_str.to_ascii_lowercase().contains("text/calendar"), "{raw_str}");
    let roundtrip = hato_engine::calendar_invite(raw_str.as_bytes()).expect("sent reply parses back");
    assert_eq!(roundtrip.method, hato_engine::CalendarMethod::Reply);
    assert_eq!(roundtrip.uid, "evt-99@example.test");
    assert_eq!(roundtrip.attendee_status.as_deref(), Some("ACCEPTED"));
}

#[tokio::test]
async fn vip_senders_and_today_smart_mailbox_queries() {
    let (imap, _server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    let all = store.all_inboxes(20).unwrap();
    assert!(!all.is_empty());
    let sender = all[0].from_addr.clone();
    let sender_upper = sender.to_ascii_uppercase();

    // Initially no VIPs.
    assert!(store.vips().unwrap().is_empty());
    assert!(!store.is_vip(&sender).unwrap());
    assert_eq!(store.vip_unread_total().unwrap(), 0);
    assert!(store.vip_inboxes(20).unwrap().is_empty());

    // Pin the sender (case-insensitive check) and verify VIP mailbox & unread counts.
    store.add_vip(&sender_upper, &all[0].from_name).unwrap();
    assert!(store.is_vip(&sender).unwrap());
    assert_eq!(store.vips().unwrap().len(), 1);
    let vip_msgs = store.vip_inboxes(20).unwrap();
    assert!(!vip_msgs.is_empty());
    assert!(vip_msgs.iter().all(|m| m.from_addr.eq_ignore_ascii_case(&sender)));
    assert_eq!(store.vip_unread_total().unwrap(), vip_msgs.iter().filter(|m| !m.seen).count() as u32);

    // Today query filters by unix timestamp cutoff.
    let newest = all.iter().map(|m| m.date).max().unwrap();
    let today_msgs = store.today_inboxes(newest, 20).unwrap();
    assert!(!today_msgs.is_empty());
    assert!(today_msgs.iter().all(|m| m.date >= newest));
    assert_eq!(
        store.today_unread_total(newest).unwrap(),
        today_msgs.iter().filter(|m| !m.seen).count() as u32
    );
    assert!(store.today_inboxes(newest + 1, 20).unwrap().is_empty());

    // Removing VIP clears membership cleanly.
    store.remove_vip(&sender).unwrap();
    assert!(!store.is_vip(&sender).unwrap());
    assert!(store.vip_inboxes(20).unwrap().is_empty());
}

#[tokio::test]
async fn send_later_waits_until_scheduled_time_and_remind_me_triggers_once() {
    let (imap, _server) = start().await;
    let (smtp, sent) = start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    account(&store, imap);
    let a = store
        .set_smtp("test", "127.0.0.1", smtp, SmtpSecurity::PlainLocalOnly, "you@icloud.com", "Alex")
        .unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    // 1. Send Later: future-scheduled outbox message stays queued on flush_outbox,
    //    while a due scheduled message sends immediately.
    let future = Outgoing {
        to: vec!["sam@example.test".into()],
        subject: "Tomorrow morning".into(),
        body: "Scheduled for later".into(),
        ..Outgoing::default()
    };
    let past = Outgoing {
        to: vec!["sam@example.test".into()],
        subject: "Due now".into(),
        body: "Ready to go".into(),
        ..Outgoing::default()
    };
    let future_at = i64::MAX / 2;
    let future_id = store.queue_outgoing_at("test", &future, 100, Some(future_at)).unwrap();
    let _past_id = store.queue_outgoing_at("test", &past, 100, Some(100)).unwrap();

    assert_eq!(store.outbox_count().unwrap(), 2);
    assert_eq!(store.due_outbox_count(200).unwrap(), 1);

    let report = hato_engine::flush_outbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!((report.sent, report.waiting, report.refused), (1, 1, 0));
    assert_eq!(sent.lock().unwrap().len(), 1);
    let remaining = store.outbox().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, future_id);
    assert_eq!(remaining[0].send_at, Some(future_at));

    // 2. Remind Me: set, query, take_due_reminders triggers once, clear removes it.
    let msgs = store.all_inboxes(10).unwrap();
    let m = &msgs[0];
    store.set_reminder(&m.account, &m.folder, m.uid, 500).unwrap();
    assert_eq!(store.reminder_for(&m.account, &m.folder, m.uid).unwrap(), Some(500));
    assert_eq!(store.reminder_total().unwrap(), 1);
    assert_eq!(store.reminded_messages(10).unwrap().len(), 1);

    assert!(store.take_due_reminders(499).unwrap().is_empty());
    let due = store.take_due_reminders(500).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].uid, m.uid);
    // Second poll must not double-notify.
    assert!(store.take_due_reminders(600).unwrap().is_empty());

    store.clear_reminder(&m.account, &m.folder, m.uid).unwrap();
    assert_eq!(store.reminder_total().unwrap(), 0);
}

#[test]
fn goa_auth_modes_round_trip_without_conflating_oauth_and_password_based() {
    let store = Store::open_in_memory().unwrap();
    let manual = store
        .add_account("Manual", "imap.mail.me.com", 993, "alex@icloud.com", Security::Tls)
        .unwrap();
    assert!(!manual.oauth && !manual.goa);

    let goa_pw = store.set_goa_password("Manual", true).unwrap();
    assert!(!goa_pw.oauth && goa_pw.goa);

    let goa_oauth = store.set_oauth("Manual", true).unwrap();
    assert!(goa_oauth.oauth && goa_oauth.goa);

    let back_to_manual = store.set_oauth("Manual", false).unwrap();
    assert!(!back_to_manual.oauth && !back_to_manual.goa);
}

#[tokio::test]
async fn alias_and_reply_to_send_and_outbox_round_trip() {
    let (imap, _server) = start().await;
    let (smtp, sent) = start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    account(&store, imap);
    let a = store
        .set_smtp("test", "127.0.0.1", smtp, SmtpSecurity::PlainLocalOnly, "primary@icloud.com", "Alex")
        .unwrap();

    store
        .add_alias("test", "shop-alias@icloud.com", "Alex Shop", "replies@example.test")
        .unwrap();
    let aliases = store.aliases("test").unwrap();
    assert_eq!(aliases.len(), 1);
    assert_eq!(aliases[0].address, "shop-alias@icloud.com");
    assert_eq!(aliases[0].reply_to, "replies@example.test");

    let out = Outgoing {
        to: vec!["sam@example.test".into()],
        subject: "Alias test".into(),
        body: "Sent from alias".into(),
        from_addr: Some("shop-alias@icloud.com".into()),
        from_name: Some("Alex Shop".into()),
        reply_to: Some("replies@example.test".into()),
        ..Outgoing::default()
    };
    store.queue_outgoing("test", &out, 100).unwrap();
    let queued = store.outbox().unwrap();
    assert_eq!(queued[0].message.from_addr.as_deref(), Some("shop-alias@icloud.com"));
    assert_eq!(queued[0].message.reply_to.as_deref(), Some("replies@example.test"));

    let report = hato_engine::flush_outbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(report.sent, 1);
    let delivered = sent.lock().unwrap();
    assert_eq!(delivered.len(), 1);
    let raw = &delivered[0].data;
    assert!(raw.contains("From: \"Alex Shop\" <shop-alias@icloud.com>"), "{raw}");
    assert!(raw.contains("Reply-To: replies@example.test"), "{raw}");

    store.remove_alias("test", "shop-alias@icloud.com").unwrap();
    assert!(store.aliases("test").unwrap().is_empty());
}

#[test]
fn trusted_image_senders_round_trip_case_insensitively() {
    let store = Store::open_in_memory().unwrap();
    assert!(!store.sender_images_trusted("News@Example.Test").unwrap());
    store.trust_sender_images("News@Example.Test").unwrap();
    assert!(store.sender_images_trusted("news@example.test").unwrap());
    assert_eq!(store.trusted_image_senders().unwrap(), vec!["news@example.test"]);
    store.untrust_sender_images("NEWS@EXAMPLE.TEST").unwrap();
    assert!(!store.sender_images_trusted("news@example.test").unwrap());
    assert!(store.trusted_image_senders().unwrap().is_empty());
}




