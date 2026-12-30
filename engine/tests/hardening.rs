//! Tests of the engine's behaviour with awkward servers and large mailboxes.

mod common;

use common::{message, reply, start, start_smtp, Msg, TEST_PASSWORD};
use hato_engine::{
    create_folder, delete_folder, load_older, names, rename_folder, send_message, sync_folder, sync_inbox,
    Account, Action, Outgoing, Role, Security, SmtpSecurity, Store,
};

fn account(store: &Store, imap: u16) -> Account {
    store
        .add_account("test", "127.0.0.1", imap, "you", Security::PlainLocalOnly)
        .unwrap()
}

fn with_headers(uid: u32, id: &str, refs: &str, subject: &str) -> Msg {
    let refs = if refs.is_empty() { String::new() } else { format!("References: {refs}\r\n") };
    let raw = format!(
        "From: Kim <kim@example.test>\r\nTo: you@example.test\r\nSubject: {subject}\r\nDate: Sat, 19 Dec 2026 10:00:{:02} +0000\r\nMessage-ID: <{id}>\r\n{refs}\r\nText {uid}\r\n",
        uid % 60
    );
    Msg { uid, flags: vec![], raw: raw.into_bytes() }
}

#[tokio::test]
async fn long_conversations_stay_together() {
    let (imap, server) = start().await;
    let (smtp, sent) = start_smtp().await;
    {
        let mut s = server.lock().unwrap();
        // b answers a. c answers b but names only b, as some programs do.
        s.inbox().push(with_headers(10, "a@x", "", "Plan"));
        s.inbox().push(with_headers(11, "b@x", "<a@x>", "Re: Plan"));
        s.inbox().push(with_headers(12, "c@x", "<b@x>", "Re: Plan"));
        // A reply that arrives before the message it answers.
        s.inbox().push(with_headers(13, "late-child@x", "<late-parent@x>", "Re: Other"));
        s.next_uid = 20;
    }
    let store = Store::open_in_memory().unwrap();
    account(&store, imap);
    let a = store
        .set_smtp("test", "127.0.0.1", smtp, SmtpSecurity::PlainLocalOnly, "you@example.test", "You")
        .unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    let key = store.message(&a, 10).unwrap().unwrap().thread_key;
    let thread: Vec<u32> = store.conversation(&a, &key).unwrap().iter().map(|m| m.uid).collect();
    assert_eq!(thread, vec![10, 11, 12], "a cut-short reply still joins");

    // The parent of the early reply turns up, itself part of an older thread.
    server.lock().unwrap().inbox().push(with_headers(20, "late-parent@x", "<root@x>", "Other"));
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    let parent = store.message(&a, 20).unwrap().unwrap();
    assert_eq!(parent.thread_key, "root@x");
    assert_eq!(store.message(&a, 13).unwrap().unwrap().thread_key, "root@x", "the early reply follows its parent");

    // A reply written here names the whole history, oldest first.
    let c = store.message(&a, 12).unwrap().unwrap();
    let raw = store.body(&a, 12).unwrap().unwrap().raw;
    let out = Outgoing::reply_to(&c, "ok").in_conversation(&raw);
    assert_eq!(out.references, vec!["b@x".to_string(), "c@x".to_string()]);
    send_message(&a, TEST_PASSWORD, &out).await.unwrap();
    let data = sent.lock().unwrap()[0].data.clone();
    assert!(data.contains("References: <b@x> <c@x>"), "{data}");
    assert!(data.contains("In-Reply-To: <c@x>"));
    // And once it is back from Sent, it sits in the same conversation.
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(store.conversation(&a, &key).unwrap().len(), 4);
}

#[tokio::test]
async fn deleting_from_the_trash_is_for_good_and_trash_can_be_emptied() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(store.queue_empty(&a, "INBOX").is_err(), "only Trash and Junk can be emptied");

    for uid in [1, 2, 3] {
        store.queue(&a, Action::Delete { uid }).unwrap();
    }
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(server.lock().unwrap().folder("Deleted Messages").messages.len(), 3);

    sync_folder(&store, &a, TEST_PASSWORD, "Deleted Messages").await.unwrap();
    let trash = store.folder_messages(&a, "Deleted Messages", 10).unwrap();
    assert_eq!(trash.len(), 3);
    store.queue_in(&a, "Deleted Messages", Action::Delete { uid: trash[0].uid }).unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(server.lock().unwrap().folder("Deleted Messages").messages.len(), 2, "gone for good");

    assert_eq!(store.queue_empty(&a, "Deleted Messages").unwrap(), 2);
    let r = sync_folder(&store, &a, TEST_PASSWORD, "Deleted Messages").await.unwrap();
    assert_eq!((r.actions_sent, r.actions_failed), (2, 0));
    assert!(server.lock().unwrap().folder("Deleted Messages").messages.is_empty());
    assert!(server.lock().unwrap().inbox().is_empty());
}

#[tokio::test]
async fn a_large_folder_comes_in_newest_first_and_older_mail_on_request() {
    let (imap, server) = start().await;
    {
        let mut s = server.lock().unwrap();
        s.inbox().clear();
        for uid in 1..=1500u32 {
            // Gaps in the numbering, as real folders have.
            s.inbox().push(message(uid * 2, "", "Kim <kim@example.test>", &format!("Message {uid}"),
                "Sat, 19 Dec 2026 10:00:00 +0000", "x"));
        }
        s.next_uid = 4000;
    }
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    let r = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.added, r.not_loaded, r.total_on_server), (1000, 500, 1500));
    assert!(store.message(&a, 3000).unwrap().is_some(), "the newest is there");
    assert!(store.message(&a, 1002).unwrap().is_some());
    assert!(store.message(&a, 1000).unwrap().is_none(), "older mail waits");

    // Ordinary syncs keep to the loaded part: changes and new mail are seen,
    // and the older part is not pulled in by accident.
    {
        let mut s = server.lock().unwrap();
        s.inbox().iter_mut().find(|m| m.uid == 1002).unwrap().flags.push("\\Seen".into());
        s.inbox().iter_mut().find(|m| m.uid == 2).unwrap().flags.push("\\Seen".into());
        s.inbox().retain(|m| m.uid != 2000);
        s.inbox().push(message(4000, "", "Kim <kim@example.test>", "New", "Sat, 19 Dec 2026 11:00:00 +0000", "x"));
    }
    let r = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.added, r.removed, r.flags_changed, r.not_loaded), (1, 1, 1, 500));

    assert_eq!(load_older(&store, &a, TEST_PASSWORD, "INBOX", 300).await.unwrap(), 300);
    assert!(store.message(&a, 402).unwrap().is_some());
    assert!(store.message(&a, 400).unwrap().is_none());
    // Asking for more than is left brings in the rest, then there is no more.
    assert_eq!(load_older(&store, &a, TEST_PASSWORD, "INBOX", 5000).await.unwrap(), 200);
    assert!(store.message(&a, 2).unwrap().unwrap().seen);
    assert_eq!(load_older(&store, &a, TEST_PASSWORD, "INBOX", 100).await.unwrap(), 0);
    assert_eq!(sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap().not_loaded, 0);
}

#[tokio::test]
async fn folders_can_be_made_renamed_and_deleted() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    create_folder(&store, &a, TEST_PASSWORD, "Reisen Ü").await.unwrap();
    let spelled = names::encode("Reisen Ü");
    assert!(server.lock().unwrap().folders.iter().any(|f| f.name == spelled), "sent in the server's spelling");
    let made = store.folders(&a).unwrap().into_iter().find(|f| f.name == spelled).unwrap();
    assert_eq!((made.display.as_str(), made.role), ("Reisen Ü", Role::Other));
    assert!(create_folder(&store, &a, TEST_PASSWORD, "  ").await.is_err());
    assert!(create_folder(&store, &a, TEST_PASSWORD, "Archive").await.is_err(), "it exists already");

    // Mail moved in stays with the folder through a rename.
    store.queue_move(&a, "INBOX", 1, &spelled).unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    sync_folder(&store, &a, TEST_PASSWORD, &spelled).await.unwrap();
    rename_folder(&store, &a, TEST_PASSWORD, &spelled, "Trips").await.unwrap();
    let names_now: Vec<String> = store.folders(&a).unwrap().into_iter().map(|f| f.name).collect();
    assert!(names_now.contains(&"Trips".to_string()) && !names_now.contains(&spelled));
    assert_eq!(store.folder_messages(&a, "Trips", 10).unwrap().len(), 1);

    // The folders the service needs are protected.
    assert!(delete_folder(&store, &a, TEST_PASSWORD, "Sent Messages").await.is_err());
    assert!(rename_folder(&store, &a, TEST_PASSWORD, "INBOX", "Other").await.is_err());
    assert!(delete_folder(&store, &a, TEST_PASSWORD, "Nope").await.is_err());
    delete_folder(&store, &a, TEST_PASSWORD, "Trips").await.unwrap();
    assert!(!server.lock().unwrap().folders.iter().any(|f| f.name == "Trips"));
    assert!(store.folders(&a).unwrap().iter().all(|f| f.name != "Trips"));
    assert!(store.folder_messages(&a, "Trips", 10).unwrap().is_empty());
}

#[tokio::test]
async fn a_whole_folder_can_be_marked_read() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(store.queue_all_seen(&a, "INBOX").unwrap(), 2);
    assert_eq!(store.unread_total().unwrap(), 0);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(server.lock().unwrap().inbox().iter().all(|m| m.has("\\Seen")));
    assert_eq!(store.queue_all_seen(&a, "INBOX").unwrap(), 0);
    let _ = reply;
}
