//! Talking to the mail server and keeping the local store in step with it.
//!
//! Organized into focused submodules:
//! - [`transport`]: TLS/STARTTLS/COMPRESS streams, timeouts, and sign-in
//! - [`pool`]: persistent per-account session pool with credential isolation
//! - [`sync`]: mailbox sync (`CONDSTORE`/`QRESYNC`/`LIST-STATUS`), `IDLE`, and pending actions
//! - [`bodystructure`]: `BODYSTRUCTURE` lazy fetches, MIME/header parsing, and text decoding

mod bodystructure;
mod pool;
mod sync;
mod transport;

pub use pool::{close_all_pooled_sessions, close_pooled_sessions};
pub use transport::set_time_limit;
pub(crate) use transport::{sign_in_limit, time_limit};

use bodystructure::{decode_transfer_encoding, fetch_body_session, parse_header_fetch, parse_section_nums};
use pool::{checkout_session, connect_fresh_session, return_session};
use sync::{
    idle_once, list_folders, list_folders_with_status, move_session, push_drafts, set_flag_session, special_folder,
    sync_mailbox,
};
use transport::{plain_stream, sign_in, sign_in_starttls, stalled, tls_stream};

use crate::error::{Error, Result};
use crate::store::{Account, MessageBody, Role, Security, Store};
use async_imap::imap_proto::SectionPath;
use futures::TryStreamExt;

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
    /// Nonfatal failures, including other folders and draft uploads. The
    /// inbox may have succeeded even though these operations need attention.
    pub warnings: Vec<String>,
    /// Older messages on the server that have not been brought in yet.
    pub not_loaded: u32,
    /// True when the server showed that nothing had changed since the last
    /// sync, so nothing was read.
    pub unchanged: bool,
}

impl SyncReport {
    fn warn(&mut self, folder: &str, error: &Error) {
        let warning = format!("{folder}: {error}");
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }

    // Preserve the inbox's message counts for notifications. Report action
    // failures from every folder, including moves initiated outside INBOX.
    fn include_actions(&mut self, other: Self) {
        self.actions_sent += other.actions_sent;
        self.actions_failed += other.actions_failed;
        self.warnings.extend(other.warnings);
    }

    fn include_folder(&mut self, folder: &str, result: Result<Self>) {
        match result {
            Ok(other) => self.include_actions(other),
            Err(e) => self.warn(folder, &e),
        }
    }
}

/// Messages larger than this are downloaded when first opened, not during sync.
pub const BODY_DOWNLOAD_MAX_BYTES: u32 = 512 * 1024;
/// At most this many message bodies are downloaded in one sync, newest first.
pub const BODY_DOWNLOAD_MAX_COUNT: usize = 200;

/// The first sync of a folder brings in this many of its newest messages.
/// Older ones are fetched with `load_older`.
pub const FIRST_SYNC_WINDOW: u32 = 1000;

type Session<S> = async_imap::Session<S>;

/// A UID is meaningful only in one mailbox generation. Snapshot before
/// connecting, then recheck both SELECT and the local generation. Another
/// worker can rebuild the cache while this connection waits for a response.
#[derive(Clone, Copy)]
struct UidScope {
    id: i64,
    validity: u32,
}

impl UidScope {
    fn cached(store: &Store, account: &Account, folder: &str) -> Result<Self> {
        let id = store.mailbox_id(account.id, folder)?;
        let validity = store.uid_validity(id)?.ok_or_else(Self::changed)?;
        Ok(Self { id, validity })
    }

    fn changed() -> Error {
        Error::Other("The mailbox has changed. Sync it and open the message again.".into())
    }

    fn check(self, store: &Store) -> Result<()> {
        if store.uid_validity(self.id)? != Some(self.validity) {
            return Err(Self::changed());
        }
        Ok(())
    }

    async fn select<S>(self, store: &Store, s: &mut Session<S>, folder: &str) -> Result<()>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
    {
        if s.select(folder).await?.uid_validity != Some(self.validity) {
            return Err(Self::changed());
        }
        self.check(store)
    }

    fn write<T>(self, store: &Store, save: impl FnOnce() -> Result<T>) -> Result<T> {
        store.in_transaction(|| {
            self.check(store)?;
            save()
        })
    }
}

/// Brings the local copy of the inbox in step with the server.
///
/// The password is used to sign in and is not kept anywhere. The signed-in
/// connection itself is kept for up to two minutes so the next operation
/// can reuse it; see the [`pool`] module.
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
        let mut previous = SyncReport::default();
        for folder in waiting {
            // Another folder failing does not stop the inbox. A dropped
            // connection shows at the next step.
            previous.include_folder(&folder, sync_mailbox(store, account, &mut s, &folder, qresync).await);
        }
        let mut report = sync_mailbox(store, account, &mut s, "INBOX", qresync).await?;
        report.include_actions(previous);
        let mut synced: Vec<String> = vec!["INBOX".to_string()];
        for folder in sent {
            report.include_folder(&folder, sync_mailbox(store, account, &mut s, &folder, qresync).await);
            synced.push(folder);
        }
        // Drafts: upload what changed here, then read what other devices left.
        if let Some(drafts) = folders.iter().find(|f| f.1 == Role::Drafts).map(|f| f.0.clone()) {
            if let Err(e) = push_drafts(store, account, &mut s, &drafts).await {
                report.warn(&drafts, &e);
            }
            report.include_folder(&drafts, sync_mailbox(store, account, &mut s, &drafts, qresync).await);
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
            } else {
                match s.status(name, "(MESSAGES UNSEEN)").await {
                    Ok(m) => store.set_folder_counts(account.id, name, m.exists, m.unseen.unwrap_or(0))?,
                    Err(e) => report.warn(name, &e.into()),
                }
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


pub async fn fetch_body(
    store: &Store,
    account: &Account,
    password: &str,
    uid: u32,
) -> Result<MessageBody> {
    fetch_body_in(store, account, password, "INBOX", uid).await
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
    let scope = UidScope::cached(store, account, folder)?;
    with_session!(account, password, |s| fetch_body_session(store, account, &mut s, folder, uid, scope).await)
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
    let scope = UidScope::cached(store, account, folder)?;
    let encoding = match store.part_info(scope.id, uid, section)? {
        Some((_, Some(cached))) => {
            scope.check(store)?;
            return Ok(cached);
        }
        Some((enc, None)) => enc,
        None => "7bit".to_string(),
    };
    let raw = with_session!(account, password, |s| {
        scope.select(store, &mut s, folder).await?;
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
    scope.write(store, || store.save_part_data(scope.id, uid, section, &decoded))?;
    Ok(decoded)
}

/// Marks a message read or unread, on the server and in the local copy.
pub async fn set_seen(store: &Store, account: &Account, password: &str, uid: u32, seen: bool) -> Result<()> {
    let scope = UidScope::cached(store, account, "INBOX")?;
    with_session!(account, password, |s| set_flag_session(store, scope, &mut s, uid, "\\Seen", seen).await)
}

/// Flags or unflags a message, on the server and in the local copy.
pub async fn set_flagged(store: &Store, account: &Account, password: &str, uid: u32, flagged: bool) -> Result<()> {
    let scope = UidScope::cached(store, account, "INBOX")?;
    with_session!(account, password, |s| set_flag_session(store, scope, &mut s, uid, "\\Flagged", flagged).await)
}

/// Moves a message out of the inbox into the account's Archive folder.
/// Returns the folder it went to.
pub async fn archive(store: &Store, account: &Account, password: &str, uid: u32) -> Result<String> {
    let scope = UidScope::cached(store, account, "INBOX")?;
    with_session!(account, password, |s| move_session(store, scope, &mut s, uid, Role::Archive).await)
}

/// Moves a message out of the inbox into the account's Junk / Spam folder.
/// Returns the folder it went to.
pub async fn junk(store: &Store, account: &Account, password: &str, uid: u32) -> Result<String> {
    let scope = UidScope::cached(store, account, "INBOX")?;
    with_session!(account, password, |s| move_session(store, scope, &mut s, uid, Role::Junk).await)
}

/// Moves a message to the account's Trash folder. Nothing is erased for good.
/// Returns the folder it went to.
pub async fn delete(store: &Store, account: &Account, password: &str, uid: u32) -> Result<String> {
    let scope = UidScope::cached(store, account, "INBOX")?;
    with_session!(account, password, |s| move_session(store, scope, &mut s, uid, Role::Trash).await)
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

/// Creates a new folder on the server and records it locally.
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
    let Some(validity) = store.uid_validity(mailbox_id)? else { return Ok(0) };
    let scope = UidScope { id: mailbox_id, validity };
    let floor = store.floor_uid(mailbox_id)?;
    if floor <= 1 || count == 0 {
        return Ok(0);
    }
    with_session!(account, password, |s, qresync| {
        scope.select(store, &mut s, folder).await?;
        // Where the oldest loaded message sits in the folder.
        let at: Vec<_> = s.uid_fetch(format!("{floor}:*"), "(UID)").await?.try_collect().await?;
        let Some(position) = at.iter().map(|f| f.message).min() else { return Ok(0) };
        if position <= 1 {
            scope.write(store, || store.set_floor_uid(mailbox_id, 1))?;
            return Ok(0);
        }
        let from = position.saturating_sub(count).max(1);
        let older: Vec<_> = s
            .fetch(format!("{from}:{}", position - 1), "(UID)")
            .await?
            .try_collect()
            .await?;
        let Some(new_floor) = older.iter().filter_map(|f| f.uid).min() else { return Ok(0) };
        scope.write(store, || store.set_floor_uid(mailbox_id, if from == 1 { 1 } else { new_floor }))?;
        // The sync fills in everything between the new floor and the old.
        Ok(sync_mailbox(store, account, &mut s, folder, qresync).await?.added)
    })
}

/// Signs in fresh to verify an account's credentials, and caches the warm
/// session in the pool so the immediate first sync reuses it.
pub async fn check_sign_in(account: &Account, password: &str) -> Result<()> {
    let (key, session, qresync) = connect_fresh_session(account, password).await?;
    return_session(key, session, qresync);
    Ok(())
}


pub async fn search_server(
    store: &Store,
    account: &Account,
    password: &str,
    folder: &str,
    query: &str,
    limit: u32,
) -> Result<Vec<crate::store::MessageSummary>> {
    let imap_criteria = build_imap_search(query);
    let gmail_criteria = build_gmail_search(query);
    if imap_criteria.is_none() && gmail_criteria.is_none() {
        return Ok(Vec::new());
    }
    if limit == 0 {
        return Ok(Vec::new());
    }
    with_session!(account, password, |s| {
        let has_gmail = s
            .capabilities()
            .await
            .map(|c| c.has_str("X-GM-EXT-1"))
            .unwrap_or(false);
        // Searching can be the first access to a folder. Remember its
        // generation so remote hits can later be opened safely.
        let validity = s.select(folder).await?.uid_validity.ok_or_else(UidScope::changed)?;
        let scope = UidScope { id: store.mailbox_id(account.id, folder)?, validity };
        store.in_transaction(|| {
            if store.uid_validity(scope.id)?.is_none() {
                store.set_uid_validity(scope.id, validity)?;
            }
            scope.check(store)
        })?;

        let mut found = None;
        if has_gmail {
            if let Some(ref raw_criteria) = gmail_criteria {
                if let Ok(uids) = s.uid_search(raw_criteria).await {
                    found = Some(uids);
                }
            }
        }
        let found = match found {
            Some(uids) => uids,
            None => match imap_criteria {
                Some(ref criteria) => {
                    let uids = s.uid_search(criteria).await?;
                    // The IMAP library reports a refused search as "nothing found". Text
                    // beyond plain ASCII is sent as UTF-8, which strict servers refuse,
                    // so an empty result for such text is asked about once more in a
                    // way that shows the refusal, to say so plainly.
                    if uids.is_empty() && criteria.starts_with("CHARSET ") {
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
                    uids
                }
                None => return Ok(Vec::new()),
            },
        };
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
        scope.check(store)?;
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

/// Builds a Gmail `X-GM-RAW` search command when the server advertises `X-GM-EXT-1`.
/// Strips local-only filters (`in:`, `account:`) and maps `is:flagged` to Gmail's `is:starred`.
fn build_gmail_search(query: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut has_non_ascii = false;
    for term in query.split_whitespace() {
        if !term.is_ascii() {
            has_non_ascii = true;
        }
        match term.split_once(':') {
            Some((key, value)) if !value.is_empty() => match key.to_ascii_lowercase().as_str() {
                "in" | "account" => {}
                "is" if value.eq_ignore_ascii_case("flagged") => parts.push("is:starred".into()),
                _ => parts.push(term.to_string()),
            },
            _ => parts.push(term.to_string()),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let raw = parts.join(" ");
    let quoted = imap_quote(&raw);
    if has_non_ascii {
        Some(format!("CHARSET UTF-8 X-GM-RAW {quoted}"))
    } else {
        Some(format!("X-GM-RAW {quoted}"))
    }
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

#[cfg(test)]
mod tests {
    use super::{build_gmail_search, build_imap_search};

    #[test]
    fn gmail_search_maps_flagged_and_preserves_has_attachment() {
        assert_eq!(
            build_gmail_search("from:alice is:flagged has:attachment in:inbox invoice"),
            Some("X-GM-RAW \"from:alice is:starred has:attachment invoice\"".to_string())
        );
        assert_eq!(build_gmail_search("in:inbox account:Gmail"), None);
        assert_eq!(
            build_gmail_search("café"),
            Some("CHARSET UTF-8 X-GM-RAW \"café\"".to_string())
        );
        assert!(build_imap_search("has:attachment").is_none());
    }
}

