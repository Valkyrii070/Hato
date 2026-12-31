//! Instant delivery: one async task per account waits on the server
//! (IMAP IDLE) on the shared Tokio runtime and notifies the window when
//! something changes. Dropping or stopping a `Watcher` cancels IDLE promptly.

use crate::{goa, worker};
use hato_engine::{wait_for_change_until, Account, Error};
use std::time::Duration;
use tokio::sync::watch;

/// Servers drop idle connections after about half an hour.
const ONE_WAIT: Duration = Duration::from_secs(9 * 60);
const INITIAL_RETRY: Duration = Duration::from_secs(5);
const MAX_RETRY: Duration = Duration::from_secs(60);

/// Handle to a running IDLE watcher. Calling `stop()` or dropping the handle
/// cancels the watcher immediately.
pub struct Watcher {
    stop: watch::Sender<bool>,
}

impl Watcher {
    pub fn is_running(&self) -> bool {
        !*self.stop.borrow() && !self.stop.is_closed()
    }

    pub fn stop(&self) {
        let _ = self.stop.send(true);
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

async fn sleep_unless_stopped(rx: &mut watch::Receiver<bool>, total: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(total) => false,
        _ = wait_cancelled(rx) => true,
    }
}

/// Starts watching an account's inbox. `password` is what it signs in with;
/// accounts from GNOME Settings ask for a fresh token each time instead.
/// The account's name is sent on `changed` whenever the server reports a
/// change.
pub fn start(account: Account, password: String, changed: async_channel::Sender<String>) -> Option<Watcher> {
    let rt = worker::runtime().ok()?;
    let (stop_tx, mut stop_rx) = watch::channel(false);
    rt.spawn(async move {
        let mut retry = INITIAL_RETRY;
        while !*stop_rx.borrow() {
            let secret = if account.goa {
                let host = account.host.clone();
                let user = account.username.clone();
                let oauth = account.oauth;
                let fetched = tokio::task::spawn_blocking(move || goa::secret(&host, &user, oauth)).await;
                match fetched {
                    Ok(Ok(t)) => t,
                    _ => {
                        if sleep_unless_stopped(&mut stop_rx, retry).await {
                            return;
                        }
                        retry = (retry * 2).min(MAX_RETRY);
                        continue;
                    }
                }
            } else {
                password.clone()
            };
            match wait_for_change_until(&account, &secret, ONE_WAIT, stop_rx.clone()).await {
                Ok(true) => {
                    retry = INITIAL_RETRY;
                    if *stop_rx.borrow() || changed.send(account.name.clone()).await.is_err() {
                        return;
                    }
                }
                Ok(false) => {
                    retry = INITIAL_RETRY;
                }
                // No connection for now: back off exponentially up to a minute.
                Err(Error::Connect(_)) | Err(Error::Io(_)) | Err(Error::Imap(_)) => {
                    if sleep_unless_stopped(&mut stop_rx, retry).await {
                        return;
                    }
                    retry = (retry * 2).min(MAX_RETRY);
                }
                // A refused password, or a server that cannot announce mail:
                // stop, and leave it to the timed check. Watching starts
                // again after the next successful sign-in.
                Err(_) => {
                    let _ = changed.send(format!("\u{0}stopped:{}", account.name)).await;
                    return;
                }
            }
        }
    });
    Some(Watcher { stop: stop_tx })
}
