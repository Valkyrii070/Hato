//! A server that stops answering. Alone in this file because it shortens the
//! engine's time limit, which is shared by everything in one test program.

mod common;

use common::{start, TEST_PASSWORD};
use hato_engine::{set_time_limit, sync_inbox, Account, Error, Security, Store};
use std::time::Duration;

fn account(store: &Store, imap: u16) -> Account {
    store
        .add_account("test", "127.0.0.1", imap, "you", Security::PlainLocalOnly)
        .unwrap()
}

#[tokio::test]
async fn a_server_that_stops_answering_is_given_up_on() {
    let (imap, server) = start().await;
    let store = Store::open_in_memory().unwrap();
    let a = account(&store, imap);
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();

    server.lock().unwrap().stall = true;
    set_time_limit(Duration::from_millis(700));
    let started = std::time::Instant::now();
    let err = sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap_err();
    set_time_limit(Duration::from_secs(600));
    assert!(matches!(err, Error::Connect(_)), "{err}");
    assert!(err.to_string().contains("stopped responding"));
    assert!(started.elapsed() < Duration::from_secs(5));
    // Nothing was lost, and it works again once the server does.
    assert_eq!(store.all_inboxes(10).unwrap().len(), 3);
    server.lock().unwrap().stall = false;
    sync_inbox(&store, &a, TEST_PASSWORD).await.unwrap();
}

