//! Persistent per-account IMAP session pool with credential isolation,
//! idle TTL expiry, and polite `LOGOUT` teardown.

use super::transport::{sign_in_fresh, sign_in_limit, stalled, time_limit, FreshConnect, ImapStream};
use super::Session;
use crate::error::{Error, Result};
use crate::store::{Account, Security};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

// ----- persistent per-account session pool -----

/// Idle pooled sessions expire after two minutes (well under iCloud / Gmail timeouts).
const POOL_IDLE_TTL: Duration = Duration::from_secs(120);
/// Keep at most two warm sessions per account so concurrent requests reuse
/// connections without tripping iCloud's concurrent-login limits.
const MAX_IDLE_PER_KEY: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct PoolKey {
    runtime: tokio::runtime::Id,
    host: String,
    port: u16,
    username: String,
    security: u8,
    oauth: bool,
    secret_tag: (u64, u64),
}

struct PooledSession {
    session: Session<ImapStream>,
    last_used: Instant,
    qresync_enabled: bool,
}

fn secret_fingerprint(host: &str, username: &str, secret: &str) -> (u64, u64) {
    let mut h1 = std::collections::hash_map::DefaultHasher::new();
    0x9e37_79b9_7f4a_7c15u64.hash(&mut h1);
    host.hash(&mut h1);
    username.hash(&mut h1);
    secret.hash(&mut h1);
    let mut h2 = std::collections::hash_map::DefaultHasher::new();
    0xbf58_476d_1ce4_e5b9u64.hash(&mut h2);
    secret.hash(&mut h2);
    username.hash(&mut h2);
    host.hash(&mut h2);
    (h1.finish(), h2.finish())
}

fn pool_key(account: &Account, password: &str) -> PoolKey {
    let host = account.host.to_ascii_lowercase();
    let security = match account.security {
        Security::Tls => 0,
        Security::StartTls => 1,
        Security::PlainLocalOnly => 2,
    };
    PoolKey {
        runtime: tokio::runtime::Handle::current().id(),
        secret_tag: secret_fingerprint(&host, &account.username, password),
        host,
        port: account.port,
        username: account.username.clone(),
        security,
        oauth: account.oauth,
    }
}

fn session_pool() -> &'static Mutex<HashMap<PoolKey, Vec<PooledSession>>> {
    static POOL: OnceLock<Mutex<HashMap<PoolKey, Vec<PooledSession>>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Signs out of sessions that are being let go, in the background, so the
/// server is told and does not count them against its connection limit
/// until they time out. Outside a runtime they are simply dropped.
fn say_goodbye(sessions: Vec<Session<ImapStream>>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
    for mut session in sessions {
        handle.spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(2), session.logout()).await;
        });
    }
}

pub(super) fn take_pooled(key: &PoolKey) -> Option<(Session<ImapStream>, bool)> {
    let mut expired = Vec::new();
    let found = {
        let mut pool = session_pool().lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let mut found = None;
        if let Some(list) = pool.get_mut(key) {
            while let Some(entry) = list.pop() {
                if now.duration_since(entry.last_used) <= POOL_IDLE_TTL {
                    found = Some((entry.session, entry.qresync_enabled));
                    break;
                }
                expired.push(entry.session);
            }
            if list.is_empty() {
                pool.remove(key);
            }
        }
        found
    };
    say_goodbye(expired);
    found
}

pub(super) fn return_session(key: PoolKey, session: Session<ImapStream>, qresync_enabled: bool) {
    let mut let_go = Vec::new();
    {
        let mut pool = session_pool().lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        // Prune expired sessions across all keys so finished test runtimes don't
        // linger. Only this runtime's sessions can still be signed out of.
        let here = key.runtime;
        pool.retain(|k, list| {
            let (keep, old): (Vec<_>, Vec<_>) = std::mem::take(list)
                .into_iter()
                .partition(|e| now.duration_since(e.last_used) <= POOL_IDLE_TTL);
            *list = keep;
            if k.runtime == here {
                let_go.extend(old.into_iter().map(|e| e.session));
            }
            !list.is_empty()
        });
        let list = pool.entry(key).or_default();
        if list.len() >= MAX_IDLE_PER_KEY {
            let_go.push(list.remove(0).session);
        }
        list.push(PooledSession {
            session,
            last_used: now,
            qresync_enabled,
        });
    }
    say_goodbye(let_go);
}

/// Drops any idle pooled IMAP sessions for `account` (for example after
/// removing the account or when its credentials are rejected).
pub fn close_pooled_sessions(account: &Account) {
    let host = account.host.to_ascii_lowercase();
    let here = tokio::runtime::Handle::try_current().ok().map(|h| h.id());
    let mut let_go = Vec::new();
    {
        let mut pool = session_pool().lock().unwrap_or_else(|e| e.into_inner());
        pool.retain(|k, list| {
            let theirs = k.host == host && k.port == account.port && k.username == account.username;
            if theirs && Some(k.runtime) == here {
                let_go.extend(std::mem::take(list).into_iter().map(|e| e.session));
            }
            !theirs
        });
    }
    say_goodbye(let_go);
}

/// Drops every idle pooled IMAP session (for example after a network change or
/// system sleep/wake so stale half-open sockets are never reused).
pub fn close_all_pooled_sessions() {
    let mut pool = session_pool().lock().unwrap_or_else(|e| e.into_inner());
    pool.clear();
}


pub(super) async fn connect_fresh_session(account: &Account, password: &str) -> Result<(PoolKey, Session<ImapStream>, bool)> {
    let key = pool_key(account, password);
    let connect = async {
        match sign_in_fresh(account, password, true).await? {
            FreshConnect::Ready(session, qresync) => Ok::<_, Error>((session, qresync)),
            FreshConnect::RetryWithoutCompress => match sign_in_fresh(account, password, false).await? {
                FreshConnect::Ready(session, qresync) => Ok((session, qresync)),
                FreshConnect::RetryWithoutCompress => unreachable!(),
            },
        }
    };
    let (session, qresync_enabled) = match tokio::time::timeout(sign_in_limit(), connect).await {
        Ok(res) => res?,
        Err(_) => return Err(stalled()),
    };
    Ok((key, session, qresync_enabled))
}

pub(super) async fn checkout_session(account: &Account, password: &str) -> Result<(PoolKey, Session<ImapStream>, bool)> {
    let key = pool_key(account, password);
    let probe_limit = Duration::from_secs(5).min(time_limit());
    while let Some((mut session, qresync_enabled)) = take_pooled(&key) {
        if matches!(tokio::time::timeout(probe_limit, session.noop()).await, Ok(Ok(()))) {
            return Ok((key, session, qresync_enabled));
        }
        // Stale or dropped connection: discard and try the next one (or reconnect).
        drop(session);
    }
    connect_fresh_session(account, password).await
}

