//! End-to-end tests of syncing: the engine against a small IMAP server that
//! runs inside the test, on this computer only.

mod common;

use common::{message, start, TEST_PASSWORD};
use hato_engine::{fetch_body, sync_inbox, Error, Security, Store};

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
    assert_eq!(r.bodies_downloaded, 3);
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
        s.inbox()[1].flags = vec!["\\Seen".to_string()];
        s.inbox().remove(0);
        s.next_uid = 5;
        s.inbox().push(message(4, "", "City Library <library@example.test>",
            "Your hold is ready for pickup", "Fri, 18 Dec 2026 11:00:00 -0600", "It is at the front desk."));
    }
    let r = sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.added, r.removed, r.flags_changed, r.rebuilt), (1, 1, 1, false));
    let uids: Vec<u32> = store.inbox(&account, 50).unwrap().iter().map(|m| m.uid).collect();
    assert_eq!(uids, vec![4, 3, 2]);
    assert_eq!(store.unread_count(&account).unwrap(), 2);

    // Message text came down with the sync, so it reads with no connection.
    let saved = store.body(&account, 3).unwrap().expect("downloaded during sync");
    assert!(saved.text.contains("The cabin is booked"));
    assert!(store.inbox(&account, 50).unwrap().iter().all(|m| m.has_body));

    // A very large message waits until it is opened.
    {
        let mut s = server.lock().unwrap();
        s.next_uid = 6;
        let big = "x".repeat(600 * 1024);
        s.inbox().push(message(5, "", "Photo Lab <lab@example.test>", "Your scans",
            "Fri, 18 Dec 2026 12:00:00 -0600", &big));
    }
    let r = sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.added, r.bodies_downloaded), (1, 0));
    assert!(store.body(&account, 5).unwrap().is_none());
    let b = fetch_body(&store, &account, TEST_PASSWORD, 5).await.unwrap();
    assert!(b.text.len() > 500_000);
    assert!(store.body(&account, 5).unwrap().is_some(), "kept after opening");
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
        s.inbox().truncate(1);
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
