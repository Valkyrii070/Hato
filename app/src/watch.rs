//! Instant delivery: one background thread per account waits on the server
//! (IMAP IDLE) and tells the window when something changes.

use crate::goa;
use hato_engine::{wait_for_change, Account, Error};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Servers drop idle connections after about half an hour.
const ONE_WAIT: Duration = Duration::from_secs(9 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(60);

fn sleep_unless_stopped(stop: &AtomicBool, total: Duration) {
    let mut left = total;
    while !stop.load(Ordering::Relaxed) && !left.is_zero() {
        let step = left.min(Duration::from_millis(500));
        std::thread::sleep(step);
        left -= step;
    }
}

/// Starts watching an account's inbox. `password` is what it signs in with;
/// accounts from GNOME Settings ask for a fresh token each time instead.
/// The account's name is sent on `changed` whenever the server reports a
/// change. Set the returned flag to stop; the thread ends at its next wake.
pub fn start(account: Account, password: String, changed: async_channel::Sender<String>) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
        while !stop2.load(Ordering::Relaxed) {
            let secret = if account.oauth {
                match goa::token(&account.host, &account.username) {
                    Ok(t) => t,
                    Err(_) => {
                        sleep_unless_stopped(&stop2, RETRY_AFTER);
                        continue;
                    }
                }
            } else {
                password.clone()
            };
            match rt.block_on(wait_for_change(&account, &secret, ONE_WAIT)) {
                Ok(true) => {
                    if stop2.load(Ordering::Relaxed) || changed.send_blocking(account.name.clone()).is_err() {
                        return;
                    }
                }
                Ok(false) => {}
                // No connection for now: try again in a while.
                Err(Error::Connect(_)) | Err(Error::Io(_)) | Err(Error::Imap(_)) => {
                    sleep_unless_stopped(&stop2, RETRY_AFTER);
                }
                // A refused password, or a server that cannot announce mail:
                // stop, and leave it to the timed check. Watching starts
                // again after the next successful sign-in.
                Err(_) => {
                    stop2.store(true, Ordering::Relaxed);
                    let _ = changed.send_blocking(format!("\u{0}stopped:{}", account.name));
                    return;
                }
            }
        }
    });
    stop
}
