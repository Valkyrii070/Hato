//! End-to-end tests of acting on mail: read, flag, archive, delete and send.

mod common;

use common::{start, start_smtp, TEST_PASSWORD};
use hato_engine::{
    archive, delete, send_message, set_flagged, set_seen, sync_inbox, Account, Outgoing, Security,
    SmtpSecurity, Store,
};

async fn synced(port: u16) -> (Store, Account) {
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    (store, account)
}

#[tokio::test]
async fn marking_read_and_flagging_change_the_server_and_the_local_copy() {
    let (port, server) = start().await;
    let (store, account) = synced(port).await;
    assert_eq!(store.unread_count(&account).unwrap(), 2);

    set_seen(&store, &account, TEST_PASSWORD, 2, true).await.unwrap();
    assert!(server.lock().unwrap().inbox()[1].has("\\Seen"));
    assert_eq!(store.unread_count(&account).unwrap(), 1);
    assert!(store.message(&account, 2).unwrap().unwrap().seen);

    set_seen(&store, &account, TEST_PASSWORD, 2, false).await.unwrap();
    assert!(!server.lock().unwrap().inbox()[1].has("\\Seen"));
    assert_eq!(store.unread_count(&account).unwrap(), 2);

    set_flagged(&store, &account, TEST_PASSWORD, 3, false).await.unwrap();
    assert!(!server.lock().unwrap().inbox()[2].has("\\Flagged"));
    set_flagged(&store, &account, TEST_PASSWORD, 1, true).await.unwrap();
    let m = store.message(&account, 1).unwrap().unwrap();
    assert!(m.flagged && m.seen, "flagging leaves the read state alone");

    // A sync afterwards agrees with what was done: nothing left to change.
    let r = sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.added, r.removed, r.flags_changed), (0, 0, 0));

    let err = set_seen(&store, &account, TEST_PASSWORD, 99, true).await.unwrap_err();
    assert!(err.to_string().contains("not in the inbox"));
}

#[tokio::test]
async fn archive_moves_the_message_to_the_archive_folder() {
    let (port, server) = start().await;
    let (store, account) = synced(port).await;

    let folder = archive(&store, &account, TEST_PASSWORD, 1).await.unwrap();
    assert_eq!(folder, "Archive");
    {
        let s = server.lock().unwrap();
        assert_eq!(s.folder("INBOX").messages.len(), 2);
        assert_eq!(s.folder("Archive").messages.len(), 1);
        assert!(String::from_utf8_lossy(&s.folder("Archive").messages[0].raw).contains("Lunch next week?"));
    }
    assert!(store.message(&account, 1).unwrap().is_none());
    assert_eq!(store.inbox(&account, 50).unwrap().len(), 2);
}

#[tokio::test]
async fn delete_without_move_requires_uidplus_before_copying_to_trash() {
    for uidplus in [true, false] {
        let (port, server) = start().await;
        {
            let mut s = server.lock().unwrap();
            s.has_move = false;
            s.has_uidplus = uidplus;
        }
        let (store, account) = synced(port).await;

        let result = delete(&store, &account, TEST_PASSWORD, 2).await;
        if !uidplus {
            assert!(result.unwrap_err().to_string().contains("UIDPLUS"));
            let s = server.lock().unwrap();
            assert_eq!(s.folder("INBOX").messages.len(), 3);
            assert!(s.folder("INBOX").messages.iter().all(|m| !m.has("\\Deleted")));
            assert!(s.folder("Deleted Messages").messages.is_empty());
            assert!(store.message(&account, 2).unwrap().is_some());
            continue;
        }
        let folder = result.unwrap();
        assert_eq!(folder, "Deleted Messages", "found by name when the server reports no role");
        {
            let s = server.lock().unwrap();
            let left: Vec<u32> = s.folder("INBOX").messages.iter().map(|m| m.uid).collect();
            assert_eq!(left, vec![1, 3], "only the deleted message left the inbox");
            assert_eq!(s.folder("Deleted Messages").messages.len(), 1);
        }
        let uids: Vec<u32> = store.inbox(&account, 50).unwrap().iter().map(|m| m.uid).collect();
        assert_eq!(uids, vec![3, 1]);
    }
}

#[tokio::test]
async fn sending_a_reply_delivers_it_and_saves_a_copy_in_sent() {
    let (port, server) = start().await;
    let (smtp_port, outbox) = start_smtp().await;
    let (store, account) = synced(port).await;

    // No sending settings yet: refused before anything is contacted.
    let original = store.message(&account, 3).unwrap().unwrap();
    let reply = Outgoing::reply_to(&original, "See you Friday. I will bring firewood.");
    let err = send_message(&account, TEST_PASSWORD, &reply).await.unwrap_err();
    assert!(err.to_string().contains("no sending settings"));

    let account = store
        .set_smtp("test", "127.0.0.1", smtp_port, SmtpSecurity::PlainLocalOnly, "you@example.test", "You")
        .unwrap();
    let report = send_message(&account, TEST_PASSWORD, &reply).await.unwrap();

    let sent = outbox.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].from.contains("you@example.test"));
    assert_eq!(sent[0].recipients.len(), 1);
    assert!(sent[0].recipients[0].contains("ingrid@example.test"));
    let data = &sent[0].data;
    assert!(data.contains("In-Reply-To: <3@example.test>"), "threads with the original");
    assert!(data.contains("References: <3@example.test>"));
    assert!(data.contains(&format!("Message-ID: <{}>", report.message_id)));
    assert!(data.contains("See you Friday. I will bring firewood."));
    assert!(data.lines().any(|l| l.starts_with("Subject:") && l.contains("Re:")));

    assert_eq!(report.saved_copy, Ok("Sent Messages".to_string()));
    let s = server.lock().unwrap();
    let copy = &s.folder("Sent Messages").messages;
    assert_eq!(copy.len(), 1);
    assert!(copy[0].has("\\Seen"), "the saved copy is marked read");
    assert!(String::from_utf8_lossy(&copy[0].raw).contains("See you Friday."));
}

#[tokio::test]
async fn unencrypted_sending_to_another_machine_is_refused() {
    let store = Store::open_in_memory().unwrap();
    store
        .add_account("test", "127.0.0.1", 1, "you", Security::PlainLocalOnly)
        .unwrap();
    let err = store
        .set_smtp("test", "smtp.example.test", 25, SmtpSecurity::PlainLocalOnly, "you@example.test", "You")
        .unwrap_err();
    assert!(err.to_string().contains("only allowed"));
}
