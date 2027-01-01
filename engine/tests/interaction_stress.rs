//! Local changes made from a desktop view, using disposable mailboxes only.
mod common;

use common::{start, TEST_PASSWORD};
use hato_engine::{sync_inbox, Account, Action, Draft, Security, Store};

async fn fixture() -> (Store, Account) {
    let (port, _) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = store
        .add_account(
            "personal",
            "127.0.0.1",
            port,
            "you",
            Security::PlainLocalOnly,
        )
        .unwrap();
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
    (store, a)
}

#[tokio::test]
async fn undoing_a_repeated_flag_does_not_reverse_the_previous_change() {
    let (store, account) = fixture().await;
    let original = store.message(&account, 1).unwrap().unwrap();
    let flag = Action::SetFlagged {
        uid: 1,
        flagged: !original.flagged,
    };
    let first = store.queue(&account, flag).unwrap();
    let again = store.queue(&account, flag).unwrap();
    assert_eq!(store.undo(&[again]).unwrap(), 1);
    assert_eq!(
        store.message(&account, 1).unwrap().unwrap().flagged,
        !original.flagged
    );
    assert_eq!(store.undo(&[first]).unwrap(), 1);
    assert_eq!(
        store.message(&account, 1).unwrap().unwrap().flagged,
        original.flagged
    );
}

#[tokio::test]
async fn quick_replies_all_save_or_all_stay_in_the_window() {
    let (store, account) = fixture().await;
    let draft = Draft {
        account: account.name.clone(),
        body: "See you there".into(),
        from_addr: Some("club@example.test".into()),
        in_reply_to: Some("thread@example.test".into()),
        ..Draft::default()
    };
    let mut pending = [(account.id, draft.clone()), (account.id + 1, draft)];
    assert!(store.save_inline_replies(&pending, 100).is_err());
    assert!(store.drafts().unwrap().is_empty());
    pending[1].0 = account.id;
    pending[1].1.body = "Second message".into();
    store.save_inline_replies(&pending, 101).unwrap();
    let drafts = store.drafts().unwrap();
    assert_eq!(drafts.len(), 2);
    assert_eq!(drafts[0].body, "Second message");
    assert!(drafts
        .iter()
        .all(|d| d.from_addr.as_deref() == Some("club@example.test")));
    assert!(drafts
        .iter()
        .all(|d| d.in_reply_to.as_deref() == Some("thread@example.test")));
}

#[tokio::test]
async fn a_changed_second_message_rolls_back_the_entire_action() {
    use hato_engine::Pending;
    let (store, account) = fixture().await;
    let first = store.message(&account, 1).unwrap().unwrap();
    let mut second = store.message(&account, 2).unwrap().unwrap();
    let real_id = second
        .message_id
        .replace("other-message@example.test".into());
    let apply = |other: &hato_engine::MessageSummary| {
        store.queue_batch(&[
            (&first, Pending::Act(Action::Archive { uid: 1 })),
            (
                other,
                Pending::Move {
                    uid: 2,
                    to: "Projects".into(),
                },
            ),
        ])
    };
    assert!(apply(&second).is_err());
    assert_eq!(store.pending_count(&account).unwrap(), 0);
    assert_eq!(store.message(&account, 1).unwrap().unwrap(), first);
    second.message_id = real_id;
    let tickets = apply(&second).unwrap();
    assert_eq!(tickets.len(), 2);
    assert_eq!(store.undo(&tickets).unwrap(), 2);
    assert_eq!(store.message(&account, 1).unwrap().unwrap(), first);
    assert_eq!(store.message(&account, 2).unwrap().unwrap(), second);
}

#[tokio::test]
async fn a_reader_holding_a_stale_summary_cannot_open_a_replacement_body() {
    let (store, account) = fixture().await;
    let mut m = store.message(&account, 1).unwrap().unwrap();
    assert!(store.body_of(&m).unwrap().is_some());
    m.message_id = Some("old-message@example.test".into());
    assert!(store.body_of(&m).unwrap().is_none());
}

struct ScratchDb(std::path::PathBuf);

impl ScratchDb {
    fn new() -> Self {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("hato-batch-{}-{unique}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir.join("mail.db"))
    }
    fn open(&self) -> Store {
        Store::open(&self.0).unwrap()
    }
}

impl Drop for ScratchDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
    }
}

#[test]
fn thousand_message_selection_in_ten_thousand_survives_reopen_and_undo() {
    use hato_engine::Pending;
    let db = ScratchDb::new();
    let store = db.open();
    let account = store
        .add_account("load", "127.0.0.1", 9, "you", Security::PlainLocalOnly)
        .unwrap();
    rusqlite::Connection::open(&db.0).unwrap().execute_batch(
        "WITH RECURSIVE fixture(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM fixture WHERE i<10000)
         INSERT INTO message(mailbox_id,uid,subject,from_name,from_addr,date,seen,flagged,size,message_id,thread_key)
         SELECT (SELECT id FROM mailbox WHERE name='INBOX'), i, 'Mail '||i, 'Test','test@example.test',i,
                0,0,56,i||'@example.test',i||'@example.test' FROM fixture;"
    ).unwrap();
    let newest = store.all_inboxes(1000).unwrap();
    let edits: Vec<_> = newest
        .iter()
        .map(|m| {
            (
                m,
                Pending::Act(Action::SetSeen {
                    uid: m.uid,
                    seen: true,
                }),
            )
        })
        .collect();
    let tickets = store.queue_batch(&edits).unwrap();
    assert_eq!(tickets.len(), 1000);
    drop(store);
    let reopened = db.open();
    assert_eq!(reopened.unread_total().unwrap(), 9000);
    assert_eq!(reopened.pending_count(&account).unwrap(), 1000);
    assert_eq!(reopened.undo(&tickets).unwrap(), 1000);
    assert_eq!(reopened.unread_total().unwrap(), 10000);
    assert_eq!(reopened.pending_count(&account).unwrap(), 0);
    assert_eq!(reopened.all_inboxes(1000).unwrap(), newest);
}

#[tokio::test]
async fn overlapping_dispatchers_send_a_hundred_distinct_messages_once_each() {
    use hato_engine::{flush_outbox_due, Outgoing, SmtpSecurity};
    let (port, smtp) = common::start_smtp().await;
    let db = ScratchDb::new();
    let store = db.open();
    store
        .add_account("send", "127.0.0.1", 9, "you", Security::PlainLocalOnly)
        .unwrap();
    store.set_save_sent("send", false).unwrap();
    let a = store
        .set_smtp(
            "send",
            "127.0.0.1",
            port,
            SmtpSecurity::PlainLocalOnly,
            "you@example.test",
            "Test",
        )
        .unwrap();
    for i in 0..100 {
        let msg = Outgoing {
            to: vec![format!("dest{i}@example.test")],
            subject: format!("message {i}"),
            body: "loopback".into(),
            ..Default::default()
        };
        store.queue_outgoing("send", &msg, 100).unwrap();
    }
    let second = db.open();
    let third = db.open();
    let (a1, a2, a3) = tokio::join!(
        flush_outbox_due(&store, &a, TEST_PASSWORD),
        flush_outbox_due(&second, &a, TEST_PASSWORD),
        flush_outbox_due(&third, &a, TEST_PASSWORD)
    );
    assert_eq!(a1.unwrap().sent + a2.unwrap().sent + a3.unwrap().sent, 100);
    assert_eq!(store.outbox_count().unwrap(), 0);
    let received = smtp.lock().unwrap();
    assert_eq!(received.len(), 100);
    assert_eq!(
        received
            .iter()
            .map(|m| &m.recipients)
            .collect::<std::collections::HashSet<_>>()
            .len(),
        100
    );
}
