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
