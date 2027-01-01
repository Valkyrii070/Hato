//! Account lifetimes and cross-account drafts. All mail goes to loopback fakes.
mod common;

use common::{start, start_smtp, TEST_PASSWORD};
use hato_engine::{flush_outbox_due, sync_inbox, Account, Draft, Outgoing, Security, SmtpSecurity, Store};

fn add(store: &Store, name: &str, imap: u16, smtp: u16) -> Account {
    store
        .add_account(name, "127.0.0.1", imap, "you", Security::PlainLocalOnly)
        .unwrap();
    store.set_save_sent(name, false).unwrap();
    store
        .set_smtp(
            name,
            "127.0.0.1",
            smtp,
            SmtpSecurity::PlainLocalOnly,
            "you@example.test",
            "You",
        )
        .unwrap()
}

fn mail() -> Outgoing {
    Outgoing {
        to: vec!["friend@example.test".into()],
        subject: "Private".into(),
        ..Outgoing::default()
    }
}

fn draft(name: &str) -> Draft {
    Draft {
        account: name.into(),
        subject: "For one account only".into(),
        ..Draft::default()
    }
}

#[tokio::test]
async fn old_worker_must_not_send_the_replacement_accounts_messages() {
    let (port, old_mail) = start_smtp().await;
    let (other_port, new_mail) = start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    let old = add(&store, "Work", 9, port);
    store.remove_account("Work").unwrap();
    let new = add(&store, "Work", 9, other_port);
    store.queue_outgoing("Work", &mail(), 5).unwrap();
    let _ = flush_outbox_due(&store, &old, TEST_PASSWORD).await;
    assert!(
        old_mail.lock().unwrap().is_empty(),
        "stale worker delivered via old account"
    );
    assert_ne!(old.id, new.id);
    assert_eq!(flush_outbox_due(&store, &new, TEST_PASSWORD).await.unwrap().sent, 1);
    assert_eq!(new_mail.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn account_cannot_be_removed_while_delivery_is_claimed() {
    let (port, sent) = start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    let account = add(&store, "Work", 9, port);
    store.queue_outgoing("Work", &mail(), 5).unwrap();
    let mut sending = Box::pin(flush_outbox_due(&store, &account, TEST_PASSWORD));
    assert!(futures::poll!(&mut sending).is_pending());
    assert!(store.remove_account("Work").is_err());
    assert_eq!(sending.await.unwrap().sent, 1);
    assert_eq!(sent.lock().unwrap().len(), 1);
    store.remove_account("Work").unwrap();
}

#[test]
fn stale_composer_cannot_park_mail_after_removal() {
    let store = Store::open_in_memory().unwrap();
    add(&store, "Work", 9, 9);
    store.remove_account("Work").unwrap();
    assert!(store
        .queue_composed(&draft("Work"), &mail(), None, 10, Some(100), false)
        .is_err());
    assert!(store.save_draft(&draft("Work"), 10).is_err());
    add(&store, "Work", 9, 9);
    assert!(store.outbox().unwrap().is_empty());
    assert!(store.drafts().unwrap().is_empty());
}

#[test]
fn new_account_does_not_adopt_unowned_scheduled_mail_or_drafts() {
    let store = Store::open_in_memory().unwrap();
    store.queue_outgoing_at("Work", &mail(), 5, Some(100)).unwrap();
    store.save_draft(&draft("Work"), 5).unwrap();
    assert!(store
        .add_account("Work", "127.0.0.1", 9, "you", Security::PlainLocalOnly)
        .is_err());
    assert_eq!(store.outbox().unwrap()[0].send_at, Some(100));
    assert_eq!(store.drafts().unwrap().len(), 1);
}

#[tokio::test]
async fn blank_account_must_not_upload_other_accounts_private_drafts() {
    let (port, server) = start().await;
    let path = std::env::temp_dir().join(format!("hato-accounts-{}-{port}.db", std::process::id()));
    let store = Store::open(&path).unwrap();
    add(&store, "Work", 9, 9);
    store.save_draft(&draft("Work"), 10).unwrap();
    assert!(store
        .add_account("", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .is_err());
    // Simulate a blank name already stored by an earlier release.
    add(&store, "Legacy", port, 9);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE account SET name='' WHERE name='Legacy'", [])
        .unwrap();
    let blank = store.account("").unwrap().unwrap();
    sync_inbox(&store, &blank, TEST_PASSWORD).await.unwrap();
    assert!(server.lock().unwrap().folder("Drafts").messages.is_empty());
    assert!(store.drafts().unwrap()[0].remote_id.is_none());
    drop(store);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn changing_draft_account_keeps_remote_cleanup_with_the_original_owner() {
    let (port_a, server_a) = start().await;
    let (port_b, server_b) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = add(&store, "Work", port_a, 9);
    let b = add(&store, "Personal", port_b, 9);
    let mut d = draft("Work");
    d.origin_id = Some("phone@example.test".into());
    d.id = store.save_draft(&d, 10).unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    // A matching Message-ID in another mailbox does not confer ownership.
    let mut copy = server_a.lock().unwrap().folder("Drafts").messages[0].clone();
    copy.uid = 42;
    server_b.lock().unwrap().folder_mut("Drafts").messages.push(copy);
    d.account = "Personal".into();
    d.subject = "Moved".into();
    store.save_draft(&d, 11).unwrap();
    sync_inbox(&store, &b, TEST_PASSWORD).await.unwrap();
    assert_eq!(
        server_b.lock().unwrap().folder("Drafts").messages.len(),
        2,
        "deleted other account's copy"
    );
    assert_eq!(store.drafts().unwrap()[0].origin_id, None);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    assert!(server_a.lock().unwrap().folder("Drafts").messages.is_empty());
}

#[tokio::test]
async fn quoted_recipient_names_and_blind_copies_are_delivered_as_single_mailboxes() {
    let (port, sent) = start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    let account = add(&store, "Work", 9, port);
    let mut message = mail();
    message.to = vec![r#""García, Ana" <ana@example.test>"#.into()];
    message.bcc = vec!["Other Person <hidden@example.test>".into()];
    store.queue_outgoing("Work", &message, 10).unwrap();
    assert_eq!(flush_outbox_due(&store, &account, TEST_PASSWORD).await.unwrap().sent, 1);
    let sent = sent.lock().unwrap();
    assert_eq!(sent[0].recipients.len(), 2);
    assert!(sent[0].recipients[0].contains("ana@example.test"));
    assert!(sent[0].recipients[1].contains("hidden@example.test"));
    assert!(!sent[0].data.contains("hidden@example.test"));
}

#[test]
fn a_newline_in_one_recipient_must_not_turn_into_two_after_reopen() {
    let store = Store::open_in_memory().unwrap();
    add(&store, "Work", 9, 9);
    let mut message = mail();
    message.to = vec!["first@example.test\nsecond@example.test".into()];
    assert!(store.queue_outgoing("Work", &message, 10).is_err());
    assert!(store.outbox().unwrap().is_empty());
}

#[test]
fn switching_to_a_removed_sender_preserves_the_original_parked_item() {
    let store = Store::open_in_memory().unwrap();
    add(&store, "Work", 9, 9);
    add(&store, "Home", 9, 9);
    let id = store.queue_outgoing_at("Work", &mail(), 5, Some(800)).unwrap();
    let original = store.outbox().unwrap().remove(0);
    store.pause_outgoing_edit(&original, 10).unwrap();
    assert!(store.has_unsent_mail("Work").unwrap());
    assert!(!store.has_unsent_mail("Home").unwrap());
    store.remove_account("Home").unwrap();
    let mut edited = mail();
    edited.subject = "This must not replace the original".into();
    assert!(store.replace_outgoing(id, "Home", &edited, 20).is_err());
    let preserved = store.outbox().unwrap().remove(0);
    assert_eq!(preserved.account, "Work");
    assert_eq!(preserved.send_at, Some(800));
    assert_eq!(preserved.message, original.message);
    assert_eq!(store.due_outbox_count(900).unwrap(), 0);
    store.resume_outgoing_edit(id).unwrap();
    assert_eq!(store.due_outbox_count(900).unwrap(), 1);
}

#[tokio::test]
async fn old_imap_session_cannot_upload_the_replacement_accounts_drafts() {
    let (port, old_mail) = start().await;
    let (other_port, new_mail) = start().await;
    let store = Store::open_in_memory().unwrap();
    let old = add(&store, "Work", port, 9);
    store.remove_account("Work").unwrap();
    let new = add(&store, "Work", other_port, 9);
    store.save_draft(&draft("Work"), 10).unwrap();
    let _ = sync_inbox(&store, &old, TEST_PASSWORD).await;
    assert!(old_mail.lock().unwrap().folder("Drafts").messages.is_empty());
    assert!(store.drafts().unwrap()[0].remote_id.is_none());
    sync_inbox(&store, &new, TEST_PASSWORD).await.unwrap();
    assert_eq!(new_mail.lock().unwrap().folder("Drafts").messages.len(), 1);
}

#[test]
fn account_removal_rechecks_what_the_confirmation_covered() {
    let store = Store::open_in_memory().unwrap();
    let work = add(&store, "Work", 9, 9);
    assert!(!store.has_unsent_mail("Work").unwrap());
    // A draft arrives after opening a dialog without an unsent-mail warning.
    let draft_id = store.save_draft(&draft("Work"), 5).unwrap();
    assert!(store.remove_account_checked(&work, false).is_err());
    assert_eq!(store.drafts().unwrap()[0].id, draft_id);
    store.delete_draft(draft_id).unwrap();
    let scheduled = store.queue_outgoing_at("Work", &mail(), 20, Some(500)).unwrap();
    assert!(store.remove_account_checked(&work, false).is_err());
    assert_eq!(store.outbox().unwrap()[0].id, scheduled);
    store.remove_account_checked(&work, true).unwrap();
    // An old confirmation cannot delete a replacement even if it warned.
    let replacement = add(&store, "Work", 9, 9);
    assert!(store.remove_account_checked(&work, true).is_err());
    assert_eq!(store.account("Work").unwrap().unwrap().id, replacement.id);
    store.remove_account_checked(&replacement, false).unwrap();
}
