//! Sending mail over SMTP, and keeping a copy in the Sent folder.

use crate::error::{Error, Result};
use crate::imap::save_to_sent;
use crate::store::{is_loopback, Account, MessageSummary, SmtpSecurity};
use lettre::message::header::ContentType;
use lettre::message::Mailbox;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use std::time::{SystemTime, UNIX_EPOCH};

/// A plain-text message to send.
#[derive(Debug, Clone, Default)]
pub struct Outgoing {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub body: String,
    /// The Message-ID being replied to, without angle brackets.
    pub in_reply_to: Option<String>,
}

impl Outgoing {
    /// A reply to a message in the inbox: addressed to its sender, with
    /// "Re:" added once, and linked so mail apps show it in the same thread.
    pub fn reply_to(original: &MessageSummary, body: &str) -> Outgoing {
        let subject = if original.subject.to_lowercase().starts_with("re:") {
            original.subject.clone()
        } else {
            format!("Re: {}", original.subject)
        };
        Outgoing {
            to: vec![original.from_addr.clone()],
            cc: Vec::new(),
            subject,
            body: body.to_string(),
            in_reply_to: original.message_id.clone(),
        }
    }
}

/// What happened when a message was sent.
#[derive(Debug, Clone)]
pub struct SendReport {
    pub message_id: String,
    /// The Sent folder the copy was saved in, or why it could not be saved.
    /// The message has gone out either way.
    pub saved_copy: std::result::Result<String, String>,
}

fn mailbox(addr: &str, name: &str) -> Result<Mailbox> {
    let address = addr
        .trim()
        .parse()
        .map_err(|_| Error::Other(format!("\"{addr}\" is not a valid email address")))?;
    let name = name.trim();
    Ok(Mailbox::new(if name.is_empty() { None } else { Some(name.to_string()) }, address))
}

/// Sends a message, then saves a copy in the Sent folder.
///
/// The password is used for these sign-ins and is not kept anywhere.
pub async fn send_message(account: &Account, password: &str, out: &Outgoing) -> Result<SendReport> {
    let smtp = account
        .smtp
        .as_ref()
        .ok_or_else(|| Error::Other("this account has no sending settings yet".into()))?;
    if out.to.is_empty() {
        return Err(Error::Other("the message has no recipient".into()));
    }

    let domain = smtp.from_addr.rsplit('@').next().unwrap_or("localhost");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let message_id = format!("{nanos:x}.{:x}@{domain}", std::process::id());

    let mut b = Message::builder()
        .from(mailbox(&smtp.from_addr, &smtp.from_name)?)
        .subject(out.subject.clone())
        .message_id(Some(format!("<{message_id}>")));
    for to in &out.to {
        b = b.to(mailbox(to, "")?);
    }
    for cc in &out.cc {
        b = b.cc(mailbox(cc, "")?);
    }
    if let Some(id) = &out.in_reply_to {
        let id = format!("<{}>", id.trim_matches(|c| c == '<' || c == '>'));
        b = b.in_reply_to(id.clone()).references(id);
    }
    let message = b
        .header(ContentType::TEXT_PLAIN)
        .body(out.body.clone())
        .map_err(|e| Error::Send(e.to_string()))?;
    let raw = message.formatted();

    let builder = match smtp.security {
        SmtpSecurity::Tls => AsyncSmtpTransport::<Tokio1Executor>::relay(&smtp.host)
            .map_err(|e| Error::Send(e.to_string()))?,
        SmtpSecurity::StartTls => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&smtp.host)
            .map_err(|e| Error::Send(e.to_string()))?,
        SmtpSecurity::PlainLocalOnly => {
            // Never send a password unencrypted to another machine.
            if !is_loopback(&smtp.host) {
                return Err(Error::Send(
                    "refusing an unencrypted connection to a server that is not on this computer".into(),
                ));
            }
            AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&smtp.host)
        }
    };
    let transport = builder
        .port(smtp.port)
        .credentials(Credentials::new(account.username.clone(), password.to_string()))
        .build();
    transport
        .send(message)
        .await
        .map_err(|e| Error::Send(e.to_string()))?;

    // The message is out. A failed copy is reported, not treated as a failed send.
    let saved_copy = save_to_sent(account, password, &raw)
        .await
        .map_err(|e| e.to_string());
    Ok(SendReport { message_id, saved_copy })
}
