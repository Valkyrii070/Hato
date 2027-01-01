//! Loopback failures after a server has sent plausible, incomplete data.
mod common;

use common::{start, ListFault, Server, TEST_PASSWORD};
use hato_engine::{
    rename_folder, search_server, sync_folder, sync_inbox, Account, Security, Store,
};
use std::sync::{Arc, Mutex};

async fn populated() -> (Store, Account, Arc<Mutex<Server>>) {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    {
        let mut s = server.lock().unwrap();
        let msg = s.inbox()[0].clone();
        s.folder_mut("Projects").messages.push(msg);
    }
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    sync_folder(&store, &a, TEST_PASSWORD, "Projects")
        .await
        .unwrap();
    assert!(store.body_in(&a, "Projects", 1).unwrap().is_some());
    (store, a, server)
}

#[tokio::test]
async fn refused_list_preserves_cached_folder() {
    let (store, a, server) = populated().await;
    server.lock().unwrap().list_fault = Some(ListFault::Refuse);
    let result = sync_inbox(&store, &a, TEST_PASSWORD).await;
    assert!(
        store.body_in(&a, "Projects", 1).unwrap().is_some(),
        "lost offline mail on NO"
    );
    assert!(result.is_err());
    server.lock().unwrap().list_fault = None;
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(store.body_in(&a, "Projects", 1).unwrap().is_some());
}

#[tokio::test]
async fn disconnect_after_rename_preserves_mail_and_recovers() {
    let (store, a, server) = populated().await;
    server.lock().unwrap().list_fault = Some(ListFault::Disconnect);
    let result = rename_folder(&store, &a, TEST_PASSWORD, "Projects", "Work").await;
    assert!(
        store.body_in(&a, "Work", 1).unwrap().is_some(),
        "lost renamed mail on EOF"
    );
    assert!(result.is_err());
    server.lock().unwrap().list_fault = None;
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(store.body_in(&a, "Work", 1).unwrap().is_some());
    assert!(store
        .folders(&a)
        .unwrap()
        .iter()
        .all(|f| f.name != "Projects"));
}

#[tokio::test]
async fn refused_list_status_falls_back_to_plain_list() {
    let (store, a, server) = populated().await;
    {
        let mut s = server.lock().unwrap();
        s.has_list_status = true;
        s.list_fault = Some(ListFault::RejectStatus);
        s.status_calls = 0;
    }
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(
        store.body_in(&a, "Projects", 1).unwrap().is_some(),
        "lost mail on BAD"
    );
    assert!(server.lock().unwrap().status_calls > 0);
}

#[tokio::test]
async fn failed_search_never_publishes_partial_results() {
    let (store, a, server) = populated().await;
    server.lock().unwrap().partial_search = true;
    let result = search_server(&store, &a, TEST_PASSWORD, "INBOX", "lunch", 10).await;
    assert!(result.is_err(), "published rejected search: {result:?}");
    server.lock().unwrap().partial_search = false;
    assert_eq!(
        search_server(&store, &a, TEST_PASSWORD, "INBOX", "lunch", 10)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn incomplete_draft_search_neither_expunges_nor_forgets_cleanup() {
    let (store, a, server) = populated().await;
    let draft = hato_engine::Draft {
        account: a.name.clone(),
        to: "friend@example.test".into(),
        subject: "Temporary".into(),
        body: "Discard me".into(),
        ..Default::default()
    };
    let id = store.save_draft(&draft, 1_700_000_000).unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    store.delete_draft(id).unwrap();
    server.lock().unwrap().partial_search = true;
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(
        server.lock().unwrap().folder("Drafts").messages.len(),
        1,
        "expunged a result from an incomplete search"
    );
    server.lock().unwrap().partial_search = false;
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(server.lock().unwrap().folder("Drafts").messages.is_empty());
}

#[tokio::test]
async fn missing_search_headers_do_not_silently_shorten_the_result_list() {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    server.lock().unwrap().partial_uid_fetch = Some("(UID FLAGS INTERNALDATE");
    let result = search_server(&store, &a, TEST_PASSWORD, "INBOX", "is:unread", 10).await;
    assert!(
        result.is_err(),
        "published an incomplete remote batch: {result:?}"
    );
    assert!(store.message(&a, 2).unwrap().is_none());
    server.lock().unwrap().partial_uid_fetch = None;
    assert_eq!(
        search_server(&store, &a, TEST_PASSWORD, "INBOX", "is:unread", 10)
            .await
            .unwrap()
            .len(),
        2
    );
}

async fn large_inbox() -> (Store, Account, Arc<Mutex<Server>>) {
    let (port, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    {
        let mut s = server.lock().unwrap();
        s.has_modseq = false;
        for uid in 4..=1050 {
            s.inbox().push(common::message(
                uid,
                "",
                "Ada <ada@example.test>",
                "Ordinary",
                "Fri, 18 Dec 2026 11:00:00 -0600",
                "Hello",
            ));
        }
        s.next_uid = 1051;
    }
    (store, a, server)
}

async fn open_remote_lunch(store: &Store, a: &Account) -> hato_engine::MessageSummary {
    let mut hits = search_server(store, a, TEST_PASSWORD, "INBOX", "lunch", 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    let hit = hits.pop().unwrap();
    assert_eq!(hit.uid, 1);
    let body = hato_engine::fetch_body_in(store, a, TEST_PASSWORD, "INBOX", hit.uid)
        .await
        .unwrap();
    assert_eq!(
        store.body_of(&hit).unwrap().map(|body| body.text),
        Some(body.text),
        "reader cannot reopen a successfully downloaded search hit"
    );
    hit
}

#[tokio::test]
async fn remote_hit_before_first_sync_keeps_the_initial_window_bounded() {
    let (store, a, _) = large_inbox().await;
    let hit = open_remote_lunch(&store, &a).await;
    let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(report.added, hato_engine::imap::FIRST_SYNC_WINDOW);
    assert_eq!(report.not_loaded, 49);
    assert!(store.message(&a, 50).unwrap().is_none());
    assert!(store.body_of(&hit).unwrap().is_some());
}

#[tokio::test]
async fn older_remote_hit_survives_sync_until_expunge() {
    let (store, a, server) = large_inbox().await;
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(store.message(&a, 1).unwrap().is_none());
    let hit = open_remote_lunch(&store, &a).await;
    server.lock().unwrap().inbox()[0]
        .flags
        .push("\\Flagged".into());
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(store.body_of(&hit).unwrap().is_some());
    assert!(store.message(&a, 1).unwrap().unwrap().flagged);
    assert!(store.message(&a, 50).unwrap().is_none());
    server.lock().unwrap().inbox().remove(0);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(store.message(&a, 1).unwrap().is_none());
}

#[tokio::test]
async fn remote_search_respects_hidden_pending_moves_and_undo() {
    let (store, a, _) = populated().await;
    let ticket = store.queue_move(&a, "INBOX", 1, "Projects").unwrap();
    let hits = search_server(&store, &a, TEST_PASSWORD, "INBOX", "lunch", 10)
        .await
        .unwrap();
    assert!(hits.is_empty(), "search redisplayed a pending move");
    assert!(store.message(&a, 1).unwrap().is_none());
    assert_eq!(store.undo(&[ticket]).unwrap(), 1);
    assert!(store.body(&a, 1).unwrap().is_some());
}

#[tokio::test]
async fn newest_search_hit_does_not_hide_other_arrivals_from_qresync() {
    let (port, server) = start().await;
    server.lock().unwrap().has_qresync = true;
    let store = Store::open_in_memory().unwrap();
    let a = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    {
        let mut s = server.lock().unwrap();
        for (uid, subject) in [(4, "Earlier"), (5, "Newest")] {
            s.inbox().push(common::message(
                uid,
                "",
                "Ada <ada@example.test>",
                subject,
                "Fri, 18 Dec 2026 11:00:00 -0600",
                "Hello",
            ));
        }
        s.next_uid = 6;
    }
    let hits = search_server(&store, &a, TEST_PASSWORD, "INBOX", "newest", 10)
        .await
        .unwrap();
    assert_eq!(hits[0].uid, 5);
    assert!(store.message(&a, 5).unwrap().is_some());
    assert!(store.message(&a, 4).unwrap().is_none());
    let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(report.added, 1);
    assert!(store.message(&a, 4).unwrap().is_some());
    assert!(store.body_of(&hits[0]).unwrap().is_some());
}

#[tokio::test]
async fn removed_folder_cancels_queued_delete_before_same_named_folder_returns() {
    let (store, a, server) = populated().await;
    let m = store.message_in(&a, "Projects", 1).unwrap().unwrap();
    store.update_reminder(&m, Some(30)).unwrap();
    let stale = store
        .queue_in(&a, "Projects", hato_engine::Action::Delete { uid: 1 })
        .unwrap();
    server
        .lock()
        .unwrap()
        .folders
        .retain(|f| f.name != "Projects");
    let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(report.actions_failed, 1);
    assert_eq!(store.pending_count(&a).unwrap(), 0);
    server.lock().unwrap().folders.push(common::Folder {
        name: "Projects",
        role: "",
        messages: vec![common::message(
            1,
            "",
            "Jo <jo@example.test>",
            "Replacement",
            "Fri, 18 Dec 2026 11:00:00 -0600",
            "Keep this",
        )],
    });
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    for _ in 0..2 {
        sync_folder(&store, &a, TEST_PASSWORD, "Projects")
            .await
            .unwrap();
    }
    assert_eq!(store.undo(&[stale]).unwrap(), 0);
    assert!(store.take_due_reminders(31).unwrap().is_empty());
    assert_eq!(
        store
            .message_in(&a, "Projects", 1)
            .unwrap()
            .unwrap()
            .subject,
        "Replacement"
    );
    assert_eq!(server.lock().unwrap().folder("Projects").messages.len(), 1);
}
