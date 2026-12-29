//! Talking to the mail server and keeping the local store in step with it.

use crate::error::{Error, Result};
use crate::store::{is_loopback, Account, MessageBody, Security, Store};
use async_imap::types::{Flag, NameAttribute};
use futures::TryStreamExt;
use mail_parser::MessageParser;
use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncWrite};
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
}

type Session<S> = async_imap::Session<S>;

/// Signs in, runs `$body` with the session bound to `$s`, then signs out.
/// Written as a macro because the encrypted and local-test connections are
/// different types.
macro_rules! with_session {
    ($account:expr, $password:expr, |$s:ident| $body:expr) => {
        match $account.security {
            Security::Tls => {
                let mut $s = sign_in(tls_stream($account).await?, $account, $password).await?;
                let r = $body;
                let _ = $s.logout().await;
                r
            }
            Security::PlainLocalOnly => {
                let mut $s = sign_in(plain_stream($account).await?, $account, $password).await?;
                let r = $body;
                let _ = $s.logout().await;
                r
            }
        }
    };
}

/// Brings the local copy of the inbox in step with the server.
///
/// The password is used for this one sign-in and is not kept anywhere.
pub async fn sync_inbox(store: &Store, account: &Account, password: &str) -> Result<SyncReport> {
    with_session!(account, password, |s| sync_session(store, account, &mut s).await)
}

/// Downloads one message in full and saves it, so it can be read offline.
pub async fn fetch_body(
    store: &Store,
    account: &Account,
    password: &str,
    uid: u32,
) -> Result<MessageBody> {
    with_session!(account, password, |s| fetch_body_session(store, account, &mut s, uid).await)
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
    with_session!(account, password, |s| move_session(store, account, &mut s, uid, Special::Archive).await)
}

/// Moves a message to the account's Trash folder. Nothing is erased for good.
/// Returns the folder it went to.
pub async fn delete(store: &Store, account: &Account, password: &str, uid: u32) -> Result<String> {
    with_session!(account, password, |s| move_session(store, account, &mut s, uid, Special::Trash).await)
}

/// Saves a copy of a sent message in the account's Sent folder, marked read.
/// Returns the folder it went to.
pub(crate) async fn save_to_sent(account: &Account, password: &str, raw: &[u8]) -> Result<String> {
    with_session!(account, password, |s| {
        let folder = special_folder(&mut s, Special::Sent).await?;
        s.append(&folder, Some("(\\Seen)"), None, raw).await?;
        Ok(folder)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Special {
    Archive,
    Trash,
    Sent,
}

/// Finds a special folder: first by the role the server reports, then by the
/// names servers commonly use.
async fn special_folder<S>(s: &mut Session<S>, which: Special) -> Result<String>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let names: Vec<_> = s.list(Some(""), Some("*")).await?.try_collect().await?;
    let by_role = names.iter().find(|n| {
        n.attributes().iter().any(|a| {
            matches!(
                (which, a),
                (Special::Archive, NameAttribute::Archive)
                    | (Special::Trash, NameAttribute::Trash)
                    | (Special::Sent, NameAttribute::Sent)
            )
        })
    });
    if let Some(n) = by_role {
        return Ok(n.name().to_string());
    }
    let (candidates, label): (&[&str], &str) = match which {
        Special::Archive => (&["Archive", "Archives", "[Gmail]/All Mail"], "Archive"),
        Special::Trash => (&["Deleted Messages", "Trash", "Deleted Items", "[Gmail]/Trash"], "Trash"),
        Special::Sent => (&["Sent Messages", "Sent", "Sent Items", "[Gmail]/Sent Mail"], "Sent"),
    };
    for c in candidates {
        if let Some(n) = names.iter().find(|n| n.name().eq_ignore_ascii_case(c)) {
            return Ok(n.name().to_string());
        }
    }
    Err(Error::Other(format!("this account has no {label} folder")))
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
    s.select("INBOX").await?;
    let mailbox_id = store.mailbox_id(account.id, "INBOX")?;
    let Some((_, seen, flagged)) = store.uids(mailbox_id)?.into_iter().find(|k| k.0 == uid) else {
        return Err(Error::Other(format!("message {uid} is not in the inbox")));
    };
    let query = format!("{}FLAGS.SILENT ({flag})", if on { "+" } else { "-" });
    let _: Vec<_> = s.uid_store(uid.to_string(), query).await?.try_collect().await?;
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
    let set = uid.to_string();
    if caps.has_str("MOVE") {
        s.uid_mv(&set, &folder).await?;
    } else {
        // Older servers: copy, mark the original deleted, then remove it.
        s.uid_copy(&set, &folder).await?;
        let _: Vec<_> = s
            .uid_store(&set, "+FLAGS.SILENT (\\Deleted)")
            .await?
            .try_collect()
            .await?;
        if caps.has_str("UIDPLUS") {
            // Removes only this message.
            let _: Vec<_> = s.uid_expunge(&set).await?.try_collect().await?;
        } else {
            let _: Vec<_> = s.expunge().await?.try_collect().await?;
        }
    }
    store.remove_message(mailbox_id, uid)?;
    Ok(folder)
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

async fn tls_stream(account: &Account) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // ring builds with a plain C compiler; the newer default needs extra build tools.
    #[allow(deprecated)]
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Connect(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from(account.host.clone())
        .map_err(|e| Error::Connect(format!("bad server name: {e}")))?;
    let tcp = tcp(account).await?;
    TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .map_err(|e| Error::Connect(e.to_string()))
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
    client
        .login(&account.username, password)
        .await
        .map_err(|(e, _)| Error::SignIn(e.to_string()))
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

async fn sync_session<S>(store: &Store, account: &Account, s: &mut Session<S>) -> Result<SyncReport>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    let mut report = SyncReport::default();
    let mailbox = s.select("INBOX").await?;
    report.total_on_server = mailbox.exists;
    let mailbox_id = store.mailbox_id(account.id, "INBOX")?;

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

    // 1. Messages already stored: pick up flag changes and deletions.
    let known = store.uids(mailbox_id)?;
    let max_uid = known.iter().map(|k| k.0).max().unwrap_or(0);
    if max_uid > 0 {
        let fetches: Vec<_> = s
            .uid_fetch(format!("1:{max_uid}"), "(UID FLAGS)")
            .await?
            .try_collect()
            .await?;
        let mut server: HashMap<u32, (bool, bool)> = HashMap::new();
        for f in &fetches {
            if let Some(uid) = f.uid {
                server.insert(uid, flags_of(f));
            }
        }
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
    }

    // 2. Messages that arrived since the last sync.
    if mailbox.exists > 0 {
        let fetches: Vec<_> = s
            .uid_fetch(
                format!("{}:*", max_uid + 1),
                "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER])",
            )
            .await?
            .try_collect()
            .await?;
        for f in &fetches {
            let Some(uid) = f.uid else { continue };
            // "n:*" always includes the newest message, even when it is older than n.
            if uid <= max_uid {
                continue;
            }
            let (seen, flagged) = flags_of(f);
            let header = f.header().unwrap_or_default();
            let parsed = MessageParser::default().parse_headers(header);
            let (subject, from_name, from_addr, date, message_id) = match &parsed {
                Some(m) => {
                    let from = m.from().and_then(|l| l.first());
                    (
                        m.subject().unwrap_or("").to_string(),
                        from.as_ref().and_then(|a| a.name()).unwrap_or("").to_string(),
                        from.as_ref().and_then(|a| a.address()).unwrap_or("").to_string(),
                        m.date().map(|d| d.to_timestamp()),
                        m.message_id().map(|s| s.to_string()),
                    )
                }
                None => (String::new(), String::new(), String::new(), None, None),
            };
            let date = date
                .or_else(|| f.internal_date().map(|d| d.timestamp()))
                .unwrap_or(0);
            store.insert_message(
                mailbox_id,
                uid,
                &subject,
                &from_name,
                &from_addr,
                date,
                seen,
                flagged,
                f.size.unwrap_or(0),
                message_id.as_deref(),
            )?;
            report.added += 1;
        }
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    store.mark_synced(mailbox_id, now)?;
    Ok(report)
}

async fn fetch_body_session<S>(
    store: &Store,
    account: &Account,
    s: &mut Session<S>,
    uid: u32,
) -> Result<MessageBody>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
{
    s.select("INBOX").await?;
    let mailbox_id = store.mailbox_id(account.id, "INBOX")?;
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
    let (text, html) = match MessageParser::default().parse(&raw) {
        Some(m) => (
            m.body_text(0).map(|c| c.into_owned()).unwrap_or_default(),
            m.body_html(0).map(|c| c.into_owned()),
        ),
        None => (String::from_utf8_lossy(&raw).into_owned(), None),
    };
    store.save_body(mailbox_id, uid, &text, html.as_deref(), &raw)?;
    Ok(MessageBody { text, html, raw })
}
