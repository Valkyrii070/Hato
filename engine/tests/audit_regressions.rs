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
        account: "test".into(),
        to: "sam@example.test".into(),
        cc: String::new(),
        bcc: String::new(),
        remote_id: None,
        origin_id: None,
        subject: "Draft".into(),
        body: "Hello".into(),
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


