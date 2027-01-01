//! Opt-in loopback soak. Run from engine/ with
//! HATO_SOAK_SECONDS=3600 cargo test --locked --test endurance -- --ignored --nocapture
//! Each run owns a fresh database, one runtime and the same two local mail servers.
mod common;

use common::{ListFault, TEST_PASSWORD};
use hato_engine::{flush_outbox_due, sync_inbox, Action, Outgoing, Security, SmtpSecurity, Store};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("hato-soak-{}-{stamp}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn report(&self, kind: &str, start: Instant, cycles: u32) {
        let rss = fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix("VmRSS:"))
                    .and_then(|value| value.split_whitespace().next()?.parse::<u64>().ok())
            });
        let fds = fs::read_dir("/proc/self/fd").ok().map(|dir| dir.count());
        let bytes: u64 = fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum();
        let rss = rss.map_or_else(|| "na".into(), |v| v.to_string());
        let fds = fds.map_or_else(|| "na".into(), |v| v.to_string());
        println!("soak {kind} elapsed_s={} cycles={cycles} reconnects={} sent={cycles} rss_kib={rss} fds={fds} db_bytes={bytes}",
            start.elapsed().as_secs(), cycles.div_ceil(5));
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
#[ignore = "opt-in wall-clock endurance test with disposable local servers"]
async fn endurance() {
    let seconds: u64 = std::env::var("HATO_SOAK_SECONDS")
        .unwrap_or_else(|_| "30".into())
        .parse()
        .expect("integer HATO_SOAK_SECONDS");
    assert!(
        (1..=259_200).contains(&seconds),
        "duration must be 1 to 259200 seconds"
    );
    let (imap, server) = common::start().await;
    let (smtp, deliveries) = common::start_smtp().await;
    let scratch = Scratch::new();
    let path = scratch.0.join("soak.db");
    let store = Store::open(&path).unwrap();
    store
        .add_account("soak", "127.0.0.1", imap, "you", Security::PlainLocalOnly)
        .unwrap();
    store.set_save_sent("soak", false).unwrap();
    let account = store
        .set_smtp(
            "soak",
            "127.0.0.1",
            smtp,
            SmtpSecurity::PlainLocalOnly,
            "you@example.test",
            "Test",
        )
        .unwrap();
    sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
    let start = Instant::now();
    let mut cycles = 0u32;
    scratch.report("start", start, cycles);
    loop {
        let cycle = cycles + 1;
        tokio::time::timeout(Duration::from_secs(90), async {
            // Expunge the last generated item and append one fresh UID. Keep the
            // three original messages so a broken sync cannot erase the inbox.
            let uid = {
                let mut s = server.lock().unwrap();
                let uid = s.next_uid;
                s.next_uid += 1;
                s.inbox().retain(|msg| msg.uid <= 3);
                s.inbox().push(common::message(
                    uid,
                    "",
                    "Soak <soak@example.test>",
                    &format!("Iteration {cycle}"),
                    "Fri, 18 Dec 2026 12:00:00 +0000",
                    &format!("hatosoak {cycle}"),
                ));
                uid
            };

            // Reopen a second writer on every cycle. Undo must restore the body
            // and never cancel the independent flag edit waiting for the server.
            let other = Store::open(&path).unwrap();
            let flagged = cycle % 2 == 1;
            store
                .queue(&account, Action::SetFlagged { uid: 1, flagged })
                .unwrap();
            let original = store.message(&account, 2).unwrap().unwrap();
            let moved = store.queue_move(&account, "INBOX", 2, "Projects").unwrap();
            assert!(other.body_of(&original).unwrap().is_none());
            assert_eq!(other.undo(&[moved]).unwrap(), 1);
            assert!(store.body_of(&original).unwrap().is_some());

            let logins = server.lock().unwrap().logins;
            if cycles.is_multiple_of(5) {
                server.lock().unwrap().list_fault = Some(ListFault::Disconnect);
                let interrupted = sync_inbox(&store, &account, TEST_PASSWORD).await;
                server.lock().unwrap().list_fault = None;
                assert!(interrupted.is_err(), "accepted a partial LIST");
                assert_eq!(store.pending_count(&account).unwrap(), 1);
                assert!(store.body_of(&original).unwrap().is_some());
            }
            let report = sync_inbox(&store, &account, TEST_PASSWORD).await.unwrap();
            if cycles.is_multiple_of(5) {
                assert!(server.lock().unwrap().logins > logins, "did not reconnect");
            }
            assert!(report.warnings.is_empty(), "{:?}", report.warnings);
            assert_eq!((report.actions_sent, report.actions_failed), (1, 0));
            assert_eq!(other.pending_count(&account).unwrap(), 0);
            assert_eq!(server.lock().unwrap().inbox()[0].has("\\Flagged"), flagged);
            assert_eq!(
                other.message(&account, 1).unwrap().unwrap().flagged,
                flagged
            );
            assert_eq!(other.inbox(&account, 10).unwrap().len(), 4);
            let hits = store.search("hatosoak", 10).unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].uid, uid);
            assert_eq!(
                other.body_of(&hits[0]).unwrap().unwrap().text.trim(),
                format!("hatosoak {cycle}")
            );

            let address = format!("cycle{cycle}@example.test");
            let outgoing = Outgoing {
                to: vec![address.clone()],
                subject: format!("Delivery {cycle}"),
                body: "Loopback only".into(),
                ..Default::default()
            };
            store
                .queue_outgoing("soak", &outgoing, i64::from(cycle))
                .unwrap();
            let (a, b) = tokio::join!(
                flush_outbox_due(&store, &account, TEST_PASSWORD),
                flush_outbox_due(&other, &account, TEST_PASSWORD),
            );
            assert_eq!(a.unwrap().sent + b.unwrap().sent, 1);
            assert_eq!(store.outbox_count().unwrap(), 0);
            let mut sent = deliveries.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent.pop().unwrap().recipients, [format!("<{address}>")]);
        })
        .await
        .unwrap_or_else(|_| panic!("cycle {cycle} stalled for 90s"));
        cycles += 1;
        let done = start.elapsed() >= Duration::from_secs(seconds);
        if cycles == 1 || cycles.is_multiple_of(10) || done {
            let db = rusqlite::Connection::open(&path).unwrap();
            let check: String = db
                .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                .unwrap();
            assert_eq!(check, "ok");
            assert!(!db
                .prepare("PRAGMA foreign_key_check")
                .unwrap()
                .exists([])
                .unwrap());
            scratch.report(if done { "complete" } else { "progress" }, start, cycles);
        }
        if done {
            break;
        }
    }
}
