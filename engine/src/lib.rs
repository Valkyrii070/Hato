//! Hato mail engine.
//!
//! The engine signs in over IMAP, copies the inbox into a local SQLite store,
//! and keeps that copy in step with the server. Everything the interface shows
//! is read from the store, so mail stays readable offline.
//!
//! Stage 1: read-only inbox. Stage 2: mark read, flag, archive, delete, send.
//! Stage 3 so far: all inboxes in one list, conversations and search.

pub mod error;
pub mod imap;
pub mod parts;
pub mod send;
pub mod store;

pub use error::{Error, Result};
pub use imap::{archive, check_sign_in, delete, fetch_body, set_flagged, set_seen, sync_inbox, SyncReport};
pub use parts::{attachment_data, attachments, recipients, AttachmentInfo, Recipients};
pub use send::{send_message, Attachment, Outgoing, SendReport};
pub use store::{
    Account, Action, Conversation, Draft, MessageBody, MessageSummary, Security, Smtp, SmtpSecurity, Store,
};
