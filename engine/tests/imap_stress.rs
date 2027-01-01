//! Loopback regressions for IMAP servers returning partial results.
mod common;

use common::{message, start, TEST_PASSWORD};
use hato_engine::{sync_inbox, Account, Action, Security, Store};

fn account(store: &Store, port: u16) -> Account {
    store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap()
}

#[tokio::test]
async fn refused_flag_scan_preserves_offline_messages_and_bodies() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, port);
    server.lock().unwrap().has_modseq = false;
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    server.lock().unwrap().partial_uid_fetch = Some("(UID FLAGS)");
    let partial = sync_inbox(&store, &a, TEST_PASSWORD).await;
    assert_eq!(
        store.inbox(&a, 50).unwrap().len(),
        3,
        "partial server reply was mistaken for deletion"
    );
    assert!(store.body(&a, 3).unwrap().is_some());
    assert!(partial.is_err());
    {
        let mut s = server.lock().unwrap();
        s.partial_uid_fetch = None;
        s.inbox().remove(1);
    }
    let recovered = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!((recovered.removed, recovered.added), (1, 0));
    assert!(store.message(&a, 2).unwrap().is_none());
}

#[tokio::test]
async fn interrupted_header_batches_must_not_mark_a_mailbox_up_to_date() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, port);
    {
        let mut s = server.lock().unwrap();
        s.has_modseq = true;
        s.partial_uid_fetch = Some("(UID FLAGS INTERNALDATE");
        for uid in 4..=421 {
            s.inbox().push(message(
                uid,
                "",
                "Lee <lee@example.test>",
                "update",
                "Fri, 18 Dec 2026 11:00:00 -0600",
                "body",
            ));
        }
        s.next_uid = 422;
    }
    let partial = sync_inbox(&store, &a, TEST_PASSWORD).await;
    server.lock().unwrap().partial_uid_fetch = None;
    let recovered = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(
        store.inbox(&a, 500).unwrap().len(),
        421,
        "unchanged={}",
        recovered.unchanged
    );
    assert!(partial.is_err());
    assert_eq!(recovered.not_loaded, 0);
}

#[tokio::test]
async fn refused_uid_discovery_does_not_hide_remaining_messages() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, port);
    {
        let mut s = server.lock().unwrap();
        s.has_modseq = true;
        s.partial_uid_fetch = Some("(UID)");
    }
    let partial = sync_inbox(&store, &a, TEST_PASSWORD).await;
    server.lock().unwrap().partial_uid_fetch = None;
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(store.inbox(&a, 50).unwrap().len(), 3);
    assert!(partial.is_err());
}

#[tokio::test]
async fn refused_incremental_scan_never_advances_the_change_counter() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, port);
    server.lock().unwrap().has_modseq = true;
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    {
        let mut s = server.lock().unwrap();
        s.inbox()[2].flags.push("\\Seen".into());
        s.partial_uid_fetch = Some("(UID FLAGS) (CHANGEDSINCE");
    }
    let partial = sync_inbox(&store, &a, TEST_PASSWORD).await;
    server.lock().unwrap().partial_uid_fetch = None;
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(store.message(&a, 3).unwrap().unwrap().seen);
    assert!(partial.is_err());
}

#[tokio::test]
async fn refused_body_batch_is_retried_after_an_interruption() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, port);
    server.lock().unwrap().partial_uid_fetch = Some("(UID BODY.PEEK[])");
    let partial = sync_inbox(&store, &a, TEST_PASSWORD).await;
    server.lock().unwrap().partial_uid_fetch = None;
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(store.body(&a, 3).unwrap().is_some());
    assert!(partial.is_err());
}

#[tokio::test]
async fn a_generation_reset_discards_offline_batches_before_reused_uids_are_touched() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, port);
    {
        let mut s = server.lock().unwrap();
        for uid in 4..=210 {
            s.inbox().push(message(
                uid,
                "",
                "Lee <lee@example.test>",
                "update",
                "Fri, 18 Dec 2026 11:00:00 -0600",
                "body",
            ));
        }
        s.next_uid = 211;
    }
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    for uid in 1..=210 {
        store.queue(&a, Action::Archive { uid }).unwrap();
    }
    server.lock().unwrap().uid_validity += 1;
    let r = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.actions_failed, r.actions_sent, r.added), (210, 0, 210));
    assert_eq!(store.pending_count(&a).unwrap(), 0);
    assert!(server.lock().unwrap().folder("Archive").messages.is_empty());
}

#[tokio::test]
async fn first_refresh_repairs_a_partial_cache_from_older_releases() {
    let (port, server) = start().await;
    server.lock().unwrap().has_modseq = true;
    let path = std::env::temp_dir().join(format!("hato-partial-cache-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let store = Store::open(&path).unwrap();
    let a = account(&store, port);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    {
        // Reproduce older releases marking an incomplete header batch current.
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "DELETE FROM message_fts WHERE rowid IN (SELECT rowid FROM message WHERE uid=2);
             DELETE FROM message WHERE uid=2;
             UPDATE mailbox SET seen_state=replace(seen_state,'v2:', '');",
        )
        .unwrap();
    }
    let repaired = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    let count = store.inbox(&a, 20).unwrap().len();
    let next = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    drop(store);
    for suffix in ["", "-shm", "-wal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    assert_eq!(count, 3);
    assert_eq!(repaired.added, 1);
    assert!(next.unchanged);
}

#[tokio::test]
async fn paging_still_loads_old_mail_when_the_entire_recent_window_was_removed() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, port);
    {
        let mut s = server.lock().unwrap();
        for uid in 4..=1001 {
            s.inbox().push(message(
                uid,
                "",
                "Lee <lee@example.test>",
                "recent",
                "Fri, 18 Dec 2026 11:00:00 -0600",
                "body",
            ));
        }
        s.next_uid = 1002;
    }
    let initial = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(initial.not_loaded, 1);
    server.lock().unwrap().inbox().truncate(1);
    let emptied = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!((emptied.removed, emptied.not_loaded), (1000, 1));
    let added = hato_engine::load_older(&store, &a, TEST_PASSWORD, "INBOX", 50)
        .await
        .unwrap();
    assert_eq!(added, 1);
    assert!(store.message(&a, 1).unwrap().is_some());
}
