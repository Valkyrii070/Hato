//! Tests of undo, and of skipping work when nothing has changed.

mod common;

use common::{message, start, TEST_PASSWORD};
use hato_engine::{sync_inbox, Account, Action, Security, Store};

fn account(store: &Store, imap: u16) -> Account {
    store.add_account("test", "127.0.0.1", imap, "you", Security::PlainLocalOnly).unwrap()
}

#[tokio::test]
async fn actions_can_be_taken_back_until_the_server_has_them() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    let before = store.message(&a, 3).unwrap().unwrap();
    let text = store.body(&a, 3).unwrap().unwrap().text;

    // Archive, delete, move: each comes back whole, body and search included.
    let tickets = vec![
        store.queue(&a, Action::Archive { uid: 3 }).unwrap(),
        store.queue(&a, Action::Delete { uid: 2 }).unwrap(),
        store.queue_move(&a, "INBOX", 1, "Archive").unwrap(),
    ];
    assert!(store.all_inboxes(10).unwrap().is_empty());
    assert_eq!(store.undo(&tickets).unwrap(), 3);
    assert_eq!(store.undo(&tickets).unwrap(), 0, "only once");
    assert_eq!(store.all_inboxes(10).unwrap().len(), 3);
    assert_eq!(store.message(&a, 3).unwrap().unwrap(), before);
    assert_eq!(store.body(&a, 3).unwrap().unwrap().text, text);
    assert_eq!(store.search("cabin", 10).unwrap().len(), 1);
    assert_eq!(store.pending_count(&a).unwrap(), 0);

    // Read and flag changes are reversed.
    // Read and flag changes are reversed, and only the ones named: opening
    // the next message after an archive must not be what Undo takes back.
    let archived = store.queue(&a, Action::Archive { uid: 2 }).unwrap();
    let read = store.queue(&a, Action::SetSeen { uid: 3, seen: true }).unwrap();
    let unflagged = store.queue(&a, Action::SetFlagged { uid: 3, flagged: false }).unwrap();
    assert_eq!(store.undo(&[archived]).unwrap(), 1);
    assert!(store.message(&a, 2).unwrap().is_some());
    let m = store.message(&a, 3).unwrap().unwrap();
    assert!(m.seen && !m.flagged, "the later changes stand");
    assert_eq!(store.undo(&[read, unflagged]).unwrap(), 2);
    let m = store.message(&a, 3).unwrap().unwrap();
    assert!(!m.seen && m.flagged);

    // Nothing reached the server.
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(server.lock().unwrap().inbox().len(), 3);
    assert!(server.lock().unwrap().folder("Archive").messages.is_empty());

    // Once a sync has carried an action out, it is too late to undo here.
    let late = store.queue(&a, Action::Archive { uid: 1 }).unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    // Later actions must not be mistaken for it either.
    store.queue(&a, Action::SetSeen { uid: 3, seen: true }).unwrap();
    assert_eq!(store.undo(&[late]).unwrap(), 0);
    assert!(store.message(&a, 3).unwrap().unwrap().seen);
    assert_eq!(server.lock().unwrap().folder("Archive").messages.len(), 1);
}

#[tokio::test]
async fn a_sync_with_nothing_changed_reads_nothing() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    let first = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(!first.unchanged);
    let asked = server.lock().unwrap().uid_fetches;

    let again = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(again.unchanged);
    assert_eq!((again.added, again.removed, again.flags_changed, again.total_on_server), (0, 0, 0, 3));
    assert_eq!(server.lock().unwrap().uid_fetches, asked, "no message data was asked for");

    // Any change is still seen: a flag set elsewhere, then new mail.
    server.lock().unwrap().inbox()[0].flags.push("\\Flagged".into());
    let r = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(!r.unchanged);
    assert_eq!(r.flags_changed, 1);
    server.lock().unwrap().inbox().push(message(9, "", "Kim <kim@example.test>", "New", "Sat, 19 Dec 2026 10:00:00 +0000", "x"));
    assert_eq!(sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap().added, 1);
    // A change made here is sent, and the result read back, not skipped.
    store.queue(&a, Action::SetSeen { uid: 9, seen: true }).unwrap();
    let r = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.actions_sent, r.unchanged), (1, false));
    assert!(sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap().unchanged);

    // A server without a change counter gets the full comparison every time.
    server.lock().unwrap().has_modseq = false;
    assert!(!sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap().unchanged);
    assert!(!sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap().unchanged);
}

#[tokio::test]
async fn message_text_is_caught_up_on_over_several_syncs() {
    let (imap, server) = start().await;
    {
        let mut s = server.lock().unwrap();
        s.inbox().clear();
        for uid in 1..=450u32 {
            s.inbox().push(message(uid, "", "Kim <kim@example.test>", &format!("M{uid}"), "Sat, 19 Dec 2026 10:00:00 +0000", "text"));
        }
        s.next_uid = 451;
    }
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    let r = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.added, r.bodies_downloaded), (450, 200));
    assert!(store.body(&a, 450).unwrap().is_some(), "newest first");
    assert!(store.body(&a, 1).unwrap().is_none());
    // The next syncs fetch the rest, though nothing changed on the server.
    let r = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.added, r.bodies_downloaded, r.unchanged), (0, 200, false));
    assert_eq!(sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap().bodies_downloaded, 50);
    assert!(store.body(&a, 1).unwrap().is_some());
    assert!(sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap().unchanged, "and then there is nothing left to do");
}
