//! Mailbox generations and targeted deletion on local IMAP fixtures.
mod common;

use common::{message, start, TEST_PASSWORD};
use hato_engine::{
    archive, fetch_attachment_in, search_server, set_seen, sync_folder, sync_inbox, Account,
    Action, Draft, Security, Store,
};

fn account(store: &Store, port: u16) -> Account {
    store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap()
}

#[tokio::test]
async fn unsupported_queued_move_is_undone_once_and_never_copied() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, port);
    {
        let mut s = server.lock().unwrap();
        s.has_move = false;
        s.has_uidplus = false;
    }
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    for uid in [1, 2] {
        store.queue(&a, Action::Archive { uid }).unwrap();
    }
    let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!((report.actions_sent, report.actions_failed), (0, 2));
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains("MOVE and UIDPLUS")));
    assert_eq!(store.inbox(&a, 20).unwrap().len(), 3);
    assert_eq!(store.pending_count(&a).unwrap(), 0);
    let next = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!((next.actions_sent, next.actions_failed), (0, 0));
    let s = server.lock().unwrap();
    assert!(s.folder("Archive").messages.is_empty());
    assert!(s
        .folder("INBOX")
        .messages
        .iter()
        .all(|m| !m.has("\\Deleted")));
}

#[tokio::test]
async fn move_without_uidplus_still_works_but_permanent_deletion_is_refused() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, port);
    let trash = "Deleted Messages";
    server.lock().unwrap().has_uidplus = false;
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    store.queue(&a, Action::Delete { uid: 2 }).unwrap();
    let moved = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(moved.actions_sent, 1);
    sync_folder(&store, &a, TEST_PASSWORD, trash).await.unwrap();
    let uid = store.folder_messages(&a, trash, 10).unwrap()[0].uid;
    store.queue_in(&a, trash, Action::Delete { uid }).unwrap();
    let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(report.actions_failed, 1);
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains(trash) && w.contains("UIDPLUS")));
    assert_eq!(store.pending_count(&a).unwrap(), 0);
    assert!(store.message_in(&a, trash, uid).unwrap().is_some());
    let s = server.lock().unwrap();
    let items = &s.folder(trash).messages;
    assert_eq!(items.len(), 1);
    assert!(!items[0].has("\\Deleted"));
}

#[tokio::test]
async fn draft_cleanup_waits_for_uidplus_without_blocking_uploads() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, port);
    let mut draft = Draft {
        account: "test".into(),
        subject: "old".into(),
        ..Draft::default()
    };
    draft.id = store.save_draft(&draft, 100).unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    {
        let mut s = server.lock().unwrap();
        s.has_uidplus = false;
        s.folder_mut("Drafts").messages.push(message(
            55,
            "\\Deleted",
            "You <you@example.test>",
            "elsewhere",
            "Mon, 14 Dec 2026 16:10:00 -0600",
            "pending deletion",
        ));
    }
    draft.subject = "new".into();
    store.save_draft(&draft, 200).unwrap();
    let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains("Drafts") && w.contains("UIDPLUS")));
    {
        let mut s = server.lock().unwrap();
        let drafts = &s.folder("Drafts").messages;
        assert_eq!(drafts.len(), 3);
        assert!(drafts
            .iter()
            .filter(|m| m.uid != 55)
            .all(|m| !m.has("\\Deleted")));
        s.has_uidplus = true;
    }
    let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let s = server.lock().unwrap();
    let drafts = &s.folder("Drafts").messages;
    assert_eq!(drafts.len(), 2);
    assert!(drafts.iter().any(|m| m.uid == 55));
    assert!(drafts
        .iter()
        .any(|m| String::from_utf8_lossy(&m.raw).contains("Subject: new")));
}

#[tokio::test]
async fn stale_uids_cannot_be_mutated_or_used_to_read_a_new_generation() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, port);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    {
        let mut s = server.lock().unwrap();
        s.uid_validity += 1;
        s.custom_sections
            .insert((2, "2".into()), b"replacement attachment".to_vec());
    }
    assert!(
        fetch_attachment_in(&store, &a, TEST_PASSWORD, "INBOX", 2, "2")
            .await
            .is_err()
    );
    assert!(
        search_server(&store, &a, TEST_PASSWORD, "INBOX", "build", 5)
            .await
            .is_err()
    );
    assert!(set_seen(&store, &a, TEST_PASSWORD, 2, true).await.is_err());
    assert!(archive(&store, &a, TEST_PASSWORD, 2).await.is_err());
    {
        let s = server.lock().unwrap();
        assert_eq!(s.section_fetches, 0);
        assert_eq!(s.folder("INBOX").messages.len(), 3);
        assert!(!s.folder("INBOX").messages[1].has("\\Seen"));
    }
    assert!(sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap().rebuilt);
    set_seen(&store, &a, TEST_PASSWORD, 2, true).await.unwrap();
    assert!(server.lock().unwrap().inbox()[1].has("\\Seen"));
}

#[tokio::test]
async fn refused_flag_writes_never_report_success() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, port);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    server.lock().unwrap().refuse_uid_store = true;
    assert!(set_seen(&store, &a, TEST_PASSWORD, 2, true).await.is_err());
    assert!(!store.message(&a, 2).unwrap().unwrap().seen);
    store
        .queue(&a, Action::SetSeen { uid: 2, seen: true })
        .unwrap();
    let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!((report.actions_sent, report.actions_failed), (0, 1));
    assert!(!store.message(&a, 2).unwrap().unwrap().seen);
    assert_eq!(store.pending_count(&a).unwrap(), 0);
}

#[tokio::test]
async fn refused_cleanup_after_copy_never_repeats_the_batch() {
    for refuse_store in [true, false] {
        let (port, server) = start().await;
        let store = Store::open_in_memory().unwrap();
        let a = account(&store, port);
        {
            let mut s = server.lock().unwrap();
            s.has_move = false;
            s.has_uidplus = true;
            s.refuse_uid_store = refuse_store;
            s.refuse_uid_expunge = !refuse_store;
        }
        sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
        for uid in [1, 2] {
            store.queue(&a, Action::Archive { uid }).unwrap();
        }
        let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
        assert_eq!((report.actions_sent, report.actions_failed), (0, 2));
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("Copied to Archive")));
        assert_eq!(store.pending_count(&a).unwrap(), 0);
        assert_eq!(store.inbox(&a, 20).unwrap().len(), 3);
        sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
        let s = server.lock().unwrap();
        assert_eq!(s.folder("Archive").messages.len(), 2);
        assert_eq!(s.folder("INBOX").messages.len(), 3);
    }
}
