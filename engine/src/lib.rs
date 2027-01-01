//! Hato mail engine.
//!
//! The engine signs in over IMAP, copies the inbox into a local SQLite store,
//! and keeps that copy in step with the server. Everything the interface shows
//! is read from the store, so mail stays readable offline.
//!
//! Stage 1: read-only inbox. Stage 2: mark read, flag, archive, delete, send.
//! Stage 3: all inboxes in one list, conversations and search. Stage 4:
//! attachments, drafts, token sign-in. Stage 5: every folder, moving mail,
//! an outbox for sending offline, instant delivery, signatures, contacts.

pub mod calendar;
pub mod error;
pub mod drafts;
pub mod imap;
pub mod names;
pub mod parts;
pub mod send;
pub mod store;

pub use calendar::{
    build_rsvp_ics, calendar_invite, parse_ics, CalendarDateTime, CalendarInvite, CalendarMethod, RsvpStatus,
};
pub use error::{Error, Result};
pub use drafts::draft_from_message;
pub use imap::{
    archive, check_sign_in, close_all_pooled_sessions, close_pooled_sessions, create_folder, delete, delete_folder,
    fetch_attachment_in, fetch_body, fetch_body_in, junk, load_older, rename_folder, search_server, set_flagged,
    set_seen, set_time_limit, sync_folder, sync_inbox, wait_for_change, wait_for_change_until, SyncReport,
};
pub use parts::{
    attachment_data, attachments, html_with_inline_images, recipients, reply_address, split_addresses,
    unsubscribe_info, AttachmentInfo, Recipients, UnsubscribeInfo,
};
pub use send::{flush_outbox, flush_outbox_due, flush_outbox_item, send_message, Attachment, OutboxReport, Outgoing, SendReport};
pub use store::{
    Account, Action, Alias, Contact, Conversation, Draft, Folder, MessageBody, MessageSummary, OutboxItem, Pending,
    RemoteAttachment, Role, Security, Smtp, SmtpSecurity, Store, Vip,
};
