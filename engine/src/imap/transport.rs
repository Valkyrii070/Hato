//! IMAP network transport: TLS, STARTTLS, local-only plain TCP, COMPRESS=DEFLATE,
//! connection timeouts, and authentication (LOGIN / XOAUTH2).

use super::Session;
use crate::error::{Error, Result};
use crate::store::{is_loopback, Account, Security};
use std::fmt::Debug;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

#[derive(Debug)]
pub(super) enum ImapStream {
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

pub(super) fn idle_step_limit() -> Duration {
    time_limit().min(Duration::from_secs(30))
}

pub(super) fn stalled() -> Error {
    Error::Connect("the mail server stopped responding".into())
}


pub(super) enum FreshConnect {
    Ready(Session<ImapStream>, bool),
    RetryWithoutCompress,
}

pub(super) async fn sign_in_fresh(account: &Account, password: &str, try_compress: bool) -> Result<FreshConnect> {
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


async fn tcp(account: &Account) -> Result<TcpStream> {
    let addr = (account.host.as_str(), account.port);
    let fut = TcpStream::connect(addr);
    match tokio::time::timeout(std::time::Duration::from_secs(20), fut).await {
        Ok(Ok(s)) => Ok(s),
        Ok(Err(e)) => Err(Error::Connect(e.to_string())),
        Err(_) => Err(Error::Connect("timed out".into())),
    }
}

pub(super) async fn plain_stream(account: &Account) -> Result<TcpStream> {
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

pub(super) async fn tls_stream(account: &Account) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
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

pub(super) async fn sign_in<S>(stream: S, account: &Account, password: &str) -> Result<Session<S>>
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

pub(super) async fn sign_in_starttls(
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

