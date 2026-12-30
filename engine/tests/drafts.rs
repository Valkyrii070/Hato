//! Tests of drafts kept on the server, and of counts for unopened folders.

mod common;

use common::{message, start, start_smtp, Msg, TEST_PASSWORD};
use hato_engine::{
    draft_from_message, sync_folder, sync_inbox, Account, Draft, Security, SmtpSecurity, Store,
};

async fn setup() -> (Store, Account, std::sync::Arc<std::sync::Mutex<common::Server>>) {
    let (imap, server) = start().await;
    let (smtp, _) = start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    store
        .add_account("test", "127.0.0.1", imap, "you", Security::PlainLocalOnly)
        .unwrap();
    let a = store
        .set_smtp("test", "127.0.0.1", smtp, SmtpSecurity::PlainLocalOnly, "you@example.test", "Yoü")
        .unwrap();
    (store, a, server)
}

fn on_server(server: &std::sync::Arc<std::sync::Mutex<common::Server>>) -> Vec<String> {
    server
        .lock()
        .unwrap()
        .folder("Drafts")
        .messages
        .iter()
        .map(|m| String::from_utf8_lossy(&m.raw).to_string())
        .collect()
}

#[tokio::test]
async fn a_draft_is_kept_on_the_server_as_one_copy_through_edits() {
    let (store, a, server) = setup().await;
    let mut d = Draft {
        account: "test".into(),
        to: "sam@example.test, half-typed".into(),
        subject: "Grüße aus Malmö".into(),
        body: "First line.\n\nSecond line with ünïcödé.".into(),
        in_reply_to: Some("3@example.test".into()),
        references: vec!["1@example.test".into(), "3@example.test".into()],
        ..Draft::default()
    };
    // Saving needs no connection.
    d.id = store.save_draft(&d, 100).unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    let copies = on_server(&server);
    assert_eq!(copies.len(), 1);
    assert!(server.lock().unwrap().folder("Drafts").messages[0].has("\\Draft"));
    assert!(copies[0].contains("In-Reply-To: <3@example.test>"));
    assert!(copies[0].contains("References: <1@example.test>"));
    // It reads back as written, in any mail program.
    let seen = store.folder_messages(&a, "Drafts", 10).unwrap();
    assert_eq!(seen[0].subject, "Grüße aus Malmö");
    assert_eq!(seen[0].from_name, "Yoü");
    assert_eq!(store.body_of(&seen[0]).unwrap().unwrap().text.replace("\r\n", "\n").trim(), d.body);
    // Its own copy is not offered back as someone else's draft.
    assert!(store.server_drafts(&a).unwrap().is_empty());
    let first_copy = store.drafts().unwrap()[0].remote_id.clone().unwrap();

    // Nothing changed: nothing is uploaded again.
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert_eq!(store.drafts().unwrap()[0].remote_id.as_deref(), Some(first_copy.as_str()));

    // An edit replaces the copy.
    d.body = "Rewritten.".into();
    store.save_draft(&d, 200).unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    let copies = on_server(&server);
    assert_eq!(copies.len(), 1, "the old copy is gone");
    assert!(!copies[0].contains(&first_copy));
    let seen = store.folder_messages(&a, "Drafts", 10).unwrap();
    assert_eq!(store.body_of(&seen[0]).unwrap().unwrap().text.trim(), "Rewritten.");

    // Discarding removes it from the server too.
    store.delete_draft(d.id).unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(on_server(&server).is_empty());
    assert!(store.folder_messages(&a, "Drafts", 10).unwrap().is_empty());
}

#[tokio::test]
async fn a_draft_from_another_device_can_be_finished_here() {
    let (store, a, server) = setup().await;
    let phone = "From: You <you@example.test>\r\nTo: ingrid@example.test\r\nCc: sam@example.test\r\nSubject: From my phone\r\nDate: Sat, 19 Dec 2026 10:00:00 +0000\r\nMessage-ID: <phone-1@icloud.example>\r\nIn-Reply-To: <3@example.test>\r\nReferences: <3@example.test>\r\n\r\nStarted on the phone.\r\n";
    server.lock().unwrap().folder_mut("Drafts").messages.push(Msg { uid: 70, flags: vec!["\\Draft".into()], raw: phone.as_bytes().to_vec() });
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    let waiting = store.server_drafts(&a).unwrap();
    assert_eq!(waiting.len(), 1);
    let body = store.body_of(&waiting[0]).unwrap().unwrap();
    let mut d = draft_from_message(&waiting[0], &body);
    assert_eq!((d.to.as_str(), d.cc.as_str()), ("ingrid@example.test", "sam@example.test"));
    assert_eq!(d.subject, "From my phone");
    assert_eq!(d.body, "Started on the phone.");
    assert_eq!(d.in_reply_to.as_deref(), Some("3@example.test"));
    assert_eq!(d.origin_id.as_deref(), Some("phone-1@icloud.example"));

    // Continue it here. The phone's original stays until the message is
    // sent, because the copy made here carries no attached files.
    d.body.push_str("\nFinished on the laptop.");
    d.id = store.save_draft(&d, 300).unwrap();
    assert!(store.server_drafts(&a).unwrap().is_empty(), "now it is a draft here, not listed twice");
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    let copies = on_server(&server);
    assert_eq!(copies.len(), 2);
    assert!(copies.iter().any(|c| c.contains("phone-1@icloud.example")));
    assert!(store.server_drafts(&a).unwrap().is_empty());

    // Discarding the copy here leaves the phone's draft alone...
    let other = store.save_draft(&Draft { account: "test".into(), origin_id: Some("phone-1@icloud.example".into()), ..Draft::default() }, 301).unwrap();
    store.delete_draft(other).unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(on_server(&server).iter().any(|c| c.contains("phone-1@icloud.example")));

    // ...and sending clears both.
    store.draft_sent(d.id).unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(on_server(&server).is_empty());
    assert!(store.server_drafts(&a).unwrap().is_empty());
}

#[tokio::test]
async fn unopened_folders_show_what_the_server_counts() {
    let (store, a, server) = setup().await;
    {
        let mut s = server.lock().unwrap();
        s.folder_mut("Projects").messages.push(message(80, "\\Seen", "Kim <kim@example.test>", "One", "Sat, 19 Dec 2026 10:00:00 +0000", "x"));
        s.folder_mut("Projects").messages.push(message(81, "", "Kim <kim@example.test>", "Two", "Sat, 19 Dec 2026 10:00:00 +0000", "x"));
    }
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    let projects = |store: &Store| store.folders(&a).unwrap().into_iter().find(|f| f.name == "Projects").unwrap();
    assert_eq!((projects(&store).total, projects(&store).unread), (2, 1), "known without opening it");
    assert!(store.folder_messages(&a, "Projects", 10).unwrap().is_empty(), "and without downloading it");

    // Once opened, the local copy is what counts, and reading shows at once.
    sync_folder(&store, &a, TEST_PASSWORD, "Projects").await.unwrap();
    store.queue_all_seen(&a, "Projects").unwrap();
    assert_eq!((projects(&store).total, projects(&store).unread), (2, 0));
}
