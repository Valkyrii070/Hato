//! Talking to the mail server and keeping the local store in step with it.

use crate::error::{Error, Result};
use crate::store::{is_loopback, Account, Action, MessageBody, Pending, RemoteAttachment, Role, Security, Store};
use async_imap::imap_proto::{
    BodyContentCommon, BodyContentSinglePart, BodyParams, BodyStructure, ContentEncoding, Response, SectionPath,
    StatusAttribute,
};
use async_imap::types::{Flag, NameAttribute, UnsolicitedResponse};
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine;
use futures::TryStreamExt;
use mail_parser::{HeaderValue, MessageParser};
use std::collections::HashMap;
use std::fmt::Debug;
use std::hash::{Hash, Hasher};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

/// What one sync changed in the local store.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncReport {
    pub added: u32,
    pub removed: u32,
    pub flags_changed: u32,
    /// True when the server reset the mailbox and the local copy was rebuilt.
    pub rebuilt: bool,
    pub total_on_server: u32,
    /// New messages whose text was downloaded for offline reading and search.
    pub bodies_downloaded: u32,
    /// Queued actions that were carried out on the server.
    pub actions_sent: u32,
    /// Queued actions the server refused. They are dropped, and the sync
    /// puts the local copy back in line with the server.
    pub actions_failed: u32,
    /// Older messages on the server that have not been brought in yet.
    pub not_loaded: u32,
    /// True when the server showed that nothing had changed since the last
    /// sync, so nothing was read.
    pub unchanged: bool,
}

/// Messages larger than this are downloaded when first opened, not during sync.
pub const BODY_DOWNLOAD_MAX_BYTES: u32 = 512 * 1024;
/// At most this many message bodies are downloaded in one sync, newest first.
pub const BODY_DOWNLOAD_MAX_COUNT: usize = 200;

/// The first sync of a folder brings in this many of its newest messages.
/// Older ones are fetched with `load_older`.
pub const FIRST_SYNC_WINDOW: u32 = 1000;

type Session<S> = async_imap::Session<S>;

#[derive(Debug)]
enum ImapStream {
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    Plain(TcpStream),
    Deflate(Pin<Box<async_imap::DeflateStream<ImapStream>>>),
}

impl AsyncRead for ImapStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            ImapStream::Tls(s) => Pin::new(&mut **s).poll_read(cx, buf),
            ImapStream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            ImapStream::Deflate(s) => s.as_mut().poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ImapStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            ImapStream::Tls(s) => Pin::new(&mut **s).poll_write(cx, buf),
            ImapStream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            ImapStream::Deflate(s) => s.as_mut().poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            ImapStream::Tls(s) => Pin::new(&mut **s).poll_flush(cx),
            ImapStream::Plain(s) => Pin::new(s).poll_flush(cx),
            ImapStream::Deflate(s) => s.as_mut().poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            ImapStream::Tls(s) => Pin::new(&mut **s).poll_shutdown(cx),
            ImapStream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            ImapStream::Deflate(s) => s.as_mut().poll_shutdown(cx),
        }
    }
}

/// How long one whole operation may take before the server is treated as
/// having stopped responding. Ten minutes unless changed.
static TIME_LIMIT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(600_000);

/// Changes how long one operation (a sync, a download) may take before it
/// is given up with a connection error. Waiting for new mail is not limited
/// by this.
pub fn set_time_limit(limit: Duration) {
    TIME_LIMIT_MS.store(limit.as_millis().max(1) as u64, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn time_limit() -> Duration {
    Duration::from_millis(TIME_LIMIT_MS.load(std::sync::atomic::Ordering::Relaxed))
}

/// Connecting and signing in get a minute at most.
pub(crate) fn sign_in_limit() -> Duration {
    time_limit().min(Duration::from_secs(60))
}

fn idle_step_limit() -> Duration {
    time_limit().min(Duration::from_secs(30))
}

fn stalled() -> Error {
    Error::Connect("the mail server stopped responding".into())
}

// ----- persistent per-account session pool -----

/// Idle pooled sessions expire after two minutes (well under iCloud / Gmail timeouts).
const POOL_IDLE_TTL: Duration = Duration::from_secs(120);
/// Keep at most two warm sessions per account so concurrent requests reuse
/// connections without tripping iCloud's concurrent-login limits.
const MAX_IDLE_PER_KEY: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PoolKey {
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

fn take_pooled(key: &PoolKey) -> Option<(Session<ImapStream>, bool)> {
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

fn return_session(key: PoolKey, session: Session<ImapStream>, qresync_enabled: bool) {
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

enum FreshConnect {
    Ready(Session<ImapStream>, bool),
    RetryWithoutCompress,
}

async fn sign_in_fresh(account: &Account, password: &str, try_compress: bool) -> Result<FreshConnect> {
    let mut session = match account.security {
        Security::Tls => {
            let s = tls_stream(account).await?;
            sign_in(ImapStream::Tls(Box::new(s)), account, password).await?
        }
        Security::StartTls => {
            let s = starttls_stream(account).await?;
            // Greeting already read before STARTTLS.
            sign_in_client(async_imap::Client::new(ImapStream::Tls(Box::new(s))), account, password).await?
        }
        Security::PlainLocalOnly => {
            let s = plain_stream(account).await?;
            sign_in(ImapStream::Plain(s), account, password).await?
        }
    };
    // RFC 5161: ENABLE is only valid in the Authenticated state (before SELECT).
    let caps = session.capabilities().await.ok();
    let qresync_enabled = match &caps {
        Some(c) if c.has_str("QRESYNC") => {
            session.run_command_and_check_ok("ENABLE QRESYNC").await.is_ok()
        }
        _ => false,
    };
    // RFC 4978: negotiate DEFLATE stream compression when advertised.
    // `Session::compress` consumes `session`; if the server refuses the
    // handshake, reconnect cleanly without compression.
    if try_compress && caps.as_ref().map(|c| c.has_str("COMPRESS=DEFLATE")).unwrap_or(false) {
        match session.compress(|d| ImapStream::Deflate(Box::pin(d))).await {
            Ok(compressed) => session = compressed,
            Err(_) => return Ok(FreshConnect::RetryWithoutCompress),
        }
    }
    Ok(FreshConnect::Ready(session, qresync_enabled))
}

async fn connect_fresh_session(account: &Account, password: &str) -> Result<(PoolKey, Session<ImapStream>, bool)> {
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

async fn checkout_session(account: &Account, password: &str) -> Result<(PoolKey, Session<ImapStream>, bool)> {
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

/// Checks out a warm pooled session (or signs in fresh), runs `$body` within
/// `time_limit()`, and returns healthy sessions to the pool for reuse.
macro_rules! with_session {
    ($account:expr, $password:expr, |$s:ident| $body:expr) => {{
        with_session!($account, $password, |$s, _qresync| $body)
    }};
    ($account:expr, $password:expr, |$s:ident, $qresync:ident| $body:expr) => {{
        let (key, mut $s, $qresync) = checkout_session($account, $password).await?;
        match tokio::time::timeout(time_limit(), async { $body }).await {
            Ok(Ok(v)) => {
                return_session(key, $s, $qresync);
                Ok(v)
            }
            Ok(Err(e)) => {
                drop($s);
                Err(e)
            }
            // The connection is dead: drop it without waiting for logout.
            Err(_) => {
                drop($s);
                Err(stalled())
            }
        }
    }};
}

/// Brings the local copy of the inbox in step with the server.
///
/// The password is used to sign in and is not kept anywhere. The signed-in
/// connection itself is kept for up to two minutes so the next operation
/// can reuse it; see the session pool above.
///
/// It also refreshes the list of folders, brings the Sent folder in step (so
/// your own replies show in conversations), and carries out changes queued
/// in any other folder. The report describes the inbox.
pub async fn sync_inbox(store: &Store, account: &Account, password: &str) -> Result<SyncReport> {
    with_session!(account, password, |s, qresync| {
        let (folders, mut status_counts) = list_folders_with_status(&mut s).await?;
        store.set_folders(account.id, &folders)?;
        // Folders with changes waiting go first, so that mail moved into
        // the inbox from elsewhere is there when the inbox is read.
        let sent: Vec<String> = folders.iter().filter(|f| f.1 == Role::Sent).map(|f| f.0.clone()).collect();
        let pending_items = store.pending(account.id)?;
        let had_pending = !pending_items.is_empty();
        let mut waiting: Vec<String> = Vec::new();
        for (_, folder, _) in pending_items {
            if folder != "INBOX" && !sent.contains(&folder) && !waiting.contains(&folder) {
                waiting.push(folder);
            }
        }
        for folder in waiting {
            // Another folder failing does not stop the inbox. A dropped
            // connection shows at the next step.
            let _ = sync_mailbox(store, account, &mut s, &folder, qresync).await;
        }
        let report = sync_mailbox(store, account, &mut s, "INBOX", qresync).await?;
        let mut synced: Vec<String> = vec!["INBOX".to_string()];
        for folder in sent {
            let _ = sync_mailbox(store, account, &mut s, &folder, qresync).await;
            synced.push(folder);
        }
        // Drafts: upload what changed here, then read what other devices left.
        if let Some(drafts) = folders.iter().find(|f| f.1 == Role::Drafts).map(|f| f.0.clone()) {
            let _ = push_drafts(store, account, &mut s, &drafts).await;
            let _ = sync_mailbox(store, account, &mut s, &drafts, qresync).await;
            synced.push(drafts);
        }
        // Pending moves/archives/deletes may have changed target folder counts
        // after the initial LIST-STATUS snapshot, so re-query those fresh.
        if had_pending {
            status_counts.clear();
        }
        // Counts for the folders that have not been opened here.
        for (name, _) in folders.iter().filter(|f| !synced.contains(&f.0)) {
            if let Some((exists, unseen)) = status_counts.remove(name) {
                store.set_folder_counts(account.id, name, exists, unseen)?;
            } else if let Ok(m) = s.status(name, "(MESSAGES UNSEEN)").await {
                store.set_folder_counts(account.id, name, m.exists, m.unseen.unwrap_or(0))?;
            }
        }
        Ok(report)
    })
}

/// Brings the local copy of any one folder in step with the server.
pub async fn sync_folder(store: &Store, account: &Account, password: &str, folder: &str) -> Result<SyncReport> {
    with_session!(account, password, |s, qresync| sync_mailbox(store, account, &mut s, folder, qresync).await)
}

/// Waits until the server reports a change in the inbox (new mail, or mail
/// read or removed elsewhere), or until `max_wait` has passed. Returns true
/// when something changed. Uses IMAP IDLE, so it costs nothing while waiting.
///
/// Servers drop idle connections after about half an hour; keep `max_wait`
/// under that and call again.
pub async fn wait_for_change(account: &Account, password: &str, max_wait: std::time::Duration) -> Result<bool> {
    let (_tx, rx) = tokio::sync::watch::channel(false);
    wait_for_change_until(account, password, max_wait, rx).await
}

/// Like `wait_for_change`, but stops promptly when `cancel` becomes `true`
/// (or its sender is dropped).
pub async fn wait_for_change_until(
    account: &Account,
    password: &str,
    max_wait: std::time::Duration,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<bool> {
    if *cancel.borrow() {
        return Ok(false);
    }
    let late = |_| stalled();
    let cancelled = async {
        while !*cancel.borrow() {
            if cancel.changed().await.is_err() {
                return;
            }
        }
    };
    match account.security {
        Security::Tls => {
            let connect = async { sign_in(tls_stream(account).await?, account, password).await };
            let s = tokio::select! {
                res = tokio::time::timeout(sign_in_limit(), connect) => res.map_err(late)??,
                _ = cancelled => return Ok(false),
            };
            idle_once(s, max_wait, cancel).await
        }
        Security::StartTls => {
            let connect = async { sign_in_starttls(account, password).await };
            let s = tokio::select! {
                res = tokio::time::timeout(sign_in_limit(), connect) => res.map_err(late)??,
                _ = cancelled => return Ok(false),
            };
            idle_once(s, max_wait, cancel).await
        }
        Security::PlainLocalOnly => {
            let connect = async { sign_in(plain_stream(account).await?, account, password).await };
            let s = tokio::select! {
                res = tokio::time::timeout(sign_in_limit(), connect) => res.map_err(late)??,
                _ = cancelled => return Ok(false),
            };
            idle_once(s, max_wait, cancel).await
        }
    }
}

async fn idle_once<S>(
    mut s: Session<S>,
    max_wait: std::time::Duration,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<bool>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let step = idle_step_limit();
    let late = |_| stalled();
    if *cancel.borrow() {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), s.logout()).await;
        return Ok(false);
    }
    if !tokio::time::timeout(step, s.capabilities()).await.map_err(late)??.has_str("IDLE") {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), s.logout()).await;
        return Err(Error::Other("this server cannot announce new mail".into()));
    }
    tokio::time::timeout(step, s.select("INBOX")).await.map_err(late)??;
    let mut idle = s.idle();
    tokio::time::timeout(step, idle.init()).await.map_err(late)??;
    let (changed, was_cancelled) = {
        let (wait, stop) = idle.wait_with_timeout(max_wait);
        let cancel_fut = async {
            while !*cancel.borrow() {
                if cancel.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::select! {
            res = wait => (matches!(res?, async_imap::extensions::idle::IdleResponse::NewData(_)), false),
            _ = cancel_fut => {
                drop(stop);
                (false, true)
            }
        }
    };
    if was_cancelled {
        if let Ok(Ok(mut s)) = tokio::time::timeout(std::time::Duration::from_secs(2), idle.done()).await {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), s.logout()).await;
        }
        return Ok(false);
    }
    let mut s = tokio::time::timeout(step, idle.done()).await.map_err(late)??;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), s.logout()).await;
    Ok(changed)
}

/// Downloads one message in full and saves it, so it can be read offline.
pub async fn fetch_body(
    store: &Store,
    account: &Account,
    password: &str,
    uid: u32,
) -> Result<MessageBody> {
    with_session!(account, password, |s| fetch_body_session(store, account, &mut s, "INBOX", uid).await)
}

/// Like `fetch_body`, for a message in any folder. For large messages with
/// attachments, fetches `BODYSTRUCTURE` first and downloads only the text/HTML
/// body parts, deferring attachments until `fetch_attachment_in` is called.
pub async fn fetch_body_in(
    store: &Store,
    account: &Account,
    password: &str,
    folder: &str,
    uid: u32,
) -> Result<MessageBody> {
    with_session!(account, password, |s| fetch_body_session(store, account, &mut s, folder, uid).await)
}

/// Downloads one deferred attachment MIME section (`BODY.PEEK[<section>]`),
/// decodes its transfer encoding, caches the bytes in the local store, and
/// returns them. Returns cached bytes immediately without connecting if already
/// downloaded.
pub async fn fetch_attachment_in(
    store: &Store,
    account: &Account,
    password: &str,
    folder: &str,
    uid: u32,
    section: &str,
) -> Result<Vec<u8>> {
    let nums = parse_section_nums(section)
        .ok_or_else(|| Error::Other(format!("invalid MIME section \"{section}\"")))?;
    let mailbox_id = store.mailbox_id(account.id, folder)?;
    let encoding = match store.part_info(mailbox_id, uid, section)? {
        Some((_, Some(cached))) => return Ok(cached),
        Some((enc, None)) => enc,
        None => "7bit".to_string(),
    };
    let raw = with_session!(account, password, |s| {
        s.select(folder).await?;
        let fetches: Vec<_> = s
            .uid_fetch(uid.to_string(), format!("(UID BODY.PEEK[{section}])"))
            .await?
            .try_collect()
            .await?;
        let path = SectionPath::Part(nums.clone(), None);
        let bytes = fetches
            .iter()
            .find(|f| f.uid == Some(uid))
            .and_then(|f| f.section(&path))
            .ok_or_else(|| Error::Other(format!("attachment section {section} is no longer on the server")))?
            .to_vec();
        Ok(bytes)
    })?;
    let decoded = decode_transfer_encoding(&raw, &encoding);
    store.save_part_data(mailbox_id, uid, section, &decoded)?;
    Ok(decoded)
}

/// Marks a message read or unread, on the server and in the local copy.
pub async fn set_seen(store: &Store, account: &Account, password: &str, uid: u32, seen: bool) -> Result<()> {
    with_session!(account, password, |s| set_flag_session(store, account, &mut s, uid, "\\Seen", seen).await)
}

/// Flags or unflags a message, on the server and in the local copy.
pub async fn set_flagged(store: &Store, account: &Account, password: &str, uid: u32, flagged: bool) -> Result<()> {
    with_session!(account, password, |s| set_flag_session(store, account, &mut s, uid, "\\Flagged", flagged).await)
}

/// Moves a message out of the inbox into the account's Archive folder.
/// Returns the folder it went to.
pub async fn archive(store: &Store, account: &Account, password: &str, uid: u32) -> Result<String> {
    with_session!(account, password, |s| move_session(store, account, &mut s, uid, Role::Archive).await)
}

/// Moves a message out of the inbox into the account's Junk / Spam folder.
/// Returns the folder it went to.
pub async fn junk(store: &Store, account: &Account, password: &str, uid: u32) -> Result<String> {
    with_session!(account, password, |s| move_session(store, account, &mut s, uid, Role::Junk).await)
}

/// Moves a message to the account's Trash folder. Nothing is erased for good.
/// Returns the folder it went to.
pub async fn delete(store: &Store, account: &Account, password: &str, uid: u32) -> Result<String> {
    with_session!(account, password, |s| move_session(store, account, &mut s, uid, Role::Trash).await)
}

/// Saves a copy of a sent message in the account's Sent folder, marked read.
/// Returns the folder it went to.
pub(crate) async fn save_to_sent(account: &Account, password: &str, raw: &[u8]) -> Result<String> {
    with_session!(account, password, |s| {
        let folder = special_folder(&mut s, Role::Sent).await?;
        s.append(&folder, Some("(\\Seen)"), None, raw).await?;
        Ok(folder)
    })
}

/// Uploads the account's changed drafts to its Drafts folder and removes
/// the copies that are no longer wanted.
async fn push_drafts<S>(store: &Store, account: &Account, s: &mut Session<S>, folder: &str) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let caps = s.capabilities().await?;
    let uidplus = caps.has_str("UIDPLUS");
    for gone in store.drafts_gone(&account.name)? {
        remove_by_message_id(s, folder, &gone, uidplus).await?;
        store.draft_gone_done(&account.name, &gone)?;
    }
    for draft in store.changed_drafts(&account.name)? {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let copy_id = crate::drafts::new_copy_id(account, &draft, now.as_nanos());
        let files = store.draft_attachments(draft.id)?;
        let raw = crate::drafts::draft_raw(account, &draft, &files, &copy_id, now.as_secs() as i64);
        s.append(folder, Some("(\\Draft \\Seen)"), None, &raw).await?;
        // Record the new remote copy and queue old copy cleanup atomically so
        // an interrupted delete never leaks an orphan copy on the server.
        store.draft_uploaded_replacing(draft.id, &copy_id, draft.updated, &account.name, draft.remote_id.as_deref())?;
        if let Some(old) = &draft.remote_id {
            remove_by_message_id(s, folder, old, uidplus).await?;
            store.draft_gone_done(&account.name, old)?;
        }
    }
    Ok(())
}

/// Removes the messages with this Message-ID from a folder for good.
async fn remove_by_message_id<S>(s: &mut Session<S>, folder: &str, message_id: &str, uidplus: bool) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    // Only ever built from ids the engine stored; quotes would break the query.
    if message_id.contains(['"', '\\', '\r', '\n']) {
        return Ok(());
    }
    s.select(folder).await?;
    let query = format!("HEADER Message-ID \"<{message_id}>\"");
    let found = s.uid_search(&query).await?;
    if found.is_empty() {
        // async-imap returns an empty set for a refused UID SEARCH; confirm
        // the server accepted the search before treating the draft copy as gone.
        s.run_command_and_check_ok(format!("UID SEARCH {query}")).await?;
        return Ok(());
    }
    let mut uids: Vec<u32> = found.into_iter().collect();
    uids.sort_unstable();
    let set = uids.iter().map(|u| u.to_string()).collect::<Vec<_>>().join(",");
    let _: Vec<_> = s.uid_store(&set, "+FLAGS.SILENT (\\Deleted)").await?.try_collect().await?;
    if uidplus {
        let _: Vec<_> = s.uid_expunge(&set).await?.try_collect().await?;
    } else {
        let _: Vec<_> = s.expunge().await?.try_collect().await?;
    }
    Ok(())
}

type Special = Role;

/// The folders on the server and what each is for: by the role the server
/// reports, or failing that by the names servers commonly use.
async fn list_folders<S>(s: &mut Session<S>) -> Result<Vec<(String, Role)>>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let names: Vec<_> = s.list(Some(""), Some("*")).await?.try_collect().await?;
    Ok(classify_folders(&names))
}

/// Like `list_folders`, also returning `(MESSAGES, UNSEEN)` counts for every
/// folder in a single round-trip when the server advertises RFC 5819 `LIST-STATUS`.
async fn list_folders_with_status<S>(s: &mut Session<S>) -> Result<(Vec<(String, Role)>, HashMap<String, (u32, u32)>)>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let caps = s.capabilities().await.ok();
    let has_list_status = caps.as_ref().map(|c| c.has_str("LIST-STATUS")).unwrap_or(false);
    if has_list_status {
        let pattern = if caps.as_ref().map(|c| c.has_str("SPECIAL-USE")).unwrap_or(false) {
            "\"*\" RETURN (SPECIAL-USE STATUS (MESSAGES UNSEEN))"
        } else {
            "\"*\" RETURN (STATUS (MESSAGES UNSEEN))"
        };
        while s.unsolicited_responses.try_recv().is_ok() {}
        let listed: Option<Vec<_>> = match s.list(Some(""), Some(pattern)).await {
            Ok(stream) => stream.try_collect().await.ok(),
            Err(_) => None,
        };
        if let Some(names) = listed {
            let mut counts: HashMap<String, (u32, u32)> = HashMap::new();
            while let Ok(unsol) = s.unsolicited_responses.try_recv() {
                if let UnsolicitedResponse::Status { mailbox, attributes } = unsol {
                    let mut exists: Option<u32> = None;
                    let mut unseen: u32 = 0;
                    for attr in attributes {
                        match attr {
                            StatusAttribute::Messages(n) => exists = Some(n),
                            StatusAttribute::Unseen(n) => unseen = n,
                            _ => {}
                        }
                    }
                    if let Some(total) = exists {
                        let key = if mailbox.eq_ignore_ascii_case("INBOX") {
                            "INBOX".to_string()
                        } else {
                            mailbox
                        };
                        counts.insert(key, (total, unseen));
                    }
                }
            }
            return Ok((classify_folders(&names), counts));
        }
    }
    let folders = list_folders(s).await?;
    Ok((folders, HashMap::new()))
}

fn classify_folders(names: &[async_imap::types::Name]) -> Vec<(String, Role)> {
    let mut out: Vec<(String, Role)> = Vec::new();
    let mut all_mail_idx: Option<usize> = None;
    for n in names {
        if n.attributes().iter().any(|a| matches!(a, NameAttribute::NoSelect)) {
            continue;
        }
        let name = n.name().to_string();
        let role = if name.eq_ignore_ascii_case("INBOX") {
            Role::Inbox
        } else {
            n.attributes()
                .iter()
                .find_map(|a| match a {
                    NameAttribute::Archive => Some(Role::Archive),
                    NameAttribute::Trash => Some(Role::Trash),
                    NameAttribute::Sent => Some(Role::Sent),
                    NameAttribute::Drafts => Some(Role::Drafts),
                    NameAttribute::Junk => Some(Role::Junk),
                    _ => None,
                })
                .unwrap_or(Role::Other)
        };
        if role == Role::Other && n.attributes().iter().any(|a| matches!(a, NameAttribute::All)) {
            all_mail_idx = Some(out.len());
        }
        out.push((if role == Role::Inbox { "INBOX".to_string() } else { name }, role));
    }
    // Gmail advertises \All on All Mail (regardless of account language)
    // instead of \Archive.
    if !out.iter().any(|f| f.1 == Role::Archive) {
        if let Some(i) = all_mail_idx {
            out[i].1 = Role::Archive;
        }
    }
    // Roles the server did not report are guessed from the usual names,
    // including common hierarchy prefixes such as INBOX.Sent or INBOX/Trash.
    for role in [Role::Archive, Role::Trash, Role::Sent, Role::Drafts, Role::Junk] {
        if out.iter().any(|f| f.1 == role) {
            continue;
        }
        let mut matched = false;
        for c in usual_names(role) {
            if let Some(f) = out.iter_mut().find(|f| f.1 == Role::Other && f.0.eq_ignore_ascii_case(c)) {
                f.1 = role;
                matched = true;
                break;
            }
        }
        if !matched {
            for c in usual_names(role) {
                if let Some(f) = out.iter_mut().find(|f| {
                    f.1 == Role::Other
                        && f.0
                            .rsplit(['/', '.'])
                            .next()
                            .map(|leaf| leaf.eq_ignore_ascii_case(c))
                            .unwrap_or(false)
                }) {
                    f.1 = role;
                    break;
                }
            }
        }
    }
    out
}

fn usual_names(role: Role) -> &'static [&'static str] {
    match role {
        Role::Archive => &["Archive", "Archives", "[Gmail]/All Mail"],
        Role::Trash => &["Deleted Messages", "Trash", "Deleted Items", "[Gmail]/Trash"],
        Role::Sent => &["Sent Messages", "Sent", "Sent Items", "[Gmail]/Sent Mail"],
        Role::Drafts => &["Drafts", "[Gmail]/Drafts"],
        Role::Junk => &["Junk", "Spam", "Junk E-mail", "[Gmail]/Spam"],
        _ => &[],
    }
}

/// Finds the folder with a role such as Archive, Trash or Sent.
async fn special_folder<S>(s: &mut Session<S>, which: Special) -> Result<String>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let folders = list_folders(s).await?;
    find_special(&folders, which)
}

fn find_special(folders: &[(String, Role)], which: Special) -> Result<String> {
    let label = match which {
        Role::Archive => "Archive",
        Role::Trash => "Trash",
        Role::Sent => "Sent",
        Role::Junk => "Junk",
        _ => "such",
    };
    folders
        .iter()
        .find(|f| f.1 == which)
        .map(|f| f.0.clone())
        .ok_or_else(|| Error::Other(format!("this account has no {label} folder")))
}

async fn set_flag_session<S>(
    store: &Store,
    account: &Account,
    s: &mut Session<S>,
    uid: u32,
    flag: &str,
    on: bool,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let mailbox_id = store.mailbox_id(account.id, "INBOX")?;
    let Some((_, seen, flagged)) = store.uids(mailbox_id)?.into_iter().find(|k| k.0 == uid) else {
        return Err(Error::Other(format!("message {uid} is not in the inbox")));
    };
    s.select("INBOX").await?;
    server_set_flag_selected(s, &uid.to_string(), flag, on).await?;
    let (seen, flagged) = if flag == "\\Seen" { (on, flagged) } else { (seen, on) };
    store.set_flags(mailbox_id, uid, seen, flagged)?;
    Ok(())
}

async fn move_session<S>(
    store: &Store,
    account: &Account,
    s: &mut Session<S>,
    uid: u32,
    to: Special,
) -> Result<String>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let mailbox_id = store.mailbox_id(account.id, "INBOX")?;
    if !store.uids(mailbox_id)?.iter().any(|k| k.0 == uid) {
        return Err(Error::Other(format!("message {uid} is not in the inbox")));
    }
    let folder = special_folder(s, to).await?;
    let caps = s.capabilities().await?;
    s.select("INBOX").await?;
    server_move_selected(s, &uid.to_string(), &folder, caps.has_str("MOVE"), caps.has_str("UIDPLUS")).await?;
    store.remove_message(mailbox_id, uid)?;
    Ok(folder)
}

/// Sets or clears one flag on the currently selected folder for a UID sequence set.
async fn server_set_flag_selected<S>(s: &mut Session<S>, set: &str, flag: &str, on: bool) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let query = format!("{}FLAGS.SILENT ({flag})", if on { "+" } else { "-" });
    let _: Vec<_> = s.uid_store(set, query).await?.try_collect().await?;
    Ok(())
}

/// Removes one or more messages from the currently selected folder for good.
async fn server_expunge_selected<S>(
    s: &mut Session<S>,
    folder: &str,
    uids: &[u32],
    uidplus: bool,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let set = uids.iter().map(|u| u.to_string()).collect::<Vec<_>>().join(",");
    let found: Vec<_> = s.uid_fetch(&set, "(UID)").await?.try_collect().await?;
    let present: std::collections::HashSet<u32> = found.iter().filter_map(|f| f.uid).collect();
    if uids.len() == 1 && !present.contains(&uids[0]) {
        return Err(Error::Other(format!("message {} is no longer in {folder}", uids[0])));
    }
    if present.len() < uids.len() {
        return Err(Error::Other(format!("some messages are no longer in {folder}")));
    }
    let _: Vec<_> = s.uid_store(&set, "+FLAGS.SILENT (\\Deleted)").await?.try_collect().await?;
    if uidplus {
        let _: Vec<_> = s.uid_expunge(&set).await?.try_collect().await?;
    } else {
        let _: Vec<_> = s.expunge().await?.try_collect().await?;
    }
    Ok(())
}

/// Creates a folder on the server and records it locally.
pub async fn create_folder(store: &Store, account: &Account, password: &str, name: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::Other("a folder needs a name".into()));
    }
    let encoded = crate::names::encode(name);
    with_session!(account, password, |s| {
        s.create(&encoded).await?;
        let _ = s.subscribe(&encoded).await;
        let folders = list_folders(&mut s).await?;
        store.set_folders(account.id, &folders)?;
        Ok(())
    })
}

/// Renames a folder on the server. The local copy keeps its mail.
pub async fn rename_folder(store: &Store, account: &Account, password: &str, from: &str, to: &str) -> Result<()> {
    let to = to.trim();
    if to.is_empty() {
        return Err(Error::Other("a folder needs a name".into()));
    }
    ordinary_folder(store, account, from)?;
    let encoded = crate::names::encode(to);
    with_session!(account, password, |s| {
        s.rename(from, &encoded).await?;
        store.rename_mailbox(account.id, from, &encoded)?;
        let folders = list_folders(&mut s).await?;
        store.set_folders(account.id, &folders)?;
        Ok(())
    })
}

/// Deletes a folder and the mail in it from the server and this computer.
/// Only folders of your own can be deleted, never the inbox, Sent, Trash
/// and the like.
pub async fn delete_folder(store: &Store, account: &Account, password: &str, name: &str) -> Result<()> {
    ordinary_folder(store, account, name)?;
    with_session!(account, password, |s| {
        s.delete(name).await?;
        let folders = list_folders(&mut s).await?;
        store.set_folders(account.id, &folders)?;
        Ok(())
    })
}

fn ordinary_folder(store: &Store, account: &Account, name: &str) -> Result<()> {
    match store.folders(account)?.into_iter().find(|f| f.name == name) {
        Some(f) if f.role == Role::Other => Ok(()),
        Some(_) => Err(Error::Other(format!("{name} is a folder the mail service needs"))),
        None => Err(Error::Other(format!("there is no folder called {name}"))),
    }
}

/// Brings in up to `count` more of a folder's older messages, for a folder
/// whose first sync took only the newest ones. Returns how many were added.
pub async fn load_older(store: &Store, account: &Account, password: &str, folder: &str, count: u32) -> Result<u32> {
    let mailbox_id = store.mailbox_id(account.id, folder)?;
    let floor = store.floor_uid(mailbox_id)?;
    if floor <= 1 || count == 0 {
        return Ok(0);
    }
    with_session!(account, password, |s, qresync| {
        s.select(folder).await?;
        // Where the oldest loaded message sits in the folder.
        let at: Vec<_> = s.uid_fetch(format!("{floor}:*"), "(UID)").await?.try_collect().await?;
        let Some(position) = at.iter().map(|f| f.message).min() else { return Ok(0) };
        if position <= 1 {
            store.set_floor_uid(mailbox_id, 1)?;
            return Ok(0);
        }
        let from = position.saturating_sub(count).max(1);
        let older: Vec<_> = s
            .fetch(format!("{from}:{}", position - 1), "(UID)")
            .await?
            .try_collect()
            .await?;
        let Some(new_floor) = older.iter().filter_map(|f| f.uid).min() else { return Ok(0) };
        store.set_floor_uid(mailbox_id, if from == 1 { 1 } else { new_floor })?;
        // The sync fills in everything between the new floor and the old.
        Ok(sync_mailbox(store, account, &mut s, folder, qresync).await?.added)
    })
}

/// Moves messages in `set` from the currently selected folder to `folder`.
async fn server_move_selected<S>(
    s: &mut Session<S>,
    set: &str,
    folder: &str,
    has_move: bool,
    has_uidplus: bool,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    if has_move {
        s.uid_mv(set, folder).await?;
    } else {
        // Older servers: copy, mark the originals deleted, then remove them.
        s.uid_copy(set, folder).await?;
        let _: Vec<_> = s
            .uid_store(set, "+FLAGS.SILENT (\\Deleted)")
            .await?
            .try_collect()
            .await?;
        if has_uidplus {
            // Removes only these messages.
            let _: Vec<_> = s.uid_expunge(set).await?.try_collect().await?;
        } else {
            let _: Vec<_> = s.expunge().await?.try_collect().await?;
        }
    }
    Ok(())
}

/// True when the server understood the request and said no. Such an action
/// will never succeed, unlike one that failed because the connection dropped.
fn refused(e: &Error) -> bool {
    matches!(
        e,
        Error::Other(_)
            | Error::Imap(async_imap::error::Error::No(_))
            | Error::Imap(async_imap::error::Error::Bad(_))
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BatchKind {
    Seen(bool),
    Flagged(bool),
    Archive,
    Junk,
    Delete,
    Move(String),
}

impl BatchKind {
    fn from_pending(p: &Pending) -> (BatchKind, u32) {
        match p {
            Pending::Act(Action::SetSeen { uid, seen }) => (BatchKind::Seen(*seen), *uid),
            Pending::Act(Action::SetFlagged { uid, flagged }) => (BatchKind::Flagged(*flagged), *uid),
            Pending::Act(Action::Archive { uid }) => (BatchKind::Archive, *uid),
            Pending::Act(Action::Junk { uid }) => (BatchKind::Junk, *uid),
            Pending::Act(Action::Delete { uid }) => (BatchKind::Delete, *uid),
            Pending::Move { uid, to } => (BatchKind::Move(to.clone()), *uid),
        }
    }
}

async fn run_pending_batch<S>(
    s: &mut Session<S>,
    folder: &str,
    kind: &BatchKind,
    uids: &[u32],
    has_move: bool,
    has_uidplus: bool,
    folders: &Option<Vec<(String, Role)>>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let set = uids.iter().map(|u| u.to_string()).collect::<Vec<_>>().join(",");
    match kind {
        BatchKind::Seen(on) => server_set_flag_selected(s, &set, "\\Seen", *on).await,
        BatchKind::Flagged(on) => server_set_flag_selected(s, &set, "\\Flagged", *on).await,
        BatchKind::Archive => {
            let to = find_special(folders.as_deref().unwrap_or(&[]), Role::Archive)?;
            server_move_selected(s, &set, &to, has_move, has_uidplus).await
        }
        BatchKind::Junk => {
            let to = find_special(folders.as_deref().unwrap_or(&[]), Role::Junk)?;
            if to == folder {
                Ok(())
            } else {
                server_move_selected(s, &set, &to, has_move, has_uidplus).await
            }
        }
        BatchKind::Delete => {
            let to = find_special(folders.as_deref().unwrap_or(&[]), Role::Trash)?;
            if to == folder {
                server_expunge_selected(s, folder, uids, has_uidplus).await
            } else {
                server_move_selected(s, &set, &to, has_move, has_uidplus).await
            }
        }
        BatchKind::Move(to) => server_move_selected(s, &set, to, has_move, has_uidplus).await,
    }
}

/// Carries out the actions queued for one folder while offline, oldest first,
/// batching consecutive identical actions into UID sequence sets.
async fn send_pending<S>(
    store: &Store,
    account: &Account,
    s: &mut Session<S>,
    folder: &str,
    report: &mut SyncReport,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let items: Vec<(i64, BatchKind, u32)> = store
        .pending(account.id)?
        .into_iter()
        .filter(|(_, in_folder, _)| in_folder == folder)
        .map(|(id, _, p)| {
            let (kind, uid) = BatchKind::from_pending(&p);
            (id, kind, uid)
        })
        .collect();
    if items.is_empty() {
        return Ok(());
    }

    let caps = s.capabilities().await?;
    let has_move = caps.has_str("MOVE");
    let has_uidplus = caps.has_str("UIDPLUS");
    let needs_folders = items
        .iter()
        .any(|(_, k, _)| matches!(k, BatchKind::Archive | BatchKind::Junk | BatchKind::Delete));
    let folders = if needs_folders {
        Some(list_folders(s).await?)
    } else {
        None
    };
    s.select(folder).await?;

    // Group consecutive identical actions into batches of up to 100 UIDs.
    let mut batches: Vec<(BatchKind, Vec<(i64, u32)>)> = Vec::new();
    for (id, kind, uid) in items {
        if let Some((last_kind, entries)) = batches.last_mut() {
            if *last_kind == kind && entries.len() < 100 {
                entries.push((id, uid));
                continue;
            }
        }
        batches.push((kind, vec![(id, uid)]));
    }

    for (kind, entries) in batches {
        let uids: Vec<u32> = entries.iter().map(|(_, u)| *u).collect();
        match run_pending_batch(s, folder, &kind, &uids, has_move, has_uidplus, &folders).await {
            Ok(()) => {
                store.in_transaction(|| {
                    for (id, _) in &entries {
                        store.clear_pending(*id)?;
                    }
                    Ok(())
                })?;
                report.actions_sent += entries.len() as u32;
            }
            Err(e) if refused(&e) && entries.len() > 1 => {
                // One refused UID in a batch should not discard the valid ones:
                // fall back to one-by-one for this batch.
                for (id, uid) in entries {
                    match run_pending_batch(s, folder, &kind, &[uid], has_move, has_uidplus, &folders).await {
                        Ok(()) => {
                            store.clear_pending(id)?;
                            report.actions_sent += 1;
                        }
                        Err(err) if refused(&err) => {
                            store.clear_pending(id)?;
                            report.actions_failed += 1;
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            Err(e) if refused(&e) => {
                store.in_transaction(|| {
                    for (id, _) in &entries {
                        store.clear_pending(*id)?;
                    }
                    Ok(())
                })?;
                report.actions_failed += entries.len() as u32;
            }
            // The connection failed: keep this and the rest for next time.
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

async fn tcp(account: &Account) -> Result<TcpStream> {
    let addr = (account.host.as_str(), account.port);
    let fut = TcpStream::connect(addr);
    match tokio::time::timeout(std::time::Duration::from_secs(20), fut).await {
        Ok(Ok(s)) => Ok(s),
        Ok(Err(e)) => Err(Error::Connect(e.to_string())),
        Err(_) => Err(Error::Connect("timed out".into())),
    }
}

async fn plain_stream(account: &Account) -> Result<TcpStream> {
    // Never send a password unencrypted to another machine.
    if !is_loopback(&account.host) {
        return Err(Error::Connect(
            "refusing an unencrypted connection to a server that is not on this computer".into(),
        ));
    }
    tcp(account).await
}

fn tls_client_config() -> Result<Arc<ClientConfig>> {
    static CONFIG: std::sync::OnceLock<Arc<ClientConfig>> = std::sync::OnceLock::new();
    if let Some(c) = CONFIG.get() {
        return Ok(c.clone());
    }
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // ring builds with a plain C compiler; the newer default needs extra build tools.
    #[allow(deprecated)]
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let config = Arc::new(
        ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| Error::Connect(e.to_string()))?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let _ = CONFIG.set(config.clone());
    Ok(config)
}

async fn tls_stream(account: &Account) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let config = tls_client_config()?;
    let name = ServerName::try_from(account.host.clone())
        .map_err(|e| Error::Connect(format!("bad server name: {e}")))?;
    let tcp = tcp(account).await?;
    TlsConnector::from(config)
        .connect(name, tcp)
        .await
        .map_err(|e| Error::Connect(e.to_string()))
}

async fn starttls_stream(account: &Account) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let config = tls_client_config()?;
    let name = ServerName::try_from(account.host.clone())
        .map_err(|e| Error::Connect(format!("bad server name: {e}")))?;
    let tcp = tcp(account).await?;
    let mut client = async_imap::Client::new(tcp);
    client
        .read_response()
        .await?
        .ok_or_else(|| Error::Connect("the server closed the connection".into()))?;
    client
        .run_command_and_check_ok("STARTTLS", None)
        .await
        .map_err(|e| Error::Connect(format!("STARTTLS failed: {e}")))?;
    let tcp = client.into_inner();
    TlsConnector::from(config)
        .connect(name, tcp)
        .await
        .map_err(|e| Error::Connect(e.to_string()))
}

fn classify_sign_in_error(e: async_imap::error::Error) -> Error {
    match e {
        async_imap::error::Error::Io(io) => Error::Connect(io.to_string()),
        async_imap::error::Error::ConnectionLost => Error::Connect("the server closed the connection".into()),
        other => Error::SignIn(other.to_string()),
    }
}

async fn sign_in_client<S>(client: async_imap::Client<S>, account: &Account, password: &str) -> Result<Session<S>>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    if account.oauth {
        // Here the "password" is a short-lived access token.
        let auth = XOAuth2 {
            response: format!("user={}\x01auth=Bearer {}\x01\x01", account.username, password),
            sent: false,
        };
        return client
            .authenticate("XOAUTH2", auth)
            .await
            .map_err(|(e, _)| classify_sign_in_error(e));
    }
    client
        .login(&account.username, password)
        .await
        .map_err(|(e, _)| classify_sign_in_error(e))
}

async fn sign_in<S>(stream: S, account: &Account, password: &str) -> Result<Session<S>>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let mut client = async_imap::Client::new(stream);
    client
        .read_response()
        .await?
        .ok_or_else(|| Error::Connect("the server closed the connection".into()))?;
    sign_in_client(client, account, password).await
}

async fn sign_in_starttls(
    account: &Account,
    password: &str,
) -> Result<Session<tokio_rustls::client::TlsStream<TcpStream>>> {
    let tls = starttls_stream(account).await?;
    // The greeting was already read before STARTTLS; RFC 3501 sends no second greeting.
    sign_in_client(async_imap::Client::new(tls), account, password).await
}

struct XOAuth2 {
    response: String,
    sent: bool,
}

impl async_imap::Authenticator for XOAuth2 {
    type Response = String;
    fn process(&mut self, _challenge: &[u8]) -> Self::Response {
        // A second challenge means the server refused the token and is
        // waiting for an empty line before it says so.
        if self.sent {
            return String::new();
        }
        self.sent = true;
        self.response.clone()
    }
}

/// Signs in fresh to verify an account's credentials, and caches the warm
/// session in the pool so the immediate first sync reuses it.
pub async fn check_sign_in(account: &Account, password: &str) -> Result<()> {
    let (key, session, qresync) = connect_fresh_session(account, password).await?;
    return_session(key, session, qresync);
    Ok(())
}

fn flags_of(f: &async_imap::types::Fetch) -> (bool, bool) {
    let mut seen = false;
    let mut flagged = false;
    for flag in f.flags() {
        match flag {
            Flag::Seen => seen = true,
            Flag::Flagged => flagged = true,
            _ => {}
        }
    }
    (seen, flagged)
}

fn format_seen_state(modseq: u64, exists: u32, uid_next: u32, uid_validity: Option<u32>, floor: u32) -> String {
    format!("{modseq}/{exists}/{uid_next}/{}/{floor}", uid_validity.unwrap_or(0))
}

fn parse_seen_state(s: &str) -> Option<(u64, u32, u32, u32, u32)> {
    let mut parts = s.split('/');
    let modseq: u64 = parts.next()?.parse().ok()?;
    let exists: u32 = parts.next()?.parse().ok()?;
    let uid_next: u32 = parts.next()?.parse().ok()?;
    let uid_validity: u32 = parts.next()?.parse().ok()?;
    let floor: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((modseq, exists, uid_next, uid_validity, floor))
}

async fn select_folder_best<S>(s: &mut Session<S>, folder: &str, has_condstore: bool) -> Result<async_imap::types::Mailbox>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    if has_condstore {
        Ok(s.select_condstore(folder).await?)
    } else {
        Ok(s.select(folder).await?)
    }
}

struct ParsedHeaders {
    subject: String,
    from_name: String,
    from_addr: String,
    date: i64,
    message_id: Option<String>,
    root: Option<String>,
    recipients: String,
    seen: bool,
    flagged: bool,
    size: u32,
}

fn parse_header_fetch(f: &async_imap::types::Fetch) -> ParsedHeaders {
    let (seen, flagged) = flags_of(f);
    let header = f.header().unwrap_or_default();
    let parsed = MessageParser::default().parse_headers(header);
    let recipients = parsed
        .as_ref()
        .and_then(|m| m.to())
        .map(|a| a.iter().filter_map(|x| x.address()).collect::<Vec<_>>().join(", "))
        .unwrap_or_default();
    let (subject, from_name, from_addr, date, message_id, root) = match &parsed {
        Some(m) => {
            let from = m.from().and_then(|l| l.first());
            (
                m.subject().unwrap_or("").to_string(),
                from.as_ref().and_then(|a| a.name()).unwrap_or("").to_string(),
                from.as_ref().and_then(|a| a.address()).unwrap_or("").to_string(),
                m.date().map(|d| d.to_timestamp()),
                m.message_id().map(|s| s.to_string()),
                // The first entry in References is the message that started
                // the conversation; In-Reply-To is the fallback.
                first_id(m.references()).or_else(|| first_id(m.in_reply_to())),
            )
        }
        None => (String::new(), String::new(), String::new(), None, None, None),
    };
    let date = date
        .or_else(|| f.internal_date().map(|d| d.timestamp()))
        .unwrap_or(0);
    ParsedHeaders {
        subject,
        from_name,
        from_addr,
        date,
        message_id,
        root,
        recipients,
        seen,
        flagged,
        size: f.size.unwrap_or(0),
    }
}

/// Searches a folder on the IMAP server using `UID SEARCH`, so mail older than
/// the locally cached window can still be found. Already-stored matches come
/// from SQLite; uncached matches have their headers fetched on demand.
pub async fn search_server(
    store: &Store,
    account: &Account,
    password: &str,
    folder: &str,
    query: &str,
    limit: u32,
) -> Result<Vec<crate::store::MessageSummary>> {
    let Some(criteria) = build_imap_search(query) else {
        return Ok(Vec::new());
    };
    if limit == 0 {
        return Ok(Vec::new());
    }
    with_session!(account, password, |s| {
        s.select(folder).await?;
        let found = s.uid_search(&criteria).await?;
        // The IMAP library reports a refused search as "nothing found". Text
        // beyond plain ASCII is sent as UTF-8, which strict servers refuse,
        // so an empty result for such text is asked about once more in a
        // way that shows the refusal, to say so plainly.
        if found.is_empty() && criteria.starts_with("CHARSET ") {
            let refused = matches!(
                s.run_command_and_check_ok(format!("UID SEARCH {criteria}")).await,
                Err(async_imap::error::Error::Bad(_)) | Err(async_imap::error::Error::No(_))
            );
            if refused {
                return Err(Error::Other(
                    "this mail server cannot search for accented or non-English text; \
                     the mail already on this computer can still be searched"
                        .into(),
                ));
            }
        }
        let mut uids: Vec<u32> = found.into_iter().collect();
        uids.sort_unstable_by(|a, b| b.cmp(a));
        uids.truncate(limit as usize);
        let mut results = Vec::with_capacity(uids.len());
        let mut uncached = Vec::new();
        for uid in uids {
            if let Some(local) = store.message_in(account, folder, uid)? {
                results.push(local);
            } else {
                uncached.push(uid);
            }
        }
        for chunk in uncached.chunks(100) {
            let set = chunk.iter().map(|u| u.to_string()).collect::<Vec<_>>().join(",");
            let fetches: Vec<_> = s
                .uid_fetch(set, "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER])")
                .await?
                .try_collect()
                .await?;
            for f in &fetches {
                let Some(uid) = f.uid else { continue };
                let p = parse_header_fetch(f);
                let thread_key = p
                    .root
                    .or_else(|| p.message_id.clone())
                    .unwrap_or_else(|| format!("remote:{}:{folder}:{uid}", account.id));
                results.push(crate::store::MessageSummary {
                    uid,
                    subject: p.subject,
                    from_name: p.from_name,
                    from_addr: p.from_addr,
                    date: p.date,
                    seen: p.seen,
                    flagged: p.flagged,
                    size: p.size,
                    has_body: false,
                    message_id: p.message_id,
                    account: account.name.clone(),
                    thread_key,
                    preview: String::new(),
                    folder: folder.to_string(),
                    to: p.recipients,
                    has_attachments: false,
                });
            }
        }
        results.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| b.uid.cmp(&a.uid)));
        results.truncate(limit as usize);
        Ok(results)
    })
}

fn imap_quote(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\0')
        .collect();
    let escaped = cleaned.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn build_imap_search(query: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut has_non_ascii = false;
    for term in query.split_whitespace() {
        if !term.is_ascii() {
            has_non_ascii = true;
        }
        match term.split_once(':') {
            Some((key, value)) if !value.is_empty() => match key.to_ascii_lowercase().as_str() {
                "from" => parts.push(format!("FROM {}", imap_quote(value))),
                "to" => parts.push(format!("TO {}", imap_quote(value))),
                "subject" => parts.push(format!("SUBJECT {}", imap_quote(value))),
                "is" => match value.to_ascii_lowercase().as_str() {
                    "unread" => parts.push("UNSEEN".into()),
                    "read" => parts.push("SEEN".into()),
                    "flagged" | "starred" => parts.push("FLAGGED".into()),
                    _ => {}
                },
                "in" | "account" | "has" => {}
                _ => parts.push(format!("TEXT {}", imap_quote(term))),
            },
            _ => parts.push(format!("TEXT {}", imap_quote(term))),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let joined = parts.join(" ");
    if has_non_ascii {
        Some(format!("CHARSET UTF-8 {joined}"))
    } else {
        Some(joined)
    }
}

async fn sync_mailbox<S>(
    store: &Store,
    account: &Account,
    s: &mut Session<S>,
    folder: &str,
    qresync_enabled: bool,
) -> Result<SyncReport>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let mut report = SyncReport::default();
    let mailbox_id = store.mailbox_id(account.id, folder)?;
    let has_condstore = s.capabilities().await.map(|c| c.has_str("CONDSTORE")).unwrap_or(false);

    // A changed UIDVALIDITY voids every stored message number, including
    // the ones queued actions refer to, so check it before sending those.
    let first = select_folder_best(s, folder, has_condstore).await?;
    if let (Some(v), Some(old)) = (first.uid_validity, store.uid_validity(mailbox_id)?) {
        if old != v {
            report.actions_failed += store.clear_pending_in(account.id, folder)?;
        }
    }

    // 0. Carry out what was done offline, so the steps below see the result.
    send_pending(store, account, s, folder, &mut report).await?;

    let mailbox = select_folder_best(s, folder, has_condstore).await?;
    report.total_on_server = mailbox.exists;

    // A changed UIDVALIDITY means every stored message number is void.
    if let Some(v) = mailbox.uid_validity {
        match store.uid_validity(mailbox_id)? {
            Some(old) if old != v => {
                store.clear_mailbox(mailbox_id)?;
                report.rebuilt = true;
            }
            _ => {}
        }
        store.set_uid_validity(mailbox_id, v)?;
    }

    // Where the server keeps a change counter, an unchanged counter means
    // there is nothing to read: skip the whole comparison.
    let prev_state = store.seen_state(mailbox_id)?;
    let current_floor = store.floor_uid(mailbox_id)?;
    let state_now = mailbox.highest_modseq.map(|m| {
        format_seen_state(m, mailbox.exists, mailbox.uid_next.unwrap_or(0), mailbox.uid_validity, current_floor)
    });
    let untouched = report.actions_sent == 0 && report.actions_failed == 0 && !report.rebuilt;
    if untouched && state_now.is_some() && state_now == prev_state {
        report.unchanged = true;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        store.mark_synced(mailbox_id, now)?;
        report.not_loaded = mailbox.exists.saturating_sub(store.uids(mailbox_id)?.len() as u32);
        return Ok(report);
    }
    // Until this sync has finished, the stored state proves nothing.
    store.set_seen_state(mailbox_id, None)?;

    // 1. Discover loaded range and list any newly arrived UIDs first.
    let known = store.uids(mailbox_id)?;
    let max_uid = known.iter().map(|k| k.0).max().unwrap_or(0);
    // A large folder seen for the first time: take only its newest part.
    if known.is_empty() && report.rebuilt {
        store.set_floor_uid(mailbox_id, 1)?;
    }
    if known.is_empty() && mailbox.exists > FIRST_SYNC_WINDOW && store.floor_uid(mailbox_id)? <= 1 {
        let first: Vec<_> = s
            .fetch((mailbox.exists - FIRST_SYNC_WINDOW + 1).to_string(), "(UID)")
            .await?
            .try_collect()
            .await?;
        if let Some(uid) = first.iter().find_map(|f| f.uid) {
            store.set_floor_uid(mailbox_id, uid)?;
        }
    }
    let floor = store.floor_uid(mailbox_id)?;

    let mut fresh: Vec<u32> = Vec::new();
    if mailbox.exists > 0 {
        let start = max_uid.saturating_add(1).max(floor);
        // Fetch just the new UIDs first so large first syncs stream headers in
        // bounded chunks instead of buffering 1,000+ headers in memory at once.
        let arrived: Vec<_> = s
            .uid_fetch(format!("{start}:*"), "(UID)")
            .await?
            .try_collect()
            .await?;
        fresh = arrived
            .iter()
            .filter_map(|f| f.uid)
            .filter(|&uid| uid > max_uid && uid >= floor)
            .collect();
        fresh.sort_unstable();
        fresh.dedup();
    }

    // 2. Messages already stored: pick up flag changes and deletions.
    //    - With QRESYNC enabled (RFC 7162): `CHANGEDSINCE <modseq> VANISHED`
    //      delivers both modified flags and expunged UIDs (`* VANISHED`) in one
    //      incremental round-trip without scanning every UID.
    //    - With CONDSTORE alone when no messages were deleted since last sync
    //      (`exists == prev_exists + fresh.len()`): `CHANGEDSINCE <modseq>`.
    //    - Otherwise: full `(UID FLAGS)` scan over `floor:max_uid`.
    enum DiffMode {
        Qresync(u64),
        ChangedSince(u64),
        FullScan,
    }
    let diff_mode = if has_condstore
        && !report.rebuilt
        && report.actions_failed == 0
        && max_uid >= floor
        && max_uid > 0
    {
        match (prev_state.as_deref().and_then(parse_seen_state), mailbox.uid_validity) {
            (Some((prev_modseq, prev_exists, _, prev_v, prev_floor)), Some(v))
                if prev_modseq > 0 && prev_v == v && prev_floor == floor =>
            {
                if qresync_enabled {
                    DiffMode::Qresync(prev_modseq)
                } else if mailbox.exists == prev_exists.saturating_add(fresh.len() as u32) {
                    DiffMode::ChangedSince(prev_modseq)
                } else {
                    DiffMode::FullScan
                }
            }
            _ => DiffMode::FullScan,
        }
    } else {
        DiffMode::FullScan
    };

    // Messages the server has in the known range that the local copy lacks,
    // for example after a queued archive or delete was refused.
    let mut missing: Vec<u32> = Vec::new();
    match diff_mode {
        DiffMode::Qresync(since_modseq) => {
            // Drain any stale unsolicited responses before requesting VANISHED.
            while s.unsolicited_responses.try_recv().is_ok() {}
            let fetches: Vec<_> = s
                .uid_fetch(
                    format!("{floor}:{max_uid}"),
                    format!("(UID FLAGS) (CHANGEDSINCE {since_modseq} VANISHED)"),
                )
                .await?
                .try_collect()
                .await?;
            let mut vanished_ranges: Vec<std::ops::RangeInclusive<u32>> = Vec::new();
            while let Ok(unsol) = s.unsolicited_responses.try_recv() {
                if let UnsolicitedResponse::Other(resp) = unsol {
                    if let Response::Vanished { uids, .. } = resp.parsed() {
                        vanished_ranges.extend(uids.iter().cloned());
                    }
                }
            }
            let local_flags: HashMap<u32, (bool, bool)> = known.into_iter().map(|(u, s, f)| (u, (s, f))).collect();
            let vanished = expand_vanished_in(&vanished_ranges, &local_flags);
            let vanished_set: std::collections::HashSet<u32> = vanished.iter().copied().collect();
            store.in_transaction(|| {
                for uid in &vanished {
                    store.remove_message(mailbox_id, *uid)?;
                    report.removed += 1;
                }
                for f in &fetches {
                    if let Some(uid) = f.uid {
                        if vanished_set.contains(&uid) {
                            continue;
                        }
                        let (s_seen, s_flagged) = flags_of(f);
                        if let Some(&(seen, flagged)) = local_flags.get(&uid) {
                            if s_seen != seen || s_flagged != flagged {
                                store.set_flags(mailbox_id, uid, s_seen, s_flagged)?;
                                report.flags_changed += 1;
                            }
                        }
                    }
                }
                Ok(())
            })?;
        }
        DiffMode::ChangedSince(since_modseq) => {
            let fetches: Vec<_> = s
                .uid_fetch(
                    format!("{floor}:{max_uid}"),
                    format!("(UID FLAGS) (CHANGEDSINCE {since_modseq})"),
                )
                .await?
                .try_collect()
                .await?;
            let local_flags: HashMap<u32, (bool, bool)> = known.into_iter().map(|(u, s, f)| (u, (s, f))).collect();
            store.in_transaction(|| {
                for f in &fetches {
                    if let Some(uid) = f.uid {
                        let (s_seen, s_flagged) = flags_of(f);
                        if let Some(&(seen, flagged)) = local_flags.get(&uid) {
                            if s_seen != seen || s_flagged != flagged {
                                store.set_flags(mailbox_id, uid, s_seen, s_flagged)?;
                                report.flags_changed += 1;
                            }
                        }
                    }
                }
                Ok(())
            })?;
        }
        DiffMode::FullScan if max_uid >= floor && max_uid > 0 => {
            let fetches: Vec<_> = s
                .uid_fetch(format!("{floor}:{max_uid}"), "(UID FLAGS)")
                .await?
                .try_collect()
                .await?;
            let mut server: HashMap<u32, (bool, bool)> = HashMap::new();
            for f in &fetches {
                if let Some(uid) = f.uid {
                    server.insert(uid, flags_of(f));
                }
            }
            let have: std::collections::HashSet<u32> = known.iter().map(|k| k.0).collect();
            missing = server.keys().copied().filter(|u| !have.contains(u)).collect();
            missing.sort_unstable();
            store.in_transaction(|| {
                for (uid, seen, flagged) in known {
                    match server.get(&uid) {
                        None => {
                            store.remove_message(mailbox_id, uid)?;
                            report.removed += 1;
                        }
                        Some(&(s_seen, s_flagged)) if s_seen != seen || s_flagged != flagged => {
                            store.set_flags(mailbox_id, uid, s_seen, s_flagged)?;
                            report.flags_changed += 1;
                        }
                        _ => {}
                    }
                }
                Ok(())
            })?;
        }
        DiffMode::FullScan => {}
    }

    // 3. Download headers for newly arrived and missing messages in 200-UID chunks.
    let mut new_uids: Vec<(u32, u32)> = Vec::new();
    let mut sets: Vec<String> = Vec::new();
    for chunk in fresh.chunks(200) {
        sets.push(chunk.iter().map(|u| u.to_string()).collect::<Vec<_>>().join(","));
    }
    for chunk in missing.chunks(200) {
        sets.push(chunk.iter().map(|u| u.to_string()).collect::<Vec<_>>().join(","));
    }
    for set in sets {
        let fetches: Vec<_> = s
            .uid_fetch(set, "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER])")
            .await?
            .try_collect()
            .await?;
        store.in_transaction(|| {
            for f in &fetches {
                let Some(uid) = f.uid else { continue };
                // "n:*" always includes the newest message, even when it is older than n.
                if (uid <= max_uid && !missing.contains(&uid)) || uid < floor {
                    continue;
                }
                let p = parse_header_fetch(f);
                // A reply whose References were cut short still names its parent:
                // follow the parent into the conversation it belongs to.
                let thread_key = match p.root {
                    Some(root) => store.thread_of(account.id, &root)?.unwrap_or(root),
                    None => p.message_id.clone().unwrap_or_else(|| format!("uid:{mailbox_id}:{uid}")),
                };
                store.insert_message(
                    mailbox_id,
                    uid,
                    &p.subject,
                    &p.from_name,
                    &p.from_addr,
                    p.date,
                    p.seen,
                    p.flagged,
                    p.size,
                    p.message_id.as_deref(),
                    &thread_key,
                    &p.recipients,
                )?;
                if let Some(id) = &p.message_id {
                    store.adopt_thread(account.id, id, &thread_key)?;
                }
                report.added += 1;
                new_uids.push((uid, p.size));
            }
            Ok(())
        })?;
    }

    // 4. Download the text of new messages, newest first, so they can be read
    //    and searched offline. Very large ones wait until they are opened.
    //    Messages an earlier sync had no room for are caught up on here.
    new_uids.retain(|(_, size)| *size <= BODY_DOWNLOAD_MAX_BYTES);
    for waiting in store.without_body(mailbox_id, BODY_DOWNLOAD_MAX_BYTES, BODY_DOWNLOAD_MAX_COUNT)? {
        if !new_uids.iter().any(|n| n.0 == waiting.0) {
            new_uids.push(waiting);
        }
    }
    new_uids.sort_by_key(|a| std::cmp::Reverse(a.0));
    new_uids.truncate(BODY_DOWNLOAD_MAX_COUNT);
    for chunk in new_uids.chunks(50) {
        let set = chunk.iter().map(|(u, _)| u.to_string()).collect::<Vec<_>>().join(",");
        let fetches: Vec<_> = s
            .uid_fetch(set, "(UID BODY.PEEK[])")
            .await?
            .try_collect()
            .await?;
        store.in_transaction(|| {
            for f in &fetches {
                if let (Some(uid), Some(raw)) = (f.uid, f.body()) {
                    let (text, html) = parse_body(raw);
                    store.save_body(mailbox_id, uid, &text, html.as_deref(), raw)?;
                    report.bodies_downloaded += 1;
                }
            }
            Ok(())
        })?;
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    store.mark_synced(mailbox_id, now)?;
    report.not_loaded = mailbox.exists.saturating_sub(store.uids(mailbox_id)?.len() as u32);
    // Remember the server's state only when every message that could be
    // kept offline has been, so the short cut never leaves any behind.
    if store.without_body(mailbox_id, BODY_DOWNLOAD_MAX_BYTES, 1)?.is_empty() {
        let final_state = mailbox.highest_modseq.map(|m| {
            format_seen_state(m, mailbox.exists, mailbox.uid_next.unwrap_or(0), mailbox.uid_validity, floor)
        });
        store.set_seen_state(mailbox_id, final_state.as_deref())?;
    }
    Ok(report)
}

const MAX_INLINE_CID_BYTES: u32 = 256 * 1024;
const MAX_INLINE_CID_PARTS: usize = 8;

async fn fetch_body_session<S>(
    store: &Store,
    account: &Account,
    s: &mut Session<S>,
    folder: &str,
    uid: u32,
) -> Result<MessageBody>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    s.select(folder).await?;
    let mailbox_id = store.mailbox_id(account.id, folder)?;

    // For large non-Draft messages, inspect BODYSTRUCTURE first so we can open
    // the email immediately by fetching only text/HTML parts + headers and
    // deferring multi-MB attachments until clicked.
    let is_drafts = store
        .folder_with_role(account, Role::Drafts)?
        .map(|d| d == folder)
        .unwrap_or(false);
    let known_size = store
        .message_in(account, folder, uid)?
        .map(|m| m.size)
        .unwrap_or(0);
    if !is_drafts && known_size > BODY_DOWNLOAD_MAX_BYTES {
        if let Some(body) = fetch_body_bodystructure_session(store, mailbox_id, s, uid).await? {
            return Ok(body);
        }
    }

    // BODY.PEEK leaves the message unread on the server.
    let fetches: Vec<_> = s
        .uid_fetch(uid.to_string(), "(UID BODY.PEEK[])")
        .await?
        .try_collect()
        .await?;
    let raw = fetches
        .iter()
        .find(|f| f.uid == Some(uid))
        .and_then(|f| f.body())
        .ok_or_else(|| Error::Other(format!("message {uid} is no longer on the server")))?
        .to_vec();
    let (text, html) = parse_body(&raw);
    store.save_body(mailbox_id, uid, &text, html.as_deref(), &raw)?;
    Ok(MessageBody { text, html, raw })
}

#[derive(Debug, Clone)]
struct BodyPartRef {
    section: Vec<u32>,
    mime: String,
    charset: Option<String>,
    encoding: String,
    cid: Option<String>,
}

#[derive(Debug, Default)]
struct BodyPlan {
    plain: Option<BodyPartRef>,
    html: Option<BodyPartRef>,
    inlines: Vec<BodyPartRef>,
    attachments: Vec<RemoteAttachment>,
}

async fn fetch_body_bodystructure_session<S>(
    store: &Store,
    mailbox_id: i64,
    s: &mut Session<S>,
    uid: u32,
) -> Result<Option<MessageBody>>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let bs_fetches: Vec<_> = match s.uid_fetch(uid.to_string(), "(UID BODYSTRUCTURE)").await {
        Ok(stream) => stream.try_collect().await.unwrap_or_default(),
        Err(_) => return Ok(None),
    };
    let Some(bs) = bs_fetches
        .iter()
        .find(|f| f.uid == Some(uid))
        .and_then(|f| f.bodystructure())
    else {
        return Ok(None);
    };
    let plan = plan_bodystructure(bs);
    // Only use lazy fetch when there are actual attachments to defer and at
    // least one readable text/HTML body part; otherwise download normally.
    if plan.attachments.is_empty() || (plan.plain.is_none() && plan.html.is_none()) {
        return Ok(None);
    }

    let mut items = vec!["UID".to_string(), "BODY.PEEK[HEADER]".to_string()];
    let mut seen_sections: std::collections::HashSet<Vec<u32>> = std::collections::HashSet::new();
    for part in plan
        .plain
        .iter()
        .chain(plan.html.iter())
        .chain(plan.inlines.iter().take(MAX_INLINE_CID_PARTS))
    {
        if seen_sections.insert(part.section.clone()) {
            items.push(format!("BODY.PEEK[{}]", format_section_nums(&part.section)));
        }
    }
    let query = format!("({})", items.join(" "));
    let fetches: Vec<_> = s
        .uid_fetch(uid.to_string(), query)
        .await?
        .try_collect()
        .await?;
    let Some(fetch) = fetches.iter().find(|f| f.uid == Some(uid)) else {
        return Err(Error::Other(format!("message {uid} is no longer on the server")));
    };

    let header_raw = fetch.header().unwrap_or_default().to_vec();
    let plain_text = plan.plain.as_ref().and_then(|p| {
        let bytes = fetch.section(&SectionPath::Part(p.section.clone(), None))?;
        Some(decode_text_part(bytes, "plain", p.charset.as_deref(), &p.encoding))
    });
    let mut html_text = plan.html.as_ref().and_then(|p| {
        let bytes = fetch.section(&SectionPath::Part(p.section.clone(), None))?;
        Some(decode_text_part(bytes, "html", p.charset.as_deref(), &p.encoding))
    });
    if let Some(html) = html_text.as_mut() {
        for inline in plan.inlines.iter().take(MAX_INLINE_CID_PARTS) {
            let Some(cid) = &inline.cid else { continue };
            let Some(raw_bytes) = fetch.section(&SectionPath::Part(inline.section.clone(), None)) else {
                continue;
            };
            let decoded = decode_transfer_encoding(raw_bytes, &inline.encoding);
            if decoded.is_empty() {
                continue;
            }
            let data_uri = format!("data:{};base64,{}", inline.mime, STANDARD.encode(&decoded));
            *html = replace_cid_uri(html, cid, &data_uri);
        }
    }
    let text = plain_text.unwrap_or_else(|| html_text.as_deref().map(html_to_plain).unwrap_or_default());
    store.save_light_body(
        mailbox_id,
        uid,
        &text,
        html_text.as_deref(),
        &header_raw,
        &plan.attachments,
    )?;
    Ok(Some(MessageBody {
        text,
        html: html_text,
        raw: header_raw,
    }))
}

fn plan_bodystructure(bs: &BodyStructure<'_>) -> BodyPlan {
    let mut plan = BodyPlan::default();
    match bs {
        BodyStructure::Multipart { bodies, .. } => {
            for (i, child) in bodies.iter().enumerate() {
                walk_bodystructure(child, &[i as u32 + 1], &mut plan);
            }
        }
        other => walk_bodystructure(other, &[1], &mut plan),
    }
    plan
}

fn walk_bodystructure(bs: &BodyStructure<'_>, section: &[u32], plan: &mut BodyPlan) {
    match bs {
        BodyStructure::Multipart { bodies, .. } => {
            for (i, child) in bodies.iter().enumerate() {
                let mut child_sec = section.to_vec();
                child_sec.push(i as u32 + 1);
                walk_bodystructure(child, &child_sec, plan);
            }
        }
        BodyStructure::Text { common, other, .. } => {
            record_leaf(common, other, section, true, plan);
        }
        BodyStructure::Basic { common, other, .. } | BodyStructure::Message { common, other, .. } => {
            record_leaf(common, other, section, false, plan);
        }
    }
}

fn record_leaf(
    common: &BodyContentCommon<'_>,
    other: &BodyContentSinglePart<'_>,
    section: &[u32],
    is_text: bool,
    plan: &mut BodyPlan,
) {
    let ty = common.ty.ty.to_ascii_lowercase();
    let subtype = common.ty.subtype.to_ascii_lowercase();
    let mime = format!("{ty}/{subtype}");
    let encoding = encoding_name(&other.transfer_encoding);
    let disp_ty = common
        .disposition
        .as_ref()
        .map(|d| d.ty.to_ascii_lowercase())
        .unwrap_or_default();
    let filename = common
        .disposition
        .as_ref()
        .and_then(|d| param_value(&d.params, "filename"))
        .or_else(|| param_value(&common.ty.params, "name"))
        .map(|n| decode_header_value(&n));
    let cid = other
        .id
        .as_deref()
        .map(|s| s.trim().trim_matches(|c| c == '<' || c == '>').to_string())
        .filter(|s| !s.is_empty());

    let is_attachment_disp = disp_ty == "attachment";
    if is_text && !is_attachment_disp && (subtype == "plain" || subtype == "html") {
        let part = BodyPartRef {
            section: section.to_vec(),
            mime,
            charset: param_value(&common.ty.params, "charset"),
            encoding,
            cid,
        };
        if subtype == "plain" && plan.plain.is_none() {
            plan.plain = Some(part);
            return;
        }
        if subtype == "html" && plan.html.is_none() {
            plan.html = Some(part);
            return;
        }
        return;
    }

    // Inline cid: image referenced by HTML body.
    if !is_attachment_disp && cid.is_some() && (disp_ty == "inline" || ty == "image") {
        if other.octets <= MAX_INLINE_CID_BYTES {
            plan.inlines.push(BodyPartRef {
                section: section.to_vec(),
                mime,
                charset: None,
                encoding,
                cid,
            });
        }
        return;
    }

    let name = sanitize_attachment_name(filename.as_deref(), &mime, plan.attachments.len() + 1);
    plan.attachments.push(RemoteAttachment {
        section: format_section_nums(section),
        name,
        mime,
        size: other.octets,
        encoding,
    });
}

fn param_value(params: &BodyParams<'_>, key: &str) -> Option<String> {
    let list = params.as_ref()?;
    list.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.to_string())
}

fn encoding_name(enc: &ContentEncoding<'_>) -> String {
    match enc {
        ContentEncoding::SevenBit => "7bit".into(),
        ContentEncoding::EightBit => "8bit".into(),
        ContentEncoding::Binary => "binary".into(),
        ContentEncoding::Base64 => "base64".into(),
        ContentEncoding::QuotedPrintable => "quoted-printable".into(),
        ContentEncoding::Other(s) => s.to_ascii_lowercase(),
    }
}

fn decode_header_value(raw: &str) -> String {
    if !raw.contains("=?") {
        return raw.to_string();
    }
    let synthetic = format!("Subject: {raw}\r\n\r\n");
    MessageParser::default()
        .parse_headers(synthetic.as_bytes())
        .and_then(|m| m.subject().map(|s| s.to_string()))
        .unwrap_or_else(|| raw.to_string())
}

fn sanitize_attachment_name(raw: Option<&str>, mime: &str, ordinal: usize) -> String {
    let cleaned = raw.unwrap_or("").trim();
    let base = cleaned.rsplit(['/', '\\']).next().unwrap_or(cleaned);
    let safe: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\')
        .collect();
    let trimmed = safe.trim().trim_start_matches('.');
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    let ext = match mime {
        "application/pdf" => ".pdf",
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "text/plain" => ".txt",
        "text/csv" => ".csv",
        "message/rfc822" => ".eml",
        _ => "",
    };
    format!("attachment-{ordinal}{ext}")
}

fn format_section_nums(nums: &[u32]) -> String {
    nums.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(".")
}

fn parse_section_nums(section: &str) -> Option<Vec<u32>> {
    if section.is_empty() {
        return None;
    }
    let mut nums = Vec::new();
    for part in section.split('.') {
        let n: u32 = part.parse().ok()?;
        if n == 0 {
            return None;
        }
        nums.push(n);
    }
    Some(nums)
}

fn decode_text_part(raw: &[u8], subtype: &str, charset: Option<&str>, encoding: &str) -> String {
    let charset_param = charset
        .map(|c| c.chars().filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.')).collect::<String>())
        .filter(|c| !c.is_empty())
        .map(|c| format!("; charset=\"{c}\""))
        .unwrap_or_default();
    let enc_clean: String = encoding
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let mut synthetic = format!(
        "Content-Type: text/{subtype}{charset_param}\r\nContent-Transfer-Encoding: {}\r\n\r\n",
        if enc_clean.is_empty() { "7bit" } else { &enc_clean }
    )
    .into_bytes();
    synthetic.extend_from_slice(raw);
    if let Some(m) = MessageParser::default().parse(&synthetic) {
        if subtype == "html" {
            if let Some(h) = m.body_html(0) {
                return h.into_owned();
            }
        }
        if let Some(t) = m.body_text(0) {
            return t.into_owned();
        }
    }
    let decoded = decode_transfer_encoding(raw, encoding);
    String::from_utf8_lossy(&decoded).into_owned()
}

fn decode_transfer_encoding(raw: &[u8], encoding: &str) -> Vec<u8> {
    match encoding.trim().to_ascii_lowercase().as_str() {
        "base64" => {
            let compact: Vec<u8> = raw
                .iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace())
                .collect();
            if let Ok(bytes) = STANDARD.decode(&compact) {
                bytes
            } else if let Ok(bytes) = STANDARD_NO_PAD.decode(compact.trim_ascii_end()) {
                bytes
            } else {
                // Trim trailing '=' and retry leniently if padding was truncated.
                let stripped = compact.strip_suffix(b"==").or_else(|| compact.strip_suffix(b"=")).unwrap_or(&compact);
                STANDARD_NO_PAD.decode(stripped).unwrap_or_else(|_| raw.to_vec())
            }
        }
        "quoted-printable" => decode_quoted_printable(raw),
        _ => raw.to_vec(),
    }
}

fn decode_quoted_printable(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'=' {
            if i + 2 < input.len() && input[i + 1] == b'\r' && input[i + 2] == b'\n' {
                i += 3;
                continue;
            }
            if i + 1 < input.len() && input[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < input.len() {
                if let (Some(hi), Some(lo)) = (hex_val(input[i + 1]), hex_val(input[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn replace_cid_uri(html: &str, cid: &str, data_uri: &str) -> String {
    let needle = format!("cid:{cid}");
    let lower_html = html.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    if !lower_html.contains(&lower_needle) {
        return html.to_string();
    }
    let mut out = String::with_capacity(html.len() + data_uri.len());
    let mut pos = 0;
    while let Some(rel) = lower_html[pos..].find(&lower_needle) {
        let idx = pos + rel;
        out.push_str(&html[pos..idx]);
        out.push_str(data_uri);
        pos = idx + needle.len();
    }
    out.push_str(&html[pos..]);
    out
}

/// Converts HTML to readable plain text for previews and search, inserting
/// breaks at block boundaries and stripping `<style>` / `<script>` / `<head>`.
fn html_to_plain(html: &str) -> String {
    const SKIP_TAGS: &[&str] = &["style", "script", "head", "title"];
    const BLOCK_TAGS: &[&str] = &[
        "p", "div", "br", "li", "tr", "blockquote", "hr", "section", "article", "header", "footer",
        "h1", "h2", "h3", "h4", "h5", "h6", "td", "th",
    ];
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len() / 2);
    let mut i = 0;
    let mut skip_until: Option<&str> = None;

    let push_sep = |out: &mut String| {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
    };

    let find_gt = |start: usize| -> Option<usize> {
        let mut k = start + 1;
        let mut quote: Option<u8> = None;
        while k < bytes.len() {
            let b = bytes[k];
            match quote {
                Some(q) if b == q => quote = None,
                Some(_) => {}
                None if b == b'"' || b == b'\'' => quote = Some(b),
                None if b == b'>' => return Some(k),
                None => {}
            }
            k += 1;
        }
        None
    };

    while i < bytes.len() {
        if let Some(end_tag) = skip_until {
            let needle = format!("</{end_tag}");
            if let Some(rel) = html[i..].to_ascii_lowercase().find(&needle) {
                let close_start = i + rel;
                i = html[close_start..].find('>').map(|p| close_start + p + 1).unwrap_or(bytes.len());
                skip_until = None;
                continue;
            }
            break;
        }
        if bytes[i] == b'<' {
            if bytes[i..].starts_with(b"<!--") {
                i = html[i + 4..].find("-->").map(|p| i + 4 + p + 3).unwrap_or(bytes.len());
                continue;
            }
            let Some(gt) = find_gt(i) else { break };
            let raw_tag = html[i + 1..gt].trim();
            let (closing, name_part) = match raw_tag.strip_prefix('/') {
                Some(rest) => (true, rest.trim_start()),
                None => (false, raw_tag),
            };
            let tag_name: String = name_part
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .collect();
            if !closing {
                if let Some(&skip) = SKIP_TAGS.iter().find(|&&s| s == tag_name) {
                    skip_until = Some(skip);
                    i = gt + 1;
                    continue;
                }
            }
            if BLOCK_TAGS.contains(&tag_name.as_str()) {
                push_sep(&mut out);
            }
            i = gt + 1;
            continue;
        }
        if bytes[i] == b'&' {
            if let Some(semi) = html[i + 1..].find(';').filter(|&p| p <= 10) {
                let ent = &html[i + 1..i + 1 + semi];
                let decoded = match ent {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" | "#39" => Some('\''),
                    "nbsp" => Some(' '),
                    s if s.starts_with("#x") || s.starts_with("#X") => {
                        u32::from_str_radix(&s[2..], 16).ok().and_then(char::from_u32)
                    }
                    s if s.starts_with('#') => s[1..].parse::<u32>().ok().and_then(char::from_u32),
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i = i + 1 + semi + 1;
                    continue;
                }
            }
        }
        let ch = html[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn parse_body(raw: &[u8]) -> (String, Option<String>) {
    match MessageParser::default().parse(raw) {
        Some(m) => {
            let html = m.body_html(0).map(|c| c.into_owned());
            let text = if m.text_body_count() > 0 {
                m.body_text(0).map(|c| c.into_owned()).unwrap_or_default()
            } else if let Some(h) = html.as_deref() {
                html_to_plain(h)
            } else {
                m.body_text(0).map(|c| c.into_owned()).unwrap_or_default()
            };
            (text, html)
        }
        None => (String::from_utf8_lossy(raw).into_owned(), None),
    }
}

/// The first message ID in a References or In-Reply-To header, without brackets.
fn first_id(v: &HeaderValue<'_>) -> Option<String> {
    let id = match v {
        HeaderValue::Text(t) => t.split_whitespace().next().map(|s| s.to_string()),
        HeaderValue::TextList(l) => l.first().map(|s| s.to_string()),
        _ => None,
    }?;
    let id = id.trim_matches(|c| c == '<' || c == '>').to_string();
    if id.is_empty() {
        None
    } else {
        Some(id)
    }
}

/// Intersects a `VANISHED` UID set against the locally stored UIDs so even a
/// malformed server range cannot cause unbounded allocation.
fn expand_vanished_in(ranges: &[std::ops::RangeInclusive<u32>], local: &HashMap<u32, (bool, bool)>) -> Vec<u32> {
    let mut out = Vec::new();
    for range in ranges {
        let (lo, hi) = if range.start() <= range.end() {
            (*range.start(), *range.end())
        } else {
            (*range.end(), *range.start())
        };
        if lo == hi {
            if local.contains_key(&lo) {
                out.push(lo);
            }
        } else {
            for &u in local.keys() {
                if u >= lo && u <= hi {
                    out.push(u);
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::{decode_transfer_encoding, expand_vanished_in, html_to_plain, parse_section_nums, replace_cid_uri};
    use std::collections::HashMap;

    #[test]
    fn section_numbers_validate_strictly() {
        assert_eq!(parse_section_nums("1"), Some(vec![1]));
        assert_eq!(parse_section_nums("1.2.3"), Some(vec![1, 2, 3]));
        assert_eq!(parse_section_nums(""), None);
        assert_eq!(parse_section_nums("0"), None);
        assert_eq!(parse_section_nums("1.0"), None);
        assert_eq!(parse_section_nums("1.2] (FLAGS)"), None);
        assert_eq!(parse_section_nums("HEADER"), None);
    }

    #[test]
    fn transfer_encodings_decode_cleanly() {
        assert_eq!(
            decode_transfer_encoding(b"SGVs\r\nbG8g\nV29ybGQ=", "BASE64"),
            b"Hello World"
        );
        assert_eq!(
            decode_transfer_encoding(b"Caf=C3=A9=\r\n time", "quoted-printable"),
            "Café time".as_bytes()
        );
        assert_eq!(decode_transfer_encoding(b"plain", "7bit"), b"plain");
    }

    #[test]
    fn cid_replacement_is_case_insensitive() {
        let html = r#"<img src="CID:Logo@Example.Test"><img src="cid:logo@example.test">"#;
        let out = replace_cid_uri(html, "logo@example.test", "data:image/png;base64,AA==");
        assert_eq!(
            out,
            r#"<img src="data:image/png;base64,AA=="><img src="data:image/png;base64,AA==">"#
        );
    }

    #[test]
    fn expand_vanished_bounds_huge_ranges_to_local_uids() {
        let local: HashMap<u32, (bool, bool)> = [(2, (false, false)), (5, (true, false)), (10, (false, true))]
            .into_iter()
            .collect();
        let vanished = expand_vanished_in(&[2..=2, 4..=u32::MAX], &local);
        assert_eq!(vanished, vec![2, 5, 10]);
    }

    #[test]
    fn html_to_plain_separates_block_elements_and_strips_style() {
        let html = "<html><head><style>h1{color:blue}</style></head><body>\
            <h1>Winter rides are open</h1><p>Three new <b>Sunday routes</b> start in January.</p>\
            <a href=\"https://example.test\">See &amp; join</a></body></html>";
        let preview = html_to_plain(html).split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(preview, "Winter rides are open Three new Sunday routes start in January. See & join");
    }

    #[test]
    fn html_to_plain_respects_quoted_gt_in_attributes_and_utf8_style() {
        let html = "<style>/* café */ a { color: red; }</style>\
            <a title=\"x > y\" href=\"https://example.test\">Click</a><p>Done</p>";
        let preview = html_to_plain(html).split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(preview, "Click Done");
    }
}
