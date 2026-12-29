//! End-to-end tests of working offline: actions are done locally at once and
//! carried out on the server at the next sync.

mod common;

use common::{start, TEST_PASSWORD};
use hato_engine::{sync_inbox, Action, Security, Store};

#[tokio::test]
async fn actions_made_offline_reach_the_server_at_the_next_sync() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();

    // No connection is used here: the local copy changes straight away.
    store.queue(&account, Action::SetSeen { uid: 2, seen: true }).unwrap();
    store.queue(&account, Action::SetFlagged { uid: 2, flagged: true }).unwrap();
    store.queue(&account, Action::Delete { uid: 1 }).unwrap();
    store.queue(&account, Action::Archive { uid: 3 }).unwrap();
    assert_eq!(store.pending_count(&account).unwrap(), 4);
    let local: Vec<u32> = store.inbox(&account, 50).unwrap().iter().map(|m| m.uid).collect();
    assert_eq!(local, vec![2]);
    let m = store.message(&account, 2).unwrap().unwrap();
    assert!(m.seen && m.flagged);
    {
        let s = server.lock().unwrap();
        assert_eq!(s.folder("INBOX").messages.len(), 3, "the server has not been touched yet");
        assert!(!s.folder("INBOX").messages[1].has("\\Seen"));
    }

    let r = sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.actions_sent, r.actions_failed), (4, 0));
    assert_eq!((r.added, r.removed, r.flags_changed), (0, 0, 0), "nothing bounces back");
    assert_eq!(store.pending_count(&account).unwrap(), 0);
    let s = server.lock().unwrap();
    let inbox = &s.folder("INBOX").messages;
    assert_eq!(inbox.len(), 1);
    assert!(inbox[0].has("\\Seen") && inbox[0].has("\\Flagged"));
    assert_eq!(s.folder("Deleted Messages").messages.len(), 1);
    assert_eq!(s.folder("Archive").messages.len(), 1);
    drop(s);
    let local: Vec<u32> = store.inbox(&account, 50).unwrap().iter().map(|m| m.uid).collect();
    assert_eq!(local, vec![2]);

    let err = store.queue(&account, Action::Delete { uid: 99 }).unwrap_err();
    assert!(err.to_string().contains("not in the inbox"));
}

#[tokio::test]
async fn an_action_the_server_refuses_is_undone_locally() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();

    // This server has no Archive folder at all.
    server.lock().unwrap().folders.retain(|f| f.name != "Archive");
    store.queue(&account, Action::Archive { uid: 1 }).unwrap();
    store.queue(&account, Action::SetSeen { uid: 2, seen: true }).unwrap();
    assert!(store.message(&account, 1).unwrap().is_none());

    let r = sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.actions_sent, r.actions_failed), (1, 1), "the refusal does not block the rest");
    assert_eq!(store.pending_count(&account).unwrap(), 0);
    let back = store.message(&account, 1).unwrap().expect("the message is back in the inbox");
    assert_eq!(back.subject, "Lunch next week?");
    assert!(store.body(&account, 1).unwrap().is_some(), "with its text");
    assert_eq!(store.inbox(&account, 50).unwrap().len(), 3);
    assert_eq!(server.lock().unwrap().folder("INBOX").messages.len(), 3);
}

#[tokio::test]
async fn a_failed_connection_keeps_the_queue_for_next_time() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    store.queue(&account, Action::Delete { uid: 2 }).unwrap();

    // A wrong password stands in for any failure to get through.
    assert!(sync_inbox(&store, &account, "not-the-password").await.is_err());
    assert_eq!(store.pending_count(&account).unwrap(), 1);
    assert_eq!(server.lock().unwrap().folder("INBOX").messages.len(), 3);
    assert!(store.message(&account, 2).unwrap().is_none(), "still gone locally");

    let r = sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    assert_eq!(r.actions_sent, 1);
    assert_eq!(server.lock().unwrap().folder("INBOX").messages.len(), 2);
}

#[tokio::test]
async fn a_mailbox_reset_drops_queued_actions_instead_of_hitting_the_wrong_mail() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    store.queue(&account, Action::Delete { uid: 2 }).unwrap();
    server.lock().unwrap().uid_validity = 8;

    let r = sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    assert!(r.rebuilt);
    assert_eq!((r.actions_sent, r.actions_failed), (0, 1));
    assert_eq!(server.lock().unwrap().folder("INBOX").messages.len(), 3, "nothing was deleted");
    assert_eq!(store.inbox(&account, 50).unwrap().len(), 3);
}
