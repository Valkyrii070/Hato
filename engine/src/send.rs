//! Sending mail over SMTP, and keeping a copy in the Sent folder.

use crate::error::{Error, Result};
use crate::imap::save_to_sent;
use crate::store::{is_loopback, Account, MessageSummary, SmtpSecurity};
use crate::parts::Recipients;
use lettre::message::header::ContentType;
use lettre::message::{Attachment as MimeAttachment, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::{Credentials, Mechanism, DEFAULT_MECHANISMS};
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::transport::smtp::extension::ClientId;
use lettre::{Executor, Message, Tokio1Executor};
use std::time::{SystemTime, UNIX_EPOCH};

/// A plain-text message to send.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outgoing {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub body: String,
    /// The same message with formatting, as HTML. When set, the message is
    /// sent with both: `body` for plain readers, this for the rest.
    pub html: Option<String>,
    /// People who get the message without the others seeing that they did.
    pub bcc: Vec<String>,
    /// The Message-ID being replied to, without angle brackets.
    pub in_reply_to: Option<String>,
    /// The Message-IDs of the whole conversation so far, oldest first, ending
    /// with the one being replied to. This is what keeps a long conversation
    /// together in every mail program. Fill it with `in_conversation`.
    pub references: Vec<String>,
    pub attachments: Vec<Attachment>,
    /// Optional sender address override (for iCloud aliases, Hide My Email, or Gmail "Send mail as").
    pub from_addr: Option<String>,
    /// Optional sender display-name override paired with `from_addr`.
    pub from_name: Option<String>,
    /// Optional `Reply-To` address header.
    pub reply_to: Option<String>,
}

/// A file to send with a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub name: String,
    /// For example "application/pdf". Anything unrecognised is sent as a
    /// plain download.
    pub mime: String,
    pub data: Vec<u8>,
}

fn prefixed(subject: &str, prefixes: &[&str], add: &str) -> String {
    let lower = subject.trim_start().to_lowercase();
    if prefixes.iter().any(|p| lower.starts_with(p)) {
        subject.to_string()
    } else {
        format!("{add} {subject}")
    }
}

impl Outgoing {
    /// A reply to a message in the inbox: addressed to its sender, with
    /// "Re:" added once, and linked so mail apps show it in the same thread.
    pub fn reply_to(original: &MessageSummary, body: &str) -> Outgoing {
        Outgoing {
            to: vec![original.from_addr.clone()],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: prefixed(&original.subject, &["re:"], "Re:"),
            body: body.to_string(),
            html: None,
            in_reply_to: original.message_id.clone(),
            references: original.message_id.iter().cloned().collect(),
            attachments: Vec::new(),
            ..Outgoing::default()
        }
    }

    /// Carries the original's own conversation history into a reply, read
    /// from the original's saved copy. Without it a reply to a reply names
    /// only its parent, and some mail programs then split the conversation.
    ///
    /// It also honours the original's Reply-To: where the sender asked for
    /// replies at another address, the reply goes there.
    pub fn in_conversation(mut self, original_raw: &[u8]) -> Outgoing {
        if let (Some(reply_to), Some(first)) = (crate::parts::reply_address(original_raw), self.to.first_mut()) {
            *first = reply_to;
            // Deduplicate To and Cc in case Reply-To already appeared in Reply-All.
            let mut seen: Vec<String> = Vec::new();
            self.to.retain(|a| {
                let key = a.to_lowercase();
                if seen.contains(&key) {
                    false
                } else {
                    seen.push(key);
                    true
                }
            });
            self.cc.retain(|a| {
                let key = a.to_lowercase();
                if seen.contains(&key) {
                    false
                } else {
                    seen.push(key);
                    true
                }
            });
        }
        let Some(parent) = self.in_reply_to.clone() else { return self };
        let mut ids = crate::parts::references(original_raw);
        ids.retain(|id| id != &parent);
        ids.push(parent);
        self.references = ids;
        self
    }

    /// Removes any of the user's own alias addresses from `to`/`cc` (for Reply-All)
    /// unless doing so would leave `to` empty.
    pub fn exclude_addresses(mut self, mine: &[String]) -> Outgoing {
        let lower: Vec<String> = mine.iter().map(|s| s.trim().to_ascii_lowercase()).collect();
        self.cc.retain(|a| !lower.contains(&a.trim().to_ascii_lowercase()));
        if self.to.len() > 1 {
            let kept: Vec<String> = self
                .to
                .iter()
                .filter(|a| !lower.contains(&a.trim().to_ascii_lowercase()))
                .cloned()
                .collect();
            if !kept.is_empty() {
                self.to = kept;
            }
        }
        self
    }

    /// A reply to everyone: the sender, plus everyone the original went to,
    /// leaving out `my_addr` and anyone listed twice.
    pub fn reply_all(original: &MessageSummary, sent_to: &Recipients, my_addr: &str, body: &str) -> Outgoing {
        let mut out = Outgoing::reply_to(original, body);
        let mut seen: Vec<String> = vec![my_addr.to_lowercase(), original.from_addr.to_lowercase()];
        let mut fresh = |list: &[String]| -> Vec<String> {
            let mut keep = Vec::new();
            for a in list {
                let key = a.to_lowercase();
                if !key.is_empty() && !seen.contains(&key) {
                    seen.push(key);
                    keep.push(a.clone());
                }
            }
            keep
        };
        let extra_to = fresh(&sent_to.to);
        out.cc = fresh(&sent_to.cc);
        out.to.extend(extra_to);
        out
    }

    /// A message passing the original on to someone else: no recipient yet,
    /// "Fwd:" added once, and not linked to the original's conversation.
    pub fn forward(original: &MessageSummary, body: &str) -> Outgoing {
        Outgoing {
            subject: prefixed(&original.subject, &["fwd:", "fw:"], "Fwd:"),
            body: body.to_string(),
            ..Outgoing::default()
        }
    }

    /// An RFC 6047 iTIP `METHOD:REPLY` calendar RSVP addressed to the event's
    /// organizer (falling back to the message sender if ORGANIZER is omitted).
    pub fn calendar_reply(
        original: &MessageSummary,
        invite: &crate::calendar::CalendarInvite,
        my_addr: &str,
        my_name: &str,
        status: crate::calendar::RsvpStatus,
        now_unix: i64,
    ) -> Outgoing {
        let recipient = invite
            .organizer_email
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&original.from_addr)
            .to_string();
        let ics = crate::calendar::build_rsvp_ics(invite, my_addr, my_name, status, now_unix);
        let label = status.label();
        let subject = format!("{label}: {}", invite.summary);
        let body = format!("{label}: {}\n", invite.summary);
        Outgoing {
            to: if recipient.is_empty() { Vec::new() } else { vec![recipient] },
            cc: Vec::new(),
            bcc: Vec::new(),
            subject,
            body,
            html: None,
            in_reply_to: original.message_id.clone(),
            references: original.message_id.iter().cloned().collect(),
            attachments: vec![Attachment {
                name: "reply.ics".into(),
                mime: "text/calendar; charset=utf-8; method=REPLY".into(),
                data: ics.into_bytes(),
            }],
            ..Outgoing::default()
        }
    }
}

/// What happened when a message was sent.
#[derive(Debug, Clone)]
pub struct SendReport {
    pub message_id: String,
    /// The Sent folder the copy was saved in, or why it could not be saved.
    /// The message has gone out either way.
    /// The folder the copy went to, or why it could not be saved. An empty
    /// name means the mail service keeps its own copy and none was made.
    pub saved_copy: std::result::Result<String, String>,
}

fn mailbox(addr: &str, name: &str) -> Result<Mailbox> {
    let invalid = || Error::Other(format!("\"{addr}\" is not a valid email address"));
    if addr.contains(['\r', '\n']) {
        return Err(invalid());
    }
    let mut mailbox: Mailbox = addr.trim().parse().map_err(|_| invalid())?;
    if !name.trim().is_empty() {
        mailbox.name = Some(name.trim().into());
    }
    Ok(mailbox)
}

/// Sends a message, then saves a copy in the Sent folder.
///
/// The password is used for these sign-ins and is not kept anywhere.
pub async fn send_message(account: &Account, password: &str, out: &Outgoing) -> Result<SendReport> {
    let smtp = account
        .smtp
        .as_ref()
        .ok_or_else(|| Error::Other("this account has no sending settings yet".into()))?;
    if out.to.is_empty() && out.cc.is_empty() && out.bcc.is_empty() {
        return Err(Error::Other("the message has no recipient".into()));
    }

    let effective_from_addr = out
        .from_addr
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&smtp.from_addr);
    let effective_from_name = out
        .from_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&smtp.from_name);

    let sender = mailbox(effective_from_addr, effective_from_name)?;
    let domain = sender.email.domain();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let message_id = format!("{nanos:x}.{:x}@{domain}", std::process::id());

    let mut b = Message::builder()
        .from(sender)
        .subject(out.subject.clone())
        .message_id(Some(format!("<{message_id}>")));
    if let Some(reply_to) = out.reply_to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        b = b.reply_to(mailbox(reply_to, "")?);
    }
    for to in &out.to {
        b = b.to(mailbox(to, "")?);
    }
    for cc in &out.cc {
        b = b.cc(mailbox(cc, "")?);
    }
    // Bcc addresses get the message but are left out of what is sent.
    for bcc in &out.bcc {
        b = b.bcc(mailbox(bcc, "")?);
    }
    if let Some(id) = &out.in_reply_to {
        let bracket = |id: &str| format!("<{}>", id.trim_matches(|c| c == '<' || c == '>'));
        let chain = if out.references.is_empty() {
            bracket(id)
        } else {
            out.references.iter().map(|r| bracket(r)).collect::<Vec<_>>().join(" ")
        };
        b = b.in_reply_to(bracket(id)).references(chain);
    }
    let formatted = out.html.as_ref().filter(|h| !h.trim().is_empty());
    let single_calendar = formatted.is_none()
        && out.attachments.len() == 1
        && out.attachments[0].mime.to_ascii_lowercase().starts_with("text/calendar");
    let message = if out.attachments.is_empty() {
        match formatted {
            // Formatted mail always carries the plain text too, for
            // programs and people that prefer it.
            Some(html) => b.multipart(MultiPart::alternative_plain_html(out.body.clone(), html.clone())),
            None => b.header(ContentType::TEXT_PLAIN).body(out.body.clone()),
        }
    } else if single_calendar {
        // RFC 6047 iTIP messages (e.g. calendar RSVPs) travel as an inline
        // text/calendar alternative alongside a plain-text summary so iCloud,
        // Apple Mail, Gmail, and Outlook process them automatically.
        let a = &out.attachments[0];
        let kind = ContentType::parse(&a.mime)
            .unwrap_or_else(|_| ContentType::parse("text/calendar; charset=utf-8").expect("valid type"));
        let cal_part = SinglePart::builder().header(kind).body(a.data.clone());
        b.multipart(MultiPart::alternative().singlepart(SinglePart::plain(out.body.clone())).singlepart(cal_part))
    } else {
        let mut parts = match formatted {
            Some(html) => MultiPart::mixed().multipart(MultiPart::alternative_plain_html(out.body.clone(), html.clone())),
            None => MultiPart::mixed().singlepart(SinglePart::plain(out.body.clone())),
        };
        for a in &out.attachments {
            let kind = ContentType::parse(&a.mime)
                .unwrap_or_else(|_| ContentType::parse("application/octet-stream").expect("valid type"));
            parts = parts.singlepart(MimeAttachment::new(a.name.clone()).body(a.data.clone(), kind));
        }
        b.multipart(parts)
    }
    .map_err(|e| Error::Send(e.to_string()))?;
    let raw = message.formatted();

    // Use lettre’s transport connection and authentication separately from
    // submission. Before MAIL FROM, a dropped connection is safe to retry.
    // Afterwards the server may have accepted DATA but lost the final reply.
    let tls_parameters = || TlsParameters::new(smtp.host.clone()).map_err(|e| Error::Send(e.to_string()));
    let tls = match smtp.security {
        SmtpSecurity::Tls => Tls::Wrapper(tls_parameters()?),
        SmtpSecurity::StartTls => Tls::Required(tls_parameters()?),
        SmtpSecurity::PlainLocalOnly if is_loopback(&smtp.host) => Tls::None,
        SmtpSecurity::PlainLocalOnly => {
            return Err(Error::Send(
                "refusing an unencrypted connection to a server that is not on this computer".into(),
            ));
        }
    };
    let sign_in = async {
        let mut connection = Tokio1Executor::connect(
            &smtp.host, smtp.port, Some(crate::imap::sign_in_limit()), &ClientId::default(), &tls,
        ).await?;
        let credentials = Credentials::new(account.username.clone(), password.to_string());
        let mechanisms = if account.oauth { &[Mechanism::Xoauth2][..] } else { DEFAULT_MECHANISMS };
        connection.auth(mechanisms, &credentials).await?;
        Ok::<_, lettre::transport::smtp::Error>(connection)
    };
    let mut connection = tokio::time::timeout(crate::imap::sign_in_limit(), sign_in)
        .await
        .map_err(|_| Error::Connect("the mail server stopped responding".into()))?
        .map_err(|e| smtp_error(e, false))?;
    tokio::time::timeout(crate::imap::time_limit(), connection.send(message.envelope(), &raw))
        .await
        .map_err(|_| delivery_unknown())?
        .map_err(|e| smtp_error(e, true))?;
    // A missing QUIT response cannot undo an acknowledged delivery.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), connection.abort()).await;

    // The message is out. A failed copy is reported, not treated as a failed send.
    // Gmail files its own copy of sent mail; a second one would show twice.
    let saved_copy = if account.save_sent {
        save_to_sent(account, password, &raw)
            .await
            .map_err(|e| e.to_string())
    } else {
        Ok(String::new())
    };
    Ok(SendReport { message_id, saved_copy })
}

fn delivery_unknown() -> Error {
    Error::Other("Delivery could not be confirmed. Check Sent or contact the recipient before retrying.".into())
}

fn smtp_error(e: lettre::transport::smtp::Error, submitting: bool) -> Error {
    if e.status().is_some_and(|code| matches!(code.to_string().as_str(), "530" | "534" | "535")) {
        Error::SignIn(e.to_string())
    } else if e.is_permanent() || e.is_client() {
        Error::Send(e.to_string())
    } else if !submitting || e.is_transient() {
        Error::Connect(e.to_string())
    } else {
        delivery_unknown()
    }
}

/// What sending the outbox did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OutboxReport {
    pub sent: u32,
    /// Deliveries accepted by SMTP but missing their requested Sent copy.
    pub copy_failed: u32,
    /// The server rejected the current credentials. Messages remain queued.
    pub sign_in_failed: bool,
    /// Newly refused messages held for correction in the Outbox.
    pub refused: u32,
    /// Messages still in the queue, including scheduled and paused items.
    pub waiting: u32,
}

/// Explicitly tries the account's queue, including items in temporary backoff.
/// Future schedules, editing holds and permanent failures are never bypassed.
pub async fn flush_outbox(store: &crate::store::Store, account: &Account, password: &str) -> Result<OutboxReport> {
    flush_queue(store, account, password, None, true).await
}

/// Background sync respects both the user's schedule and transient retry deadlines.
pub async fn flush_outbox_due(store: &crate::store::Store, account: &Account, password: &str) -> Result<OutboxReport> {
    flush_queue(store, account, password, None, false).await
}

/// Deliver only the message requested by the composer, without flushing unrelated mail.
pub async fn flush_outbox_item(
    store: &crate::store::Store,
    account: &Account,
    password: &str,
    id: i64,
) -> Result<OutboxReport> {
    flush_queue(store, account, password, Some(id), true).await
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

async fn flush_queue(
    store: &crate::store::Store,
    account: &Account,
    password: &str,
    only: Option<i64>,
    manual: bool,
) -> Result<OutboxReport> {
    let mut report = OutboxReport::default();
    let mut ids = store.outgoing_ids(&account.name, only)?.into_iter();
    while let Some(id) = ids.next() {
        let now = unix_now();
        // A claim covers SMTP and the subsequent IMAP copy. Expiry permits
        // manual recovery only. It does not trigger a second automatic send.
        let until = now + 2 * crate::imap::time_limit().as_secs() as i64 + 300;
        use crate::store::OutboxClaim;
        let item = match store.claim_outgoing(id, account, now, until, manual)? {
            OutboxClaim::Ready(item) => item,
            OutboxClaim::Waiting => {
                report.waiting += 1;
                continue;
            }
            OutboxClaim::SenderChanged => {
                report.refused += 1;
                continue;
            }
        };
        match send_message(account, password, &item.message).await {
            Ok(sent) => {
                store.complete_outgoing(id, until)?;
                report.sent += 1;
                if sent.saved_copy.is_err() {
                    report.copy_failed += 1;
                }
            }
            Err(e @ (Error::Connect(_) | Error::SignIn(_))) => {
                report.sign_in_failed = matches!(e, Error::SignIn(_));
                store.defer_outgoing(id, until, unix_now())?;
                report.waiting += 1 + ids.len() as u32;
                break;
            }
            Err(e) => {
                store.refuse_outgoing(id, until, &e.to_string())?;
                report.refused += 1;
            }
        }
    }
    Ok(report)
}
