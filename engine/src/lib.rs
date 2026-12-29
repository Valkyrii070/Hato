//! Hato mail engine.
//!
//! Stage 1: a read-only inbox. The engine signs in over IMAP, copies the
//! inbox into a local SQLite store, and keeps that copy in step with the
//! server. Everything the interface shows is read from the store, so mail
//! stays readable offline.

pub mod error;
pub mod imap;
pub mod store;

pub use error::{Error, Result};
pub use imap::{fetch_body, sync_inbox, SyncReport};
pub use store::{Account, MessageBody, MessageSummary, Security, Store};
