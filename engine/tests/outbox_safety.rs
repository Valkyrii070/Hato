//! Outbox delivery, retry and recovery across concurrent workers.
mod common;

use common::{start_smtp, TEST_PASSWORD};
use hato_engine::{
    flush_outbox, flush_outbox_due, flush_outbox_item, Account, Outgoing, Security, SmtpSecurity, Store,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

fn configured(store: &Store, smtp: u16) -> Account {
    store
        .add_account("test", "127.0.0.1", 9, "you", Security::PlainLocalOnly)
        .unwrap();
    store.set_save_sent("test", false).unwrap();
    store
        .set_smtp(
            "test",
            "127.0.0.1",
            smtp,
            SmtpSecurity::PlainLocalOnly,
            "you@example.test",
            "You",
        )
        .unwrap()
}

fn mail(subject: &str) -> Outgoing {
    Outgoing {
        to: vec!["recipient@example.test".into()],
        subject: subject.into(),
        body: "Local delivery test".into(),
        ..Outgoing::default()
    }
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

#[tokio::test]
async fn only_one_dispatcher_can_send_an_item() {
    let (port, smtp) = start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    let account = configured(&store, port);
    let id = store.queue_outgoing("test", &mail("once"), now()).unwrap();
    let (first, second) = tokio::join!(
        flush_outbox_due(&store, &account, TEST_PASSWORD),
        flush_outbox_item(&store, &account, TEST_PASSWORD, id)
    );
    assert_eq!(first.unwrap().sent + second.unwrap().sent, 1);
    assert_eq!(smtp.lock().unwrap().len(), 1);
    assert_eq!(store.outbox_count().unwrap(), 0);
}

#[tokio::test]
async fn manual_delivery_only_sends_the_chosen_message_and_respects_rescheduling() {
    let (port, smtp) = start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    let account = configured(&store, port);
    store.queue_outgoing("test", &mail("unrelated"), now()).unwrap();
    let id = store.queue_outgoing("test", &mail("selected"), now()).unwrap();
    store
        .replace_outgoing_at(id, "test", &mail("edited"), now(), Some(now() + 3600))
        .unwrap();
    assert_eq!(
        flush_outbox_item(&store, &account, TEST_PASSWORD, id)
            .await
            .unwrap()
            .sent,
        0
    );
    store
        .replace_outgoing_at(id, "test", &mail("final"), now(), None)
        .unwrap();
    assert_eq!(
        flush_outbox_item(&store, &account, TEST_PASSWORD, id)
            .await
            .unwrap()
            .sent,
        1
    );
    let smtp = smtp.lock().unwrap();
    assert_eq!(smtp.len(), 1);
    assert!(smtp[0].data.contains("Subject: final"));
    assert_eq!(store.outbox().unwrap()[0].message.subject, "unrelated");
}

#[tokio::test]
async fn interrupted_dispatch_cannot_be_edited_mid_send_or_retried_on_restart() {
    let server = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let path = std::env::temp_dir().join(format!(
        "hato-outbox-{}-{}.db",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
    ));
    let store = Store::open(&path).unwrap();
    let account = configured(&store, server.local_addr().unwrap().port());
    let id = store.queue_outgoing("test", &mail("original"), now()).unwrap();
    // Emulate an existing database without the sequence table.
    drop(store);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TABLE outbox_sequence;")
        .unwrap();
    let store = Store::open(&path).unwrap();
    let second = Store::open(&path).unwrap();
    let mut sending = Box::pin(flush_outbox_due(&store, &account, TEST_PASSWORD));
    tokio::select! {
        connected = server.accept() => { connected.unwrap(); }
        _ = &mut sending => panic!("SMTP finished before the server greeted it"),
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("SMTP did not connect"),
    }
    assert!(second.replace_outgoing(id, "test", &mail("unsaved"), now()).is_err());
    assert!(second.remove_outgoing(id).is_err());
    assert_eq!(second.due_outbox_count(now()).unwrap(), 0);
    drop(sending);
    drop(store);
    drop(second);
    // Simulate a restart after the maximum send time elapsed. Only a manual
    // action may recover a message whose delivery is unknown.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE outbox SET claim_until=1", [])
        .unwrap();
    let reopened = Store::open(&path).unwrap();
    assert!(reopened.outbox().unwrap()[0].error.is_some());
    assert_eq!(reopened.due_outbox_count(now()).unwrap(), 0);
    assert_eq!(flush_outbox(&reopened, &account, TEST_PASSWORD).await.unwrap().sent, 0);
    reopened.remove_outgoing(id).unwrap();
    let new_id = reopened.queue_outgoing("test", &mail("different"), now()).unwrap();
    assert!(new_id > id);
    drop(reopened);
    std::fs::remove_file(path).unwrap();
}

enum Failure {
    SignIn,
    Busy,
    LostAcknowledgement,
}

/// Listen for one submission. The last case consumes the entire message before
/// closing the connection without a final 250 reply.
async fn simulate_failure(server: TcpListener, failure: Failure) {
    let (socket, _) = server.accept().await.unwrap();
    let (reader, mut writer) = socket.into_split();
    let mut lines = BufReader::new(reader).lines();
    writer.write_all(b"220 test ESMTP\r\n").await.unwrap();
    while let Some(line) = lines.next_line().await.unwrap() {
        let reply: &[u8] = if line.starts_with("EHLO") {
            b"250-mock\r\n250-AUTH PLAIN\r\n250 8BITMIME\r\n"
        } else if line.starts_with("AUTH") {
            if matches!(failure, Failure::SignIn) {
                b"535 rejected\r\n"
            } else {
                b"235 ok\r\n"
            }
        } else if line == "DATA" {
            writer.write_all(b"354 proceed\r\n").await.unwrap();
            while lines.next_line().await.unwrap().unwrap() != "." {}
            if matches!(failure, Failure::LostAcknowledgement) {
                return;
            }
            b"451 temporarily unavailable\r\n"
        } else if line == "QUIT" {
            writer.write_all(b"221 bye\r\n").await.unwrap();
            return;
        } else {
            b"250 ok\r\n"
        };
        writer.write_all(reply).await.unwrap();
    }
}

#[tokio::test]
async fn unknown_delivery_is_held_but_temporary_failures_back_off() {
    for failure in [Failure::Busy, Failure::SignIn, Failure::LostAcknowledgement] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let store = Store::open_in_memory().unwrap();
        let account = configured(&store, listener.local_addr().unwrap().port());
        store.queue_outgoing("test", &mail("attempt"), now()).unwrap();
        let sign_in = matches!(failure, Failure::SignIn);
        let unknown = matches!(failure, Failure::LostAcknowledgement);
        let report = tokio::time::timeout(Duration::from_secs(5), async {
            let (_, result) = tokio::join!(
                simulate_failure(listener, failure),
                flush_outbox_due(&store, &account, TEST_PASSWORD)
            );
            result.unwrap()
        })
        .await
        .unwrap();
        assert_eq!(report.sign_in_failed, sign_in);
        assert_eq!(report.sent, 0);
        assert_eq!(store.due_outbox_count(now()).unwrap(), 0);
        let item = store.outbox().unwrap().pop().unwrap();
        let (port, mailbox) = start_smtp().await;
        // Workers now reject settings that differ from the saved account.
        let recovered = store
            .set_smtp("test", "127.0.0.1", port, SmtpSecurity::PlainLocalOnly, "you@example.test", "You")
            .unwrap();
        assert_eq!(
            flush_outbox_due(&store, &recovered, TEST_PASSWORD).await.unwrap().sent,
            0
        );
        if unknown {
            assert_eq!(report.refused, 1);
            assert!(item.error.unwrap().contains("Check Sent"));
            assert_eq!(store.due_outbox_count(now() + 7200).unwrap(), 0);
            assert_eq!(flush_outbox(&store, &recovered, TEST_PASSWORD).await.unwrap().sent, 0);
            assert!(mailbox.lock().unwrap().is_empty());
        } else {
            assert_eq!(report.waiting, 1);
            assert!(item.error.is_none());
            assert_eq!(store.due_outbox_count(now() + 65).unwrap(), 1);
            assert_eq!(flush_outbox(&store, &recovered, TEST_PASSWORD).await.unwrap().sent, 1);
            assert_eq!(mailbox.lock().unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn queue_rechecks_other_rows_after_waiting_for_the_first_delivery() {
    let (port, smtp) = start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    let account = configured(&store, port);
    store.queue_outgoing("test", &mail("first"), now()).unwrap();
    let removed = store.queue_outgoing("test", &mail("remove"), now()).unwrap();
    let delayed = store.queue_outgoing("test", &mail("delay"), now()).unwrap();
    let changed = store.queue_outgoing("test", &mail("old"), now()).unwrap();
    // The first dispatch has claimed its row and yielded to the SMTP listener.
    let mut sync = Box::pin(flush_outbox_due(&store, &account, TEST_PASSWORD));
    assert!(futures::poll!(&mut sync).is_pending());
    store.remove_outgoing(removed).unwrap();
    store
        .replace_outgoing_at(delayed, "test", &mail("later"), now(), Some(now() + 3600))
        .unwrap();
    store
        .replace_outgoing(changed, "test", &mail("updated"), now())
        .unwrap();
    assert_eq!(sync.await.unwrap().sent, 2);
    let inbox = smtp.lock().unwrap();
    assert_eq!(inbox.len(), 2);
    assert!(inbox[0].data.contains("Subject: first"));
    assert!(inbox[1].data.contains("Subject: updated"));
    assert_eq!(store.outbox().unwrap()[0].message.subject, "later");
}

#[tokio::test]
async fn a_failed_sent_copy_does_not_trigger_another_delivery() {
    let (port, smtp) = start_smtp().await;
    let store = Store::open_in_memory().unwrap();
    let mut account = configured(&store, port);
    // The account points at localhost port 9 for IMAP, just as the offline tests do.
    account.save_sent = true;
    store.queue_outgoing("test", &mail("accepted"), now()).unwrap();
    let report = flush_outbox_due(&store, &account, TEST_PASSWORD).await.unwrap();
    assert_eq!((report.sent, report.copy_failed), (1, 1));
    assert_eq!(store.outbox_count().unwrap(), 0);
    assert_eq!(flush_outbox_due(&store, &account, TEST_PASSWORD).await.unwrap().sent, 0);
    assert_eq!(smtp.lock().unwrap().len(), 1);
}
