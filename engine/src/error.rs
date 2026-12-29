use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("could not reach the mail server: {0}")]
    Connect(String),
    #[error("the server refused the sign-in: {0}")]
    SignIn(String),
    #[error("mail server error: {0}")]
    Imap(#[from] async_imap::error::Error),
    #[error("local store error: {0}")]
    Store(#[from] rusqlite::Error),
    #[error("input or output error: {0}")]
    Io(#[from] std::io::Error),
    #[error("the message could not be sent: {0}")]
    Send(String),
    #[error("{0}")]
    Other(String),
}
