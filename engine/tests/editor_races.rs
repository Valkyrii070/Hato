//! Two independent editors sharing the same on-disk mailbox.
use hato_engine::{Attachment, Draft, Outgoing, Store};

struct Mailbox(std::path::PathBuf);

impl Mailbox {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("hato-races-{}-{name}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn open(&self) -> Store {
        Store::open(&self.0.join("mail.db")).unwrap()
    }
}

impl Drop for Mailbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn draft() -> Draft {
    Draft {
        account: "Work".into(),
        ..Draft::default()
    }
}

fn message(byte: u8) -> Outgoing {
    Outgoing {
        to: vec!["person@example.test".into()],
        attachments: vec![Attachment {
            name: "report.bin".into(),
            mime: "application/octet-stream".into(),
            data: vec![byte],
        }],
        ..Outgoing::default()
    }
}

#[test]
fn older_editor_cannot_overwrite_an_attachment_changed_in_the_same_second() {
    let db = Mailbox::new("save");
    let first = db.open();
    let second = db.open();
    let id = first
        .save_draft_with_attachments(&draft(), &message(1).attachments, 10)
        .unwrap();
    let mut stale = first.drafts().unwrap().remove(0);
    let current = second.drafts().unwrap().remove(0);
    second
        .save_draft_with_attachments(&current, &message(2).attachments, 10)
        .unwrap();
    assert!(first.draft_files_for_edit(&stale).is_err());
    assert!(first.discard_draft(&stale).is_err());
    stale.body = "Late autosave".into();
    assert!(first
        .save_draft_with_attachments(&stale, &message(1).attachments, 10)
        .is_err());
    assert_eq!(first.draft_attachments(id).unwrap(), message(2).attachments);
}

#[test]
fn older_editor_cannot_queue_the_previous_version_and_destroy_the_latest_one() {
    let db = Mailbox::new("send");
    let first = db.open();
    let second = db.open();
    let id = first
        .save_draft_with_attachments(&draft(), &message(1).attachments, 10)
        .unwrap();
    let stale = first.drafts().unwrap().remove(0);
    let current = second.drafts().unwrap().remove(0);
    second
        .save_draft_with_attachments(&current, &message(2).attachments, 10)
        .unwrap();
    assert!(first
        .queue_composed(&stale, &message(1), None, 10, None, false)
        .is_err());
    assert_eq!(first.outbox_count().unwrap(), 0);
    assert_eq!(first.draft_attachments(id).unwrap(), message(2).attachments);
}

#[test]
fn pending_undo_timer_cannot_release_mail_reopened_for_editing() {
    let db = Mailbox::new("undo");
    let first = db.open();
    let second = db.open();
    let id = first
        .queue_composed(&draft(), &message(1), None, 10, None, true)
        .unwrap();
    let pending = second.outbox().unwrap().remove(0);
    second.pause_outgoing_edit(&pending, 11).unwrap();
    assert!(first.finish_send_delay(id).is_err());
    assert!(first.undo_send(id, 11).is_err());
    assert_eq!(second.due_outbox_count(12).unwrap(), 0);
    assert_eq!(second.outbox().unwrap()[0].message, message(1));
}

#[test]
fn first_editor_cannot_resume_or_replace_mail_reopened_by_another_editor() {
    let db = Mailbox::new("recover");
    let first = db.open();
    let second = db.open();
    let id = first
        .queue_outgoing_at("Work", &message(1), 10, Some(50))
        .unwrap();
    let pending = first.outbox().unwrap().remove(0);
    first.pause_outgoing_edit(&pending, 11).unwrap();
    let paused = second.outbox().unwrap().remove(0);
    let active_id = second.pause_outgoing_edit(&paused, 12).unwrap();
    assert!(second.outgoing_edit_is_current(active_id).unwrap());
    assert!(!first.outgoing_edit_is_current(id).unwrap());
    assert!(first.resume_outgoing_edit(id).is_err());
    assert!(first.replace_outgoing(id, "Work", &message(3), 15).is_err());
    assert!(first.remove_outgoing(id).is_err());
    assert_eq!(second.due_outbox_count(51).unwrap(), 0);
    let recovered = second.outbox().unwrap().remove(0);
    assert_eq!(recovered.message, message(1));
    assert_eq!(recovered.send_at, Some(50));
    second
        .replace_outgoing(recovered.id, "Work", &message(2), 16)
        .unwrap();
    assert_eq!(second.due_outbox_count(49).unwrap(), 0);
    assert_eq!(second.due_outbox_count(50).unwrap(), 1);
    assert_eq!(first.outbox().unwrap()[0].message, message(2));
}

#[test]
fn server_draft_queued_twice_before_sync_adds_only_one_message() {
    let db = Mailbox::new("remote");
    let first = db.open();
    let second = db.open();
    let remote = Draft {
        origin_id: Some("phone@example.test".into()),
        ..draft()
    };
    first
        .queue_composed(&remote, &message(1), None, 10, None, false)
        .unwrap();
    assert!(second
        .queue_composed(&remote, &message(2), None, 10, None, false)
        .is_err());
    assert_eq!(first.outbox_count().unwrap(), 1);
}

mod common;

fn sender(store: &Store, port: u16, address: &str) -> hato_engine::Account {
    store
        .set_smtp(
            "Work",
            "127.0.0.1",
            port,
            hato_engine::SmtpSecurity::PlainLocalOnly,
            address,
            "Sender",
        )
        .unwrap()
}

fn add_account(store: &Store) {
    store
        .add_account(
            "Work",
            "127.0.0.1",
            9,
            "you",
            hato_engine::Security::PlainLocalOnly,
        )
        .unwrap();
    store.set_save_sent("Work", false).unwrap();
}

#[tokio::test]
async fn an_old_smtp_worker_cannot_claim_new_mail_after_settings_change() {
    let db = Mailbox::new("worker");
    let worker = db.open();
    let editor = db.open();
    let (old_port, old_mail) = common::start_smtp().await;
    let (new_port, new_mail) = common::start_smtp().await;
    add_account(&editor);
    let old = sender(&editor, old_port, "me@example.test");
    let new = sender(&editor, new_port, "me@example.test");
    editor.queue_outgoing("Work", &message(7), 10).unwrap();
    let _ = hato_engine::flush_outbox_due(&worker, &old, common::TEST_PASSWORD).await;
    assert!(old_mail.lock().unwrap().is_empty());
    assert_eq!(editor.due_outbox_count(15).unwrap(), 1);
    hato_engine::flush_outbox_due(&worker, &new, common::TEST_PASSWORD)
        .await
        .unwrap();
    assert_eq!(new_mail.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn changed_primary_and_removed_alias_require_review_before_delivery() {
    let db = Mailbox::new("identity");
    let worker = db.open();
    let editor = db.open();
    let (port, sent) = common::start_smtp().await;
    add_account(&editor);
    sender(&editor, port, "old@example.test");
    editor
        .add_alias("Work", "alias@example.test", "Club", "")
        .unwrap();
    editor.queue_outgoing("Work", &message(1), 10).unwrap();
    let mut alias = message(2);
    alias.from_addr = Some("alias@example.test".into());
    editor.queue_outgoing("Work", &alias, 10).unwrap();
    editor.remove_alias("Work", "alias@example.test").unwrap();
    let new = sender(&editor, port, "new@example.test");
    let report = hato_engine::flush_outbox_due(&worker, &new, common::TEST_PASSWORD)
        .await
        .unwrap();
    assert_eq!(report.refused, 2, "the UI must warn about blocked delivery");
    assert_eq!(report.waiting, 0);
    assert!(sent.lock().unwrap().is_empty());
    assert_eq!(editor.due_outbox_count(20).unwrap(), 0);
    let held = editor.outbox().unwrap();
    assert_eq!(held.len(), 2);
    assert!(held.iter().all(|m| m.error.is_some()));
    assert_eq!(
        held[0].message.from_addr.as_deref(),
        Some("old@example.test")
    );
    assert_eq!(held[1].message.from_addr, alias.from_addr);
}

#[tokio::test]
async fn stale_phone_draft_cannot_be_sent_again_after_sync_cleanup() {
    let db = Mailbox::new("after-sync");
    let first = db.open();
    let second = db.open();
    let (imap, server) = common::start().await;
    first
        .add_account(
            "Work",
            "127.0.0.1",
            imap,
            "you",
            hato_engine::Security::PlainLocalOnly,
        )
        .unwrap();
    let account = sender(&first, 9, "me@example.test");
    server
        .lock()
        .unwrap()
        .folder_mut("Drafts")
        .messages
        .push(common::message(
            70,
            "\\Draft",
            "Me <me@example.test>",
            "From phone",
            "Sat, 19 Dec 2026 10:00:00 +0000",
            "Started on phone",
        ));
    hato_engine::sync_inbox(&first, &account, common::TEST_PASSWORD)
        .await
        .unwrap();
    let m = second.server_drafts(&account).unwrap().remove(0);
    let remote = hato_engine::draft_from_message(&m, &second.body_of(&m).unwrap().unwrap());
    first
        .queue_composed(&remote, &message(1), None, 10, Some(4_102_444_800), false)
        .unwrap();
    hato_engine::sync_inbox(&first, &account, common::TEST_PASSWORD)
        .await
        .unwrap();
    assert!(server.lock().unwrap().folder("Drafts").messages.is_empty());
    assert!(second
        .queue_composed(&remote, &message(1), None, 11, None, false)
        .is_err());
    assert_eq!(first.outbox_count().unwrap(), 1);
}
