//! Recovery and ownership across the composer, Drafts and the Outbox.
//! These tests use disposable local stores and never contact mail servers.

use hato_engine::{Attachment, Draft, Outgoing, Store};
use rusqlite::Connection;
use std::path::PathBuf;

struct TestDb(PathBuf);

impl TestDb {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "hato-compose-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn open(&self) -> Store {
        Store::open(&self.0.join("mail.db")).unwrap()
    }

    fn sql(&self, statement: &str) {
        Connection::open(self.0.join("mail.db"))
            .unwrap()
            .execute_batch(statement)
            .unwrap();
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn letter() -> Outgoing {
    Outgoing {
        from_addr: Some("club@example.test".into()),
        to: vec!["one@example.test".into(), "two@example.test".into()],
        cc: vec!["cc@example.test".into()],
        bcc: vec!["private@example.test".into()],
        subject: "Weekend plans".into(),
        body: "See you then".into(),
        html: Some("<b>See you then</b>".into()),
        in_reply_to: Some("most-recent@example.test".into()),
        references: vec![
            "first@example.test".into(),
            "most-recent@example.test".into(),
        ],
        attachments: vec![Attachment {
            name: "image.bin".into(),
            mime: "application/octet-stream".into(),
            data: vec![1, 0, 255],
        }],
        ..Outgoing::default()
    }
}

fn draft() -> Draft {
    Draft {
        account: "Personal".into(),
        subject: "Earlier version".into(),
        ..Draft::default()
    }
}

#[test]
fn edit_hold_blocks_delivery_and_rejects_a_stale_snapshot() {
    let db = TestDb::new();
    let store = db.open();
    let sync = db.open();
    let mut msg = letter();
    let id = store.queue_outgoing("Personal", &msg, 10).unwrap();
    let stale = store.outbox().unwrap().remove(0);

    // An edit made in the same second only changed the attachment bytes.
    msg.attachments[0].data[0] = 42;
    store.replace_outgoing(id, "Personal", &msg, 10).unwrap();
    assert!(store.pause_outgoing_edit(&stale, 11).is_err());
    assert_eq!(sync.due_outbox_count(11).unwrap(), 1);

    let current = store.outbox().unwrap().remove(0);
    store.pause_outgoing_edit(&current, 12).unwrap();
    assert_eq!(sync.due_outbox_count(13).unwrap(), 0);
    assert!(sync.finish_send_delay(current.id).is_err());
    assert!(sync.pause_outgoing_edit(&current, 13).is_err());
    store.resume_outgoing_edit(current.id).unwrap();
    assert_eq!(sync.due_outbox_count(14).unwrap(), 1);
    assert_eq!(sync.outbox().unwrap()[0].message, msg);
    store.remove_outgoing(current.id).unwrap();
    assert!(store.pause_outgoing_edit(&current, 15).is_err());
}

#[test]
fn interrupted_edit_stays_paused_until_explicit_reschedule() {
    let db = TestDb::new();
    let store = db.open();
    let d = draft();
    let mut msg = letter();
    let id = store
        .queue_composed(&d, &msg, None, 10, Some(20), false)
        .unwrap();
    store
        .pause_outgoing_edit(&store.outbox().unwrap()[0], 11)
        .unwrap();
    drop(store);

    // The original delivery time passed while the editor was closed.
    let reopened = db.open();
    assert_eq!(reopened.due_outbox_count(30).unwrap(), 0);
    assert!(reopened.outbox().unwrap()[0].error.is_some());
    msg.subject = "Revised".into();
    msg.attachments[0].data.reverse();
    let revision = reopened
        .queue_composed(&d, &msg, Some(id), 31, Some(60), false)
        .unwrap();
    let queue = reopened.outbox().unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].id, revision);
    assert_eq!(queue[0].message, msg);
    assert!(queue[0].error.is_none());
    assert_eq!(reopened.due_outbox_count(59).unwrap(), 0);
    assert_eq!(reopened.due_outbox_count(60).unwrap(), 1);
}

#[test]
fn queue_failure_keeps_the_draft_and_success_retires_it_atomically() {
    let db = TestDb::new();
    let store = db.open();
    let mut d = draft();
    let msg = letter();
    d.id = store
        .save_draft_with_attachments(&d, &msg.attachments, 10)
        .unwrap();

    // Fail after the outgoing row and file have already been inserted.
    db.sql("CREATE TRIGGER block_retire BEFORE DELETE ON draft BEGIN SELECT RAISE(ABORT, 'failure'); END;");
    assert!(store
        .queue_composed(&d, &msg, None, 11, Some(100), false)
        .is_err());
    assert_eq!(store.drafts().unwrap()[0].id, d.id);
    assert_eq!(store.draft_attachments(d.id).unwrap(), msg.attachments);
    assert_eq!(store.outbox_count().unwrap(), 0);

    db.sql("DROP TRIGGER block_retire;");
    store
        .queue_composed(&d, &msg, None, 12, Some(100), false)
        .unwrap();
    let reopened = db.open();
    assert!(reopened.drafts().unwrap().is_empty());
    assert!(reopened.draft_attachments(d.id).unwrap().is_empty());
    assert_eq!(reopened.outbox().unwrap()[0].message, msg);
    assert_eq!(reopened.due_outbox_count(99).unwrap(), 0);
    assert_eq!(reopened.due_outbox_count(100).unwrap(), 1);
}

#[test]
fn undo_after_reopen_restores_alias_recipients_content_and_attachments() {
    let db = TestDb::new();
    let msg = letter();
    let id = db
        .open()
        .queue_composed(&draft(), &msg, None, 10, None, true)
        .unwrap();
    let store = db.open();
    assert_eq!(store.due_outbox_count(11).unwrap(), 0);
    assert!(store.resume_outgoing_edit(id).is_err());
    let (recovered, files) = store.undo_send(id, 12).unwrap();
    assert_ne!(recovered.id, 0);
    assert_eq!(recovered.account, "Personal");
    assert_eq!(recovered.from_addr, msg.from_addr);
    assert_eq!(recovered.to, msg.to.join(", "));
    assert_eq!(recovered.cc, msg.cc.join(", "));
    assert_eq!(recovered.bcc, msg.bcc.join(", "));
    assert_eq!(recovered.subject, msg.subject);
    assert_eq!(recovered.body, msg.body);
    assert_eq!(recovered.html, msg.html);
    assert_eq!(recovered.in_reply_to, msg.in_reply_to);
    assert_eq!(recovered.references, msg.references);
    assert_eq!(files, msg.attachments);
    assert!(store.undo_send(id, 13).is_err());
    assert!(store.finish_send_delay(id).is_err());
    let reopened = db.open();
    assert_eq!(reopened.outbox_count().unwrap(), 0);
    assert_eq!(reopened.draft_attachments(recovered.id).unwrap(), files);
    assert_eq!(reopened.drafts().unwrap(), [recovered]);
}

#[test]
fn failed_undo_leaves_complete_message_paused_for_recovery() {
    let db = TestDb::new();
    let store = db.open();
    let msg = letter();
    let id = store
        .queue_composed(&draft(), &msg, None, 10, None, true)
        .unwrap();
    db.sql("CREATE TRIGGER block_save BEFORE INSERT ON draft BEGIN SELECT RAISE(ABORT, 'failure'); END;");
    assert!(store.undo_send(id, 11).is_err());
    let reopened = db.open();
    assert!(reopened.drafts().unwrap().is_empty());
    assert_eq!(reopened.due_outbox_count(1000).unwrap(), 0);
    assert_eq!(reopened.outbox().unwrap()[0].message, msg);
    db.sql("DROP TRIGGER block_save;");
    assert_eq!(reopened.undo_send(id, 12).unwrap().1, msg.attachments);
    assert_eq!(reopened.outbox_count().unwrap(), 0);
}

#[test]
fn finishing_delay_releases_only_the_expected_message_once() {
    let store = Store::open_in_memory().unwrap();
    let id = store
        .queue_composed(&draft(), &letter(), None, 10, None, true)
        .unwrap();
    assert_eq!(store.due_outbox_count(11).unwrap(), 0);
    store.finish_send_delay(id).unwrap();
    assert!(store.finish_send_delay(id).is_err());
    assert!(store.undo_send(id, 12).is_err());
    assert_eq!(store.due_outbox_count(12).unwrap(), 1);
    assert!(store.drafts().unwrap().is_empty());
}

#[test]
fn legacy_draft_and_outbox_survive_upgrade_without_reusing_old_ids() {
    let db = TestDb::new();
    db.sql(
        "CREATE TABLE draft(id INTEGER PRIMARY KEY, account TEXT, recipients TEXT, cc TEXT,
                        subject TEXT, body TEXT, in_reply_to TEXT, updated INTEGER);
         INSERT INTO draft VALUES (1,'Personal','old@example.test','','Old draft','body',NULL,100);
         CREATE TABLE outbox(id INTEGER PRIMARY KEY, account TEXT, recipients TEXT, cc TEXT,
                         subject TEXT, body TEXT, in_reply_to TEXT, created INTEGER, error TEXT, send_at INTEGER);
         INSERT INTO outbox VALUES (51,'Personal','old@example.test','','Queued','body',NULL,100,NULL,500);",
    );
    let store = db.open();
    let mut d = store.drafts().unwrap().remove(0);
    assert_eq!(d.subject, "Old draft");
    assert!(d.from_addr.is_none());
    d.from_addr = Some("club@example.test".into());
    store.save_draft(&d, 200).unwrap();
    assert_eq!(store.outbox().unwrap()[0].send_at, Some(500));
    assert_eq!(store.due_outbox_count(500).unwrap(), 1);
    store.remove_outgoing(51).unwrap();
    drop(store);

    let reopened = db.open();
    assert_eq!(reopened.drafts().unwrap()[0].from_addr, d.from_addr);
    assert!(reopened.queue_outgoing("Personal", &letter(), 501).unwrap() > 51);
}

#[test]
fn a_stale_draft_cannot_queue_twice_or_retire_a_new_draft() {
    let db = TestDb::new();
    let store = db.open();
    let mut first = draft();
    first.id = store.save_draft(&first, 10).unwrap();
    store
        .queue_composed(&first, &letter(), None, 11, None, false)
        .unwrap();
    let next = store.save_draft(&draft(), 11).unwrap();
    assert!(store
        .queue_composed(&first, &letter(), None, 11, None, false)
        .is_err());
    assert_eq!(store.outbox_count().unwrap(), 1);
    assert_eq!(store.drafts().unwrap()[0].id, next);
}

#[test]
fn a_commit_failure_releases_the_transaction_for_a_real_retry() {
    let db = TestDb::new();
    let store = db.open();
    db.sql("CREATE TABLE test_parent(id INTEGER PRIMARY KEY);
            CREATE TABLE test_child(parent INTEGER REFERENCES test_parent(id) DEFERRABLE INITIALLY DEFERRED);
            CREATE TRIGGER fail_commit AFTER INSERT ON draft BEGIN INSERT INTO test_child VALUES (1); END;");
    let files = letter().attachments;
    assert!(store
        .save_draft_with_attachments(&draft(), &files, 10)
        .is_err());
    assert!(store.drafts().unwrap().is_empty());
    db.sql("DROP TRIGGER fail_commit;");
    let id = store
        .save_draft_with_attachments(&draft(), &files, 11)
        .unwrap();
    assert_eq!(db.open().draft_attachments(id).unwrap(), files);
}
