//! End-to-end tests of browsing mail: all inboxes, conversations and search.

mod common;

use common::{message, reply, start, TEST_PASSWORD};
use hato_engine::{delete, sync_inbox, Security, Store};

#[tokio::test]
async fn replies_are_grouped_into_conversations() {
    let (port, server) = start().await;
    {
        let mut s = server.lock().unwrap();
        s.next_uid = 6;
        s.inbox().push(reply(4, "", "Priya Nair <priya@example.test>", "Re: Cabin weekend, final plan",
            "Fri, 18 Dec 2026 10:05:00 -0600", "I can bring the board games.", &[3]));
        s.inbox().push(reply(5, "\\Seen", "Ingrid Solheim <ingrid@example.test>", "Re: Cabin weekend, final plan",
            "Fri, 18 Dec 2026 10:30:00 -0600", "Perfect. Mateo is bringing the food.", &[3, 4]));
    }
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();

    let convs = store.conversations(Some(&account), 50).unwrap();
    assert_eq!(convs.len(), 3, "five messages, three conversations");
    let cabin = &convs[0];
    assert_eq!(cabin.count, 3, "newest activity first");
    assert_eq!(cabin.unread, 2);
    assert!(cabin.flagged, "flagged because one of its messages is");
    assert_eq!(cabin.subject, "Re: Cabin weekend, final plan");
    assert_eq!(cabin.participants, vec!["Priya Nair", "Ingrid Solheim"], "each writer once, newest last");

    let thread = store.conversation(&account, &cabin.thread_key).unwrap();
    let uids: Vec<u32> = thread.iter().map(|m| m.uid).collect();
    assert_eq!(uids, vec![3, 4, 5], "oldest first");

    assert!(convs[1..].iter().all(|c| c.count == 1));
}

#[tokio::test]
async fn search_finds_mail_by_subject_sender_and_text() {
    let (port, _server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    let uids = |q: &str| -> Vec<u32> { store.search(q, 50).unwrap().iter().map(|m| m.uid).collect() };

    assert_eq!(uids("lunch"), vec![1], "subject");
    assert_eq!(uids("ingrid"), vec![3], "sender name");
    assert_eq!(uids("mateo@example.test"), vec![2], "sender address");
    assert_eq!(uids("stale"), vec![2], "message text");
    assert_eq!(uids("cab"), vec![3], "the last word may be unfinished");
    assert_eq!(uids("cabin booked"), vec![3], "every word must match");
    assert_eq!(uids("cabin lunch"), Vec::<u32>::new());
    assert_eq!(uids("CABIN!! \"weekend\" OR *"), Vec::<u32>::new(), "punctuation is not a command");
    assert_eq!(uids("   "), Vec::<u32>::new());
    assert_eq!(uids("example"), vec![3, 2, 1], "newest first");

    // Mail that leaves the inbox leaves the search results.
    delete(&store, &account, TEST_PASSWORD, 3).await.unwrap();
    assert_eq!(uids("cabin"), Vec::<u32>::new());
}

#[tokio::test]
async fn all_inboxes_merges_accounts_by_date() {
    let (port_a, _a) = start().await;
    let (port_b, b) = start().await;
    {
        let mut s = b.lock().unwrap();
        s.inbox().clear();
        s.next_uid = 2;
        s.inbox().push(message(1, "", "City Library <library@example.test>", "Your hold is ready",
            "Fri, 18 Dec 2026 09:00:00 -0600", "It is at the front desk."));
    }
    let store = Store::open_in_memory().unwrap();
    let home = store.add_account("home", "127.0.0.1", port_a, "you", Security::PlainLocalOnly).unwrap();
    let work = store.add_account("work", "127.0.0.1", port_b, "you", Security::PlainLocalOnly).unwrap();
    sync_inbox(&store, &home, TEST_PASSWORD).await.unwrap();
    sync_inbox(&store, &work, TEST_PASSWORD).await.unwrap();

    let all = store.all_inboxes(50).unwrap();
    let rows: Vec<(String, u32)> = all.iter().map(|m| (m.account.clone(), m.uid)).collect();
    assert_eq!(
        rows,
        vec![
            ("home".to_string(), 3), // 09:42
            ("work".to_string(), 1), // 09:00
            ("home".to_string(), 2), // 08:15
            ("home".to_string(), 1), // Monday
        ]
    );
    assert_eq!(store.inbox(&work, 50).unwrap().len(), 1, "each inbox is still separate");
    assert_eq!(store.conversations(None, 50).unwrap().len(), 4);
    assert_eq!(store.search("example", 50).unwrap().len(), 4, "search covers every account");
}

#[tokio::test]
async fn a_store_from_an_earlier_version_is_upgraded_in_place() {
    let path = std::env::temp_dir().join(format!("hato-upgrade-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        // The store as stage 1 created it.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE account (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, host TEXT NOT NULL,
               port INTEGER NOT NULL, username TEXT NOT NULL, security TEXT NOT NULL);
             CREATE TABLE mailbox (id INTEGER PRIMARY KEY, account_id INTEGER NOT NULL, name TEXT NOT NULL,
               uid_validity INTEGER, last_sync INTEGER, UNIQUE(account_id, name));
             CREATE TABLE message (mailbox_id INTEGER NOT NULL, uid INTEGER NOT NULL, subject TEXT NOT NULL,
               from_name TEXT NOT NULL, from_addr TEXT NOT NULL, date INTEGER NOT NULL, seen INTEGER NOT NULL,
               flagged INTEGER NOT NULL, size INTEGER NOT NULL, message_id TEXT, body_text TEXT, body_html TEXT,
               raw BLOB, PRIMARY KEY (mailbox_id, uid));
             INSERT INTO account VALUES (1, 'old', 'imap.example.test', 993, 'you', 'tls');
             INSERT INTO mailbox VALUES (1, 1, 'INBOX', 7, 100);
             INSERT INTO message VALUES (1, 9, 'Winter schedule', 'City Library', 'library@example.test',
               1000, 0, 0, 10, 'a@example.test', 'Open late on Thursdays', NULL, x'00');",
        )
        .unwrap();
    }
    let store = Store::open(&path).unwrap();
    let account = store.account("old").unwrap().unwrap();
    assert!(account.smtp.is_none());
    let inbox = store.inbox(&account, 10).unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].thread_key, "a@example.test");
    assert_eq!(store.conversations(None, 10).unwrap().len(), 1);
    assert_eq!(store.search("thursdays", 10).unwrap().len(), 1, "old mail becomes searchable");
    drop(store);
    // Opening it again changes nothing further.
    let store = Store::open(&path).unwrap();
    assert_eq!(store.search("thursdays", 10).unwrap().len(), 1);
    drop(store);
    for ext in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
    }
}
