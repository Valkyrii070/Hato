//! Tests of writing mail: attachments, Reply All, Forward, drafts, and
//! signing in with an access token.

mod common;

use common::{start, start_smtp, TEST_PASSWORD, TEST_TOKEN};
use hato_engine::{
    attachment_data, attachments, check_sign_in, recipients, send_message, sync_inbox, Account,
    Attachment, Draft, Error, Outgoing, Recipients, Security, SmtpSecurity, Store,
};

async fn account_with_sending(imap: u16, smtp: u16) -> (Store, Account) {
    let store = Store::open_in_memory().unwrap();
    store
        .add_account("test", "127.0.0.1", imap, "you", Security::PlainLocalOnly)
        .unwrap();
    let account = store
        .set_smtp("test", "127.0.0.1", smtp, SmtpSecurity::PlainLocalOnly, "you@example.test", "You")
        .unwrap();
    (store, account)
}

#[tokio::test]
async fn an_attachment_is_sent_and_can_be_read_back() {
    let (imap, server) = start().await;
    let (smtp, outbox) = start_smtp().await;
    let (_store, account) = account_with_sending(imap, smtp).await;

    let data: Vec<u8> = (0..=255u8).cycle().take(5000).collect();
    let out = Outgoing {
        to: vec!["sam@example.test".into()],
        subject: "The plan".into(),
        body: "Attached.".into(),
        attachments: vec![Attachment {
            name: "plan.bin".into(),
            mime: "application/octet-stream".into(),
            data: data.clone(),
        }],
        ..Outgoing::default()
    };
    send_message(&account, TEST_PASSWORD, &out).await.unwrap();
    assert_eq!(outbox.lock().unwrap().len(), 1);

    // The copy saved in Sent is the message as it went out.
    let raw = server.lock().unwrap().folder("Sent Messages").messages[0].raw.clone();
    let found = attachments(&raw);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name, "plan.bin");
    assert_eq!(found[0].size, 5000);
    assert_eq!(attachment_data(&raw, 0).unwrap(), data);
    assert!(attachment_data(&raw, 1).is_none());
    assert_eq!(recipients(&raw).to, vec!["sam@example.test".to_string()]);
}

#[tokio::test]
async fn reply_all_includes_everyone_once_and_leaves_me_out() {
    let (imap, _server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", imap, "you", Security::PlainLocalOnly)
        .unwrap();
    sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    let original = store.message(&account, 3).unwrap().unwrap();

    let sent_to = Recipients {
        to: vec!["You@Example.test".into(), "sam@example.test".into()],
        cc: vec!["kim@example.test".into(), "sam@example.test".into(), original.from_addr.clone()],
    };
    let out = Outgoing::reply_all(&original, &sent_to, "you@example.test", "ok");
    assert_eq!(out.to, vec![original.from_addr.clone(), "sam@example.test".to_string()]);
    assert_eq!(out.cc, vec!["kim@example.test".to_string()]);
    assert!(out.subject.starts_with("Re: "));
    assert_eq!(out.in_reply_to, original.message_id);

    let fwd = Outgoing::forward(&original, "see below");
    assert!(fwd.subject.starts_with("Fwd: "));
    assert!(fwd.to.is_empty() && fwd.in_reply_to.is_none());
    let again = Outgoing::forward(&hato_engine::MessageSummary { subject: fwd.subject.clone(), ..original }, "");
    assert_eq!(again.subject, fwd.subject, "Fwd: is added once");
}

#[test]
fn drafts_are_saved_changed_and_deleted() {
    let store = Store::open_in_memory().unwrap();
    let mut d = Draft {
        account: "test".into(),
        to: "sam@example.test".into(),
        subject: "Hello".into(),
        body: "First".into(),
        ..Draft::default()
    };
    d.id = store.save_draft(&d, 100).unwrap();
    assert!(d.id > 0);
    d.body = "Second".into();
    assert_eq!(store.save_draft(&d, 200).unwrap(), d.id);
    let other = store.save_draft(&Draft { account: "test".into(), ..Draft::default() }, 150).unwrap();

    let all = store.drafts().unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].body, "Second", "most recently changed first");
    assert_eq!(all[0].updated, 200);
    store.delete_draft(d.id).unwrap();
    assert_eq!(store.drafts().unwrap().iter().map(|d| d.id).collect::<Vec<_>>(), vec![other]);
}

#[tokio::test]
async fn an_access_token_signs_in_and_a_wrong_one_is_refused() {
    let (imap, _server) = start().await;
    let (smtp, outbox) = start_smtp().await;
    let (store, _) = account_with_sending(imap, smtp).await;
    let account = store.set_oauth("test", true).unwrap();
    assert!(account.oauth);

    check_sign_in(&account, TEST_TOKEN).await.unwrap();
    let report = sync_inbox(&store, &account, TEST_TOKEN).await.unwrap();
    assert_eq!(report.added, 3);
    let err = check_sign_in(&account, "expired").await.unwrap_err();
    assert!(matches!(err, Error::SignIn(_)), "{err}");

    let out = Outgoing { to: vec!["sam@example.test".into()], subject: "Hi".into(), ..Outgoing::default() };
    send_message(&account, TEST_TOKEN, &out).await.unwrap();
    assert_eq!(outbox.lock().unwrap()[0].auth, "XOAUTH2");

    // With a password account the ordinary sign-in is used.
    let plain = store.set_oauth("test", false).unwrap();
    check_sign_in(&plain, TEST_PASSWORD).await.unwrap();
    assert!(check_sign_in(&plain, "wrong").await.is_err());
}

#[tokio::test]
async fn removing_an_account_removes_its_mail_from_this_computer_only() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", imap, "you", Security::PlainLocalOnly)
        .unwrap();
    sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    store.save_draft(&Draft { account: "test".into(), ..Draft::default() }, 1).unwrap();
    assert_eq!(store.search("cabin", 10).unwrap().len(), 1);

    store.remove_account("test").unwrap();
    assert!(store.accounts().unwrap().is_empty());
    assert!(store.all_inboxes(10).unwrap().is_empty());
    assert!(store.search("cabin", 10).unwrap().is_empty());
    assert!(store.drafts().unwrap().is_empty());
    assert_eq!(server.lock().unwrap().inbox().len(), 3, "the server keeps its mail");
    assert!(store.remove_account("test").is_err());
}
