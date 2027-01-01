//! Mailbox synchronization (`CONDSTORE` / `QRESYNC` / `LIST-STATUS`),
//! IMAP `IDLE`, folder classification, draft upload, and batched pending actions.

use super::bodystructure::{
    expand_vanished_in, format_seen_state, parse_body, parse_header_fetch, parse_seen_state, ParsedHeaders,
};
use super::transport::{idle_step_limit, stalled};
use super::{Session, SyncReport, UidScope, BODY_DOWNLOAD_MAX_BYTES, BODY_DOWNLOAD_MAX_COUNT, FIRST_SYNC_WINDOW};
use crate::error::{Error, Result};
use crate::store::{Account, Action, Pending, Role, Store};
use async_imap::error::Error as ImapError;
use async_imap::imap_proto::{AttributeValue, MailboxDatum, MailboxListData, Response, Status, StatusAttribute};
use async_imap::types::NameAttribute;
use futures::TryStreamExt;
use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncWrite};

pub(super) async fn idle_once<S>(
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

/// Uploads the account's changed drafts to its Drafts folder and removes
/// the copies that are no longer wanted.
pub(super) async fn push_drafts<S>(store: &Store, account: &Account, s: &mut Session<S>, folder: &str) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let caps = s.capabilities().await?;
    let uidplus = caps.has_str("UIDPLUS");
    // A sync can outlive account removal. Do not read a replacement
    // account's drafts or attach the old session's cleanup to it.
    let changes = store.in_transaction(|| {
        store.check_account(account)?;
        store.changed_drafts(&account.name)
    })?;
    for (draft, revision) in changes {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let copy_id = crate::drafts::new_copy_id(account, &draft, now.as_nanos());
        let Some(files) = store.upload_files(draft.id, revision)? else { continue };
        let raw = crate::drafts::draft_raw(account, &draft, &files, &copy_id, now.as_secs() as i64);
        s.append(folder, Some("(\\Draft \\Seen)"), None, &raw).await?;
        // Record the new remote copy and queue old copy cleanup atomically so
        // an interrupted delete never leaks an orphan copy on the server.
        store.in_transaction(|| {
            store.check_account(account)?;
            store.draft_uploaded_replacing(&draft, revision, &copy_id)
        })?;
    }
    // Upload new drafts even if cleanup is blocked. Replacements have queued
    // their old IDs above. Leave them queued if removal is unsafe or fails.
    let obsolete = store.in_transaction(|| {
        store.check_account(account)?;
        store.drafts_gone(&account.name)
    })?;
    for gone in obsolete {
        remove_by_message_id(s, folder, &gone, uidplus).await?;
        store.in_transaction(|| {
            store.check_account(account)?;
            store.draft_gone_done(&account.name, &gone)
        })?;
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
    let found = search_uids(s, &query).await?;
    if found.is_empty() {
        return Ok(());
    }
    if !uidplus {
        return Err(Error::Other(
            "The server lacks UIDPLUS. Remove old draft copies in webmail.".into(),
        ));
    }
    let mut uids: Vec<u32> = found.into_iter().collect();
    uids.sort_unstable();
    let set = uids.iter().map(|u| u.to_string()).collect::<Vec<_>>().join(",");
    delete_uids(s, &set).await
}

/// async-imap's LIST and SEARCH readers stop on any completion or EOF.
/// These results can trigger local mailbox removal or remote draft deletion,
/// so keep all rows provisional until the server confirms the matching tag.
async fn mailbox_data<S>(
    s: &mut Session<S>,
    command: String,
    mut collect: impl FnMut(&MailboxDatum<'_>),
) -> async_imap::error::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let tag = s.run_command(command).await?;
    while let Some(response) = s.read_response().await? {
        match response.parsed() {
            Response::Done { tag: received, status, outcome } if received == &tag => {
                let reason = || outcome.information.as_deref().unwrap_or("command refused").to_string();
                return match status {
                    Status::Ok => Ok(()),
                    Status::No => Err(ImapError::No(reason())),
                    Status::Bad => Err(ImapError::Bad(reason())),
                    _ => Err(ImapError::ConnectionLost),
                };
            }
            Response::Done { .. } | Response::Data { status: Status::Bye, .. } => break,
            Response::MailboxData(row) => collect(row),
            _ => {}
        }
    }
    Err(ImapError::ConnectionLost)
}

pub(super) async fn search_uids<S>(s: &mut Session<S>, query: &str) -> async_imap::error::Result<HashSet<u32>>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let mut found = HashSet::new();
    mailbox_data(s, format!("UID SEARCH {query}"), |row| {
        if let MailboxDatum::Search(uids) = row {
            found.extend(uids.iter().copied());
        }
    }).await?;
    Ok(found)
}

type Special = Role;
type FolderListing = (Vec<(String, Role)>, HashMap<String, (u32, u32)>);

async fn folder_listing<S>(s: &mut Session<S>, suffix: &str) -> async_imap::error::Result<FolderListing>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let mut names = Vec::new();
    let mut counts = HashMap::new();
    mailbox_data(s, format!("LIST \"\" \"*\"{suffix}"), |row| match row {
        MailboxDatum::List(name) => names.push(name.clone().into_owned()),
        MailboxDatum::Status { mailbox, status } => {
            let (mut exists, mut unseen) = (None, None);
            for attr in status {
                match attr {
                    StatusAttribute::Messages(n) => exists = Some(*n),
                    StatusAttribute::Unseen(n) => unseen = Some(*n),
                    _ => {}
                }
            }
            if let (Some(total), Some(unread)) = (exists, unseen) {
                counts.insert(mailbox.to_string(), (total, unread));
            }
        }
        _ => {}
    }).await?;
    Ok((classify_folders(&names), counts))
}

/// The folders on the server and what each is for: by the role the server
/// reports, or failing that by the names servers commonly use.
pub(super) async fn list_folders<S>(s: &mut Session<S>) -> Result<Vec<(String, Role)>>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    Ok(folder_listing(s, "").await?.0)
}

/// Like `list_folders`, also returning `(MESSAGES, UNSEEN)` counts for every
/// folder in a single round-trip when the server advertises RFC 5819 `LIST-STATUS`.
pub(super) async fn list_folders_with_status<S>(s: &mut Session<S>) -> Result<FolderListing>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    if let Ok(caps) = s.capabilities().await {
        if caps.has_str("LIST-STATUS") {
            let suffix = if caps.has_str("SPECIAL-USE") {
                " RETURN (SPECIAL-USE STATUS (MESSAGES UNSEEN))"
            } else {
                " RETURN (STATUS (MESSAGES UNSEEN))"
            };
            // A server may advertise LIST-STATUS yet reject this combination.
            // Only retry on a clean refusal, never on a broken connection.
            match folder_listing(s, suffix).await {
                Err(ImapError::No(_) | ImapError::Bad(_)) => {}
                other => return Ok(other?),
            }
        }
    }
    Ok(folder_listing(s, "").await?)
}

fn classify_folders(names: &[MailboxListData<'_>]) -> Vec<(String, Role)> {
    let mut out: Vec<(String, Role)> = Vec::new();
    let mut all_mail_idx: Option<usize> = None;
    for n in names {
        if n.name_attributes.iter().any(|a| match a {
            NameAttribute::NoSelect | NameAttribute::Flagged => true,
            NameAttribute::Extension(c) => c.eq_ignore_ascii_case("\\NonExistent"),
            _ => false,
        }) {
            continue;
        }
        let name = n.name.to_string();
        let role = if name.eq_ignore_ascii_case("INBOX") {
            Role::Inbox
        } else {
            n.name_attributes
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
        if role == Role::Other && n.name_attributes.iter().any(|a| matches!(a, NameAttribute::All)) {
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
pub(super) async fn special_folder<S>(s: &mut Session<S>, which: Special) -> Result<String>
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

pub(super) async fn set_flag_session<S>(
    store: &Store,
    scope: UidScope,
    s: &mut Session<S>,
    uid: u32,
    flag: &str,
    on: bool,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let mailbox_id = scope.id;
    let Some((_, seen, flagged)) = store.uids(mailbox_id)?.into_iter().find(|k| k.0 == uid) else {
        return Err(Error::Other(format!("message {uid} is not in the inbox")));
    };
    scope.select(store, s, "INBOX").await?;
    server_set_flag_selected(s, &uid.to_string(), flag, on).await?;
    let (seen, flagged) = if flag == "\\Seen" { (on, flagged) } else { (seen, on) };
    scope.write(store, || store.set_flags(mailbox_id, uid, seen, flagged))?;
    Ok(())
}

pub(super) async fn move_session<S>(
    store: &Store,
    scope: UidScope,
    s: &mut Session<S>,
    uid: u32,
    to: Special,
) -> Result<String>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let mailbox_id = scope.id;
    if !store.uids(mailbox_id)?.iter().any(|k| k.0 == uid) {
        return Err(Error::Other(format!("message {uid} is not in the inbox")));
    }
    let folder = special_folder(s, to).await?;
    let caps = s.capabilities().await?;
    scope.select(store, s, "INBOX").await?;
    server_move_selected(s, &uid.to_string(), &folder, caps.has_str("MOVE"), caps.has_str("UIDPLUS")).await?;
    scope.write(store, || store.remove_message(mailbox_id, uid))?;
    Ok(folder)
}

/// Sets or clears one flag on the currently selected folder for a UID sequence set.
async fn server_set_flag_selected<S>(s: &mut Session<S>, set: &str, flag: &str, on: bool) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let query = format!("{}FLAGS.SILENT ({flag})", if on { "+" } else { "-" });
    // async-imap's UID STORE/EXPUNGE streams discard tagged NO and BAD
    // responses. We only need completion here, so require an explicit OK.
    s.run_command_and_check_ok(format!("UID STORE {set} {query}")).await?;
    Ok(())
}

/// Requires UIDPLUS. Plain EXPUNGE could permanently delete mail marked
/// by another client, even if we checked its flags a moment earlier.
async fn delete_uids<S>(s: &mut Session<S>, set: &str) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    server_set_flag_selected(s, set, "\\Deleted", true).await?;
    s.run_command_and_check_ok(format!("UID EXPUNGE {set}")).await?;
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
    if !uidplus {
        return Err(Error::Other(
            "The server lacks UIDPLUS. Permanently delete these messages in webmail.".into(),
        ));
    }
    let set = uids.iter().map(|u| u.to_string()).collect::<Vec<_>>().join(",");
    let found: Vec<_> = s.uid_fetch(&set, "(UID)").await?.try_collect().await?;
    let present: std::collections::HashSet<u32> = found.iter().filter_map(|f| f.uid).collect();
    if uids.len() == 1 && !present.contains(&uids[0]) {
        return Err(Error::Other(format!("message {} is no longer in {folder}", uids[0])));
    }
    if present.len() < uids.len() {
        return Err(Error::Other(format!("some messages are no longer in {folder}")));
    }
    delete_uids(s, &set).await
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
    } else if has_uidplus {
        s.uid_copy(set, folder).await?;
        // Once COPY succeeded, retrying the move could create duplicates.
        // Surface the partial result and leave reconciliation to the sync.
        delete_uids(s, set).await.map_err(|e| Error::Other(format!(
            "Copied to {folder}. Check the originals in webmail because removal was not confirmed ({e})."
        )))?;
    } else {
        // Refuse before COPY too: otherwise retries create duplicate copies.
        return Err(Error::Other(
            "The server lacks MOVE and UIDPLUS. Move these messages in webmail.".into(),
        ));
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
            if to == folder {
                Ok(())
            } else {
                server_move_selected(s, &set, &to, has_move, has_uidplus).await
            }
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
    scope: UidScope,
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
    // Keep sync_mailbox's verified selection. CAPABILITY and LIST do not
    // select a new generation. Selecting again here would discard that guard.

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

    let in_trash = folders.as_ref().is_some_and(|list| {
        list.iter().find(|(_, role)| *role == Role::Trash).is_some_and(|(name, _)| name == folder)
    });
    for (kind, entries) in batches {
        scope.check(store)?;
        let uids: Vec<u32> = entries.iter().map(|(_, u)| *u).collect();
        match run_pending_batch(s, folder, &kind, &uids, has_move, has_uidplus, &folders).await {
            Ok(()) => {
                scope.write(store, || {
                    for (id, _) in &entries {
                        store.clear_pending(*id)?;
                    }
                    Ok(())
                })?;
                report.actions_sent += entries.len() as u32;
            }
            // Retry server refusals and missing Trash UIDs individually.
            // Never repeat a partial COPY or an unsupported operation.
            Err(e) if refused(&e) && entries.len() > 1
                && (matches!(e, Error::Imap(_)) || (kind == BatchKind::Delete && in_trash && has_uidplus)) =>
            {
                for (id, uid) in entries {
                    scope.check(store)?;
                    match run_pending_batch(s, folder, &kind, &[uid], has_move, has_uidplus, &folders).await {
                        Ok(()) => {
                            scope.write(store, || store.clear_pending(id))?;
                            report.actions_sent += 1;
                        }
                        Err(err) if refused(&err) => {
                            report.warn(folder, &err);
                            scope.write(store, || {
                                store.set_seen_state(scope.id, None)?;
                                store.reject_pending(id)
                            })?;
                            report.actions_failed += 1;
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            Err(e) if refused(&e) => {
                report.warn(folder, &e);
                scope.write(store, || {
                    // A disconnect before the next SELECT must not permit an
                    // unchanged-modseq shortcut to skip reconciliation.
                    store.set_seen_state(scope.id, None)?;
                    for (id, _) in &entries {
                        store.reject_pending(*id)?;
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


pub(super) async fn select_folder_best<S>(s: &mut Session<S>, folder: &str, has_condstore: bool) -> Result<async_imap::types::Mailbox>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    if has_condstore {
        Ok(s.select_condstore(folder).await?)
    } else {
        Ok(s.select(folder).await?)
    }
}


#[derive(Default)]
struct MailboxIndex {
    // Sequence numbers matter when paging by position in a sparse mailbox.
    positions: Vec<(u32, u32)>,
    flags: HashMap<u32, (bool, bool)>,
    vanished: Vec<std::ops::RangeInclusive<u32>>,
}

fn incomplete_fetch() -> Error {
    Error::Other("The mail server returned an incomplete response. Sync again to retry.".into())
}

/// A search result must use the same identity and threading rules as synced
/// mail. Call within the transaction that checked the mailbox generation.
pub(super) fn cache_header(
    store: &Store,
    account: &Account,
    mailbox_id: i64,
    uid: u32,
    p: ParsedHeaders,
) -> Result<()> {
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
    Ok(())
}

/// A queued move removes its local row immediately. The server can still
/// report the UID until the next sync sends the operation.
pub(super) fn hidden_uids(store: &Store, account: &Account, folder: &str) -> Result<HashSet<u32>> {
    Ok(store.pending(account.id)?.into_iter()
        .filter(|(_, name, _)| name == folder)
        .filter_map(|(_, _, action)| match action {
            Pending::Move { uid, .. }
            | Pending::Act(Action::Archive { uid } | Action::Junk { uid } | Action::Delete { uid }) => Some(uid),
            _ => None,
        })
        .collect())
}

/// Both sync and remote search request explicit UID sets. Ignore unsolicited
/// flag updates and require a header for each UID before publishing a batch.
pub(super) async fn fetch_headers<S>(s: &mut Session<S>, uids: &[u32]) -> Result<Vec<(u32, ParsedHeaders)>>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let set = uids.iter().map(|u| u.to_string()).collect::<Vec<_>>().join(",");
    let fetches: Vec<_> = s
        .uid_fetch(set, "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER])")
        .await?
        .try_collect()
        .await?;
    let headers: HashMap<_, _> = fetches.iter()
        .filter(|f| f.header().is_some())
        .filter_map(|f| Some((f.uid?, f)))
        .collect();
    uids.iter().map(|&uid| {
        let f = headers.get(&uid).ok_or_else(incomplete_fetch)?;
        Ok((uid, parse_header_fetch(f)))
    }).collect()
}

/// async-imap 0.12's FETCH stream stops at *any* matching completion,
/// including NO/BAD. Never infer deleted mail or advance a change counter
/// from a partial index. Read through the matching OK before publishing it.
async fn fetch_index<S>(s: &mut Session<S>, command: String) -> Result<MailboxIndex>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let tag = s.run_command(command).await?;
    let mut index = MailboxIndex::default();
    while let Some(response) = s.read_response().await? {
        match response.parsed() {
            Response::Done { tag: received, status: Status::Ok, .. } if received == &tag => return Ok(index),
            Response::Done { .. } | Response::Data { status: Status::Bye, .. } => return Err(incomplete_fetch()),
            Response::Vanished { uids, .. } => index.vanished.extend(uids.iter().cloned()),
            Response::Fetch(position, attrs) => {
                let mut uid = None;
                let mut flags = None;
                for attr in attrs {
                    match attr {
                        AttributeValue::Uid(value) => uid = Some(*value),
                        AttributeValue::Flags(values) => {
                            flags = Some((
                                values.iter().any(|v| v.eq_ignore_ascii_case("\\Seen")),
                                values.iter().any(|v| v.eq_ignore_ascii_case("\\Flagged")),
                            ));
                        }
                        _ => {}
                    }
                }
                if let Some(uid) = uid {
                    index.positions.push((*position, uid));
                    if let Some(flags) = flags {
                        index.flags.insert(uid, flags);
                    }
                }
            }
            _ => {}
        }
    }
    Err(incomplete_fetch())
}

/// Choose the first UID of the preceding page. A UID range ending in *
/// returns the last message even if its UID is below our loaded window.
pub(super) async fn older_floor<S>(s: &mut Session<S>, floor: u32, count: u32) -> Result<Option<u32>>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let index = fetch_index(s, format!("UID FETCH {floor}:* (UID)")).await?;
    let Some((position, uid)) = index.positions.into_iter().min() else { return Ok(None) };
    let older = if uid < floor { position } else { position.saturating_sub(1) };
    if older == 0 {
        return Ok(None);
    }
    if count >= older {
        return Ok(Some(1));
    }
    let first = older - count + 1;
    Ok(Some(uid_at_position(s, first).await?))
}

async fn uid_at_position<S>(s: &mut Session<S>, position: u32) -> Result<u32>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let page = fetch_index(s, format!("FETCH {position} (UID)")).await?;
    page.positions.into_iter().find(|(n, _)| *n == position)
        .map(|(_, uid)| uid).ok_or_else(incomplete_fetch)
}

pub(super) async fn sync_mailbox<S>(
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
    let previous = store.uid_validity(mailbox_id)?;
    let first = select_folder_best(s, folder, has_condstore).await?;
    let selected = first.uid_validity.ok_or_else(UidScope::changed)?;
    let mailbox = if previous == Some(selected) {
        let scope = UidScope { id: mailbox_id, validity: selected };
        send_pending(store, account, s, folder, scope, &mut report).await?;
        select_folder_best(s, folder, has_condstore).await?
    } else {
        first
    };
    report.total_on_server = mailbox.exists;
    let validity = mailbox.uid_validity.ok_or_else(UidScope::changed)?;
    let scope = UidScope { id: mailbox_id, validity };

    // Publish the replacement generation and invalidate the old cache as a
    // single write. A competing sync may have installed a newer one already.
    if previous != Some(validity) {
        store.in_transaction(|| {
            if store.uid_validity(mailbox_id)? != previous {
                return Err(UidScope::changed());
            }
            if previous.is_some() {
                report.actions_failed += store.clear_pending_in(account.id, folder)?;
                store.clear_mailbox(mailbox_id)?;
                // Reset the loaded range and invalidate the old change counter.
                store.set_floor_uid(mailbox_id, 1)?;
                report.rebuilt = true;
            }
            store.set_uid_validity(mailbox_id, validity)
        })?;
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
        scope.write(store, || store.mark_synced(mailbox_id, now))?;
        report.not_loaded = mailbox.exists.saturating_sub(store.uids(mailbox_id)?.len() as u32);
        return Ok(report);
    }
    // Until this sync has finished, the stored state proves nothing.
    scope.write(store, || store.set_seen_state(mailbox_id, None))?;

    // 1. Discover loaded range and list any newly arrived UIDs first.
    let known = store.uids(mailbox_id)?;
    let max_uid = known.iter().map(|k| k.0).max().unwrap_or(0);
    // A few remote search hits can predate the first sync. They do not
    // mean the rest of this folder has been loaded.
    if mailbox.exists > FIRST_SYNC_WINDOW && current_floor <= 1
        && (known.is_empty() || !store.has_synced(mailbox_id)?)
    {
        let position = mailbox.exists - FIRST_SYNC_WINDOW + 1;
        let uid = uid_at_position(s, position).await?;
        scope.write(store, || store.set_floor_uid(mailbox_id, uid))?;
    }
    let floor = store.floor_uid(mailbox_id)?;

    let mut fresh: Vec<u32> = Vec::new();
    if mailbox.exists > 0 {
        let start = max_uid.saturating_add(1).max(floor);
        // Fetch just the new UIDs first so large first syncs stream headers in
        // bounded chunks instead of buffering 1,000+ headers in memory at once.
        let arrived = fetch_index(s, format!("UID FETCH {start}:* (UID)")).await?;
        fresh = arrived.positions.into_iter()
            .map(|(_, uid)| uid)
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
    if !known.is_empty() {
        let modifier = match diff_mode {
            DiffMode::Qresync(since) => format!(" (CHANGEDSINCE {since} VANISHED)"),
            DiffMode::ChangedSince(since) => format!(" (CHANGEDSINCE {since})"),
            DiffMode::FullScan => String::new(),
        };
        let full = matches!(diff_mode, DiffMode::FullScan);
        let mut index = if max_uid >= floor {
            fetch_index(s, format!("UID FETCH {floor}:{max_uid} (UID FLAGS){modifier}")).await?
        } else {
            MailboxIndex::default()
        };
        // Search can cache individual older messages without loading the
        // gap. Check only those UIDs for flag changes and remote expunges.
        let older: Vec<_> = known.iter().filter(|(uid, _, _)| *uid < floor).map(|row| row.0).collect();
        for chunk in older.chunks(100) {
            let set = chunk.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
            let extra = fetch_index(s, format!("UID FETCH {set} (UID FLAGS)")).await?;
            index.positions.extend(extra.positions);
            index.flags.extend(extra.flags);
        }
        if index.positions.iter().any(|(_, uid)| !index.flags.contains_key(uid)) {
            return Err(incomplete_fetch());
        }
        let local: HashMap<_, _> = known.into_iter().map(|(u, s, f)| (u, (s, f))).collect();
        let vanished = expand_vanished_in(&index.vanished, &local);
        if full {
            missing = index.flags.keys().copied()
                .filter(|u| (floor..=max_uid).contains(u) && !local.contains_key(u))
                .collect();
            missing.sort_unstable();
        }
        scope.write(store, || {
            for (uid, old_flags) in local {
                if vanished.binary_search(&uid).is_ok() || ((full || uid < floor) && !index.flags.contains_key(&uid)) {
                    store.remove_message(mailbox_id, uid)?;
                    report.removed += 1;
                } else if let Some(&flags) = index.flags.get(&uid) {
                    if flags != old_flags {
                        store.set_flags(mailbox_id, uid, flags.0, flags.1)?;
                        report.flags_changed += 1;
                    }
                }
            }
            Ok(())
        })?;
    }

    // 3. Download headers for newly arrived and missing messages in 200-UID chunks.
    let mut new_uids: Vec<(u32, u32)> = Vec::new();
    for chunk in fresh.chunks(200).chain(missing.chunks(200)) {
        let headers = fetch_headers(s, chunk).await?;
        scope.write(store, || {
            for (uid, p) in headers {
                new_uids.push((uid, p.size));
                cache_header(store, account, mailbox_id, uid, p)?;
                report.added += 1;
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
        let bodies: HashMap<_, _> = fetches.iter().filter_map(|f| Some((f.uid?, f.body()?))).collect();
        scope.write(store, || {
            for &(uid, _) in chunk {
                let raw = bodies.get(&uid).ok_or_else(incomplete_fetch)?;
                let (text, html) = parse_body(raw);
                store.save_body(mailbox_id, uid, &text, html.as_deref(), raw)?;
                report.bodies_downloaded += 1;
            }
            Ok(())
        })?;
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    scope.write(store, || store.mark_synced(mailbox_id, now))?;
    report.not_loaded = mailbox.exists.saturating_sub(store.uids(mailbox_id)?.len() as u32);
    // Remember the server's state only when every message that could be
    // kept offline has been, so the short cut never leaves any behind.
    if store.without_body(mailbox_id, BODY_DOWNLOAD_MAX_BYTES, 1)?.is_empty() {
        let final_state = mailbox.highest_modseq.map(|m| {
            format_seen_state(m, mailbox.exists, mailbox.uid_next.unwrap_or(0), mailbox.uid_validity, floor)
        });
        scope.write(store, || store.set_seen_state(mailbox_id, final_state.as_deref()))?;
    }
    Ok(report)
}

