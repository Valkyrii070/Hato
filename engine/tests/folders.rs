//! Tests of folders beyond the inbox, the outbox, instant delivery,
//! signatures and contacts.

mod common;

use common::{message, reply, start, start_smtp, TEST_PASSWORD};
use hato_engine::{
    flush_outbox, sync_folder, sync_inbox, wait_for_change, Account, Action, Attachment, Outgoing, Role,
    Security, SmtpSecurity, Store,
};
use std::time::Duration;

fn account(store: &Store, imap: u16) -> Account {
    store
        .add_account("test", "127.0.0.1", imap, "you", Security::PlainLocalOnly)
        .unwrap()
}

#[tokio::test]
async fn folders_are_listed_and_your_replies_join_the_conversation() {
    let (imap, server) = start().await;
    server.lock().unwrap().folder_mut("Sent Messages").messages.push({
        let mut m = reply(50, "\\Seen", "You <you@example.test>", "Re: Cabin weekend, final plan",
            "Fri, 18 Dec 2026 12:00:00 -0600", "Count me in.", &[3]);
        m.raw = String::from_utf8(m.raw).unwrap().replace("To: You <you@example.test>", "To: ingrid@example.test").into_bytes();
        m
    });
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    let report = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(report.added, 3, "the report describes the inbox only");

    let folders = store.folders(&a).unwrap();
    let roles: Vec<(String, Role)> = folders.iter().map(|f| (f.name.clone(), f.role)).collect();
    assert_eq!(roles[0], ("INBOX".to_string(), Role::Inbox));
    assert!(roles.contains(&("Sent Messages".to_string(), Role::Sent)));
    assert!(roles.contains(&("Archive".to_string(), Role::Archive)));
    assert!(roles.contains(&("Deleted Messages".to_string(), Role::Trash)));
    assert_eq!(store.folder_with_role(&a, Role::Sent).unwrap().as_deref(), Some("Sent Messages"));

    // The Sent folder came along, and the reply sits in the conversation.
    let sent = store.folder_messages(&a, "Sent Messages", 10).unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to, "ingrid@example.test");
    assert_eq!(sent[0].folder, "Sent Messages");
    let original = store.message(&a, 3).unwrap().unwrap();
    let thread = store.conversation(&a, &original.thread_key).unwrap();
    assert_eq!(thread.iter().map(|m| (m.folder.as_str(), m.uid)).collect::<Vec<_>>(),
        vec![("INBOX", 3), ("Sent Messages", 50)]);
    assert_eq!(store.body_of(&thread[1]).unwrap().unwrap().text.trim(), "Count me in.");
    // The inbox list itself is unchanged.
    assert_eq!(store.all_inboxes(10).unwrap().len(), 3);
}

#[tokio::test]
async fn mail_can_be_moved_between_folders_and_changed_outside_the_inbox() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    // Inbox -> Archive, queued offline.
    store.queue_move(&a, "INBOX", 2, "Archive").unwrap();
    assert!(store.message(&a, 2).unwrap().is_none());
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    {
        let mut s = server.lock().unwrap();
        assert_eq!(s.inbox().len(), 2);
        assert_eq!(s.folder("Archive").messages.len(), 1);
    }

    // Open the Archive folder, flag the message there, then move it back.
    let r = sync_folder(&store, &a, TEST_PASSWORD, "Archive").await.unwrap();
    assert_eq!(r.added, 1);
    let archived = store.folder_messages(&a, "Archive", 10).unwrap();
    assert_eq!(archived[0].subject, "Re: Build fails on the new runner");
    store.queue_in(&a, "Archive", Action::SetFlagged { uid: archived[0].uid, flagged: true }).unwrap();
    // A sync of the inbox also carries out what is queued elsewhere.
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(server.lock().unwrap().folder("Archive").messages[0].has("\\Flagged"));
    store.queue_move(&a, "Archive", archived[0].uid, "INBOX").unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(server.lock().unwrap().inbox().len(), 3);
    assert!(server.lock().unwrap().folder("Archive").messages.is_empty());
    assert_eq!(store.all_inboxes(10).unwrap().len(), 3);

    // A move to a folder that does not exist is refused and undone.
    store.queue_move(&a, "INBOX", 1, "No Such Folder").unwrap();
    let r = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(r.actions_failed, 1);
    assert!(store.message(&a, 1).unwrap().is_some(), "the message is back");
    assert!(store.queue_move(&a, "INBOX", 999, "Archive").is_err());
}

#[tokio::test]
async fn the_outbox_holds_mail_until_the_server_can_be_reached() {
    let (imap, _server) = start().await;
    let store = Store::open_in_memory().unwrap();
    account(&store, imap);
    // Nothing is listening on this port: the same as being offline.
    let offline = store
        .set_smtp("test", "127.0.0.1", 9, SmtpSecurity::PlainLocalOnly, "you@example.test", "You")
        .unwrap();
    let out = Outgoing {
        to: vec!["sam@example.test".into(), "kim@example.test".into()],
        cc: vec!["ingrid@example.test".into()],
        subject: "Later".into(),
        body: "Sent when back online.".into(),
        in_reply_to: Some("3@example.test".into()),
        references: vec![],
        bcc: vec![],
        html: None,
        attachments: vec![Attachment { name: "a.bin".into(), mime: "application/octet-stream".into(), data: vec![0, 1, 2, 255] }],
        ..Outgoing::default()
    };
    let id = store.queue_outgoing("test", &out, 100).unwrap();
    store.queue_outgoing("test", &Outgoing { to: vec!["sam@example.test".into()], subject: "Second".into(), ..Outgoing::default() }, 101).unwrap();

    let r = flush_outbox(&store, &offline, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.sent, r.refused, r.waiting), (0, 0, 2));
    let waiting = store.outbox().unwrap();
    assert_eq!(waiting.len(), 2);
    assert_eq!(waiting[0].id, id);
    assert_eq!(waiting[0].message.to, out.to);
    assert_eq!(waiting[0].message.cc, out.cc);
    assert_eq!(waiting[0].message.attachments[0].data, vec![0, 1, 2, 255]);
    assert!(waiting[0].error.is_none());

    // Back online.
    let (smtp, sent) = start_smtp().await;
    let online = store
        .set_smtp("test", "127.0.0.1", smtp, SmtpSecurity::PlainLocalOnly, "you@example.test", "You")
        .unwrap();
    let r = flush_outbox(&store, &online, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.sent, r.refused, r.waiting), (2, 0, 0));
    assert!(store.outbox().unwrap().is_empty());
    {
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(sent[0].data.contains("Subject: Later") && sent[0].data.contains("a.bin"));
        assert_eq!(sent[0].recipients.len(), 3);
        assert!(sent[1].data.contains("Subject: Second"), "oldest first");
    }

    // A message that can never be sent stays, with the reason.
    store.queue_outgoing("test", &Outgoing { to: vec!["not an address".into()], ..Outgoing::default() }, 102).unwrap();
    let r = flush_outbox(&store, &online, TEST_PASSWORD).await.unwrap();
    assert_eq!((r.sent, r.refused, r.waiting), (0, 1, 0));
    let left = store.outbox().unwrap();
    assert!(left[0].error.as_deref().unwrap().contains("not a valid email address"));
    store.remove_outgoing(left[0].id).unwrap();
    assert!(store.outbox().unwrap().is_empty());
}

#[tokio::test]
async fn new_mail_is_announced_while_waiting() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);

    // Nothing happens: the wait ends by itself.
    let started = std::time::Instant::now();
    assert!(!wait_for_change(&a, TEST_PASSWORD, Duration::from_millis(300)).await.unwrap());
    assert!(started.elapsed() >= Duration::from_millis(280));

    // Mail arrives during the wait: it returns at once, long before the limit.
    // Under load a fixed delay could inject mail before the server entered
    // IDLE, making the new message part of the initial snapshot.
    let (ready, idling) = tokio::sync::oneshot::channel();
    server.lock().unwrap().idle_ready = Some(ready);
    let server2 = server.clone();
    let arrive = tokio::spawn(async move {
        idling.await.unwrap();
        let mut s = server2.lock().unwrap();
        let uid = s.next_uid;
        s.next_uid += 1;
        s.inbox().push(message(uid, "", "Kim <kim@example.test>", "Just now", "Sat, 19 Dec 2026 10:00:00 +0000", "Hello"));
    });
    let started = std::time::Instant::now();
    assert!(wait_for_change(&a, TEST_PASSWORD, Duration::from_secs(20)).await.unwrap());
    assert!(started.elapsed() < Duration::from_secs(5));
    arrive.await.unwrap();
    assert_eq!(sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap().added, 4);

    // A wrong password is a sign-in error, and a server without the
    // feature says so, so the caller can fall back to checking on a timer.
    assert!(matches!(
        wait_for_change(&a, "wrong", Duration::from_millis(100)).await,
        Err(hato_engine::Error::SignIn(_))
    ));
    server.lock().unwrap().has_idle = false;
    assert!(wait_for_change(&a, TEST_PASSWORD, Duration::from_millis(100)).await.is_err());
}

#[tokio::test]
async fn signatures_are_kept_and_contacts_are_suggested() {
    let (imap, server) = start().await;
    let (smtp, _) = start_smtp().await;
    server.lock().unwrap().folder_mut("Sent Messages").messages.push({
        let mut m = message(60, "\\Seen", "You <you@example.test>", "Hi", "Fri, 18 Dec 2026 12:00:00 -0600", "x");
        m.raw = String::from_utf8(m.raw).unwrap().replace("To: You <you@example.test>", "To: jonas@example.test, mara@example.org").into_bytes();
        m
    });
    let store = Store::open_in_memory().unwrap();
    account(&store, imap);
    let a = store
        .set_smtp("test", "127.0.0.1", smtp, SmtpSecurity::PlainLocalOnly, "you@example.test", "You")
        .unwrap();
    assert_eq!(a.signature, "");
    store.set_signature("test", "Best,\nYou\n").unwrap();
    assert_eq!(store.account("test").unwrap().unwrap().signature, "Best,\nYou");
    assert!(store.set_signature("nobody", "x").is_err());

    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    let names = |typed: &str| -> Vec<(String, String)> {
        store.contacts(typed, 5).unwrap().into_iter().map(|c| (c.name, c.address)).collect()
    };
    // Someone written to comes first, with the name learned from their mail.
    assert_eq!(names("j")[0], ("Jonas Weber".to_string(), "jonas@example.test".to_string()));
    // By first name, last name or address, in any letter case.
    assert_eq!(names("WEB")[0].1, "jonas@example.test");
    assert_eq!(names("mateo@")[0].1, "mateo@example.test");
    // Someone only ever written to, who has no name yet.
    assert_eq!(names("mara"), vec![(String::new(), "mara@example.org".to_string())]);
    // Never yourself, and nothing for nothing typed.
    assert!(names("you").is_empty());
    assert!(names("  ").is_empty());
    assert!(names("zzz").is_empty());
}
