//! Accounts from GNOME Settings › Online Accounts.
//!
//! Hato integrates directly with GNOME Online Accounts (`org.gnome.OnlineAccounts`)
//! for both OAuth2 providers (Google, Microsoft 365 / Outlook.com) and
//! password-based IMAP/SMTP accounts configured in GNOME Settings (such as
//! iCloud, Fastmail, or Yahoo). Credentials stay inside GNOME Online Accounts
//! and are fetched on demand so Hato never stores passwords itself.

use gtk::gio;
use gtk::glib;
use gtk::prelude::ToVariant;

const BUS: &str = "org.gnome.OnlineAccounts";
const ROOT: &str = "/org/gnome/OnlineAccounts";
const ACCOUNT: &str = "org.gnome.OnlineAccounts.Account";
const MAIL: &str = "org.gnome.OnlineAccounts.Mail";
const OAUTH2: &str = "org.gnome.OnlineAccounts.OAuth2Based";
const PASSWORD: &str = "org.gnome.OnlineAccounts.PasswordBased";

/// A mail account managed by GNOME Settings › Online Accounts.
#[derive(Debug, Clone)]
pub struct OnlineAccount {
    pub path: String,
    /// Provider display name, e.g. "Google", "Microsoft 365", or "IMAP and SMTP".
    pub provider: String,
    pub email: String,
    pub display_name: String,
    pub imap_host: String,
    pub imap_starttls: bool,
    pub imap_user: String,
    pub smtp_host: String,
    pub smtp_tls: bool,
    /// True when the account authenticates with `XOAUTH2` (`OAuth2Based`),
    /// false when it uses a GOA-managed password (`PasswordBased`).
    pub oauth: bool,
}

fn call_with_args(
    path: &str,
    interface: &str,
    method: &str,
    args: Option<&glib::Variant>,
) -> Result<glib::Variant, String> {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).map_err(|e| e.to_string())?;
    bus.call_sync(
        Some(BUS),
        path,
        interface,
        method,
        args,
        None,
        gio::DBusCallFlags::NONE,
        15_000,
        gio::Cancellable::NONE,
    )
    .map_err(|e| e.message().to_string())
}

fn call(path: &str, interface: &str, method: &str) -> Result<glib::Variant, String> {
    call_with_args(path, interface, method, None)
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// Mail accounts in GNOME Settings (both OAuth2 and PasswordBased IMAP/SMTP).
/// Empty when Online Accounts is not running or has none. Safe to call from a
/// background thread.
pub fn accounts() -> Vec<OnlineAccount> {
    let Ok(reply) = call(ROOT, "org.freedesktop.DBus.ObjectManager", "GetManagedObjects") else {
        return Vec::new();
    };
    type Props = std::collections::HashMap<String, glib::Variant>;
    type Objects = std::collections::HashMap<glib::variant::ObjectPath, std::collections::HashMap<String, Props>>;
    let Some((objects,)) = reply.get::<(Objects,)>() else { return Vec::new() };
    let mut found = Vec::new();
    for (path, interfaces) in objects {
        let (Some(account), Some(mail)) = (interfaces.get(ACCOUNT), interfaces.get(MAIL)) else { continue };
        let is_oauth = interfaces.contains_key(OAUTH2);
        let is_password = interfaces.contains_key(PASSWORD);
        if !is_oauth && !is_password {
            continue;
        }
        let text = |p: &Props, key: &str| p.get(key).and_then(|v| v.get::<String>()).unwrap_or_default();
        let flag = |p: &Props, key: &str| p.get(key).and_then(|v| v.get::<bool>()).unwrap_or(false);
        if flag(account, "MailDisabled") {
            continue;
        }
        let email = text(mail, "EmailAddress");
        let imap_host = text(mail, "ImapHost");
        let imap_ssl = flag(mail, "ImapUseSsl");
        let imap_tls = flag(mail, "ImapUseTls");
        let (parsed_host, _) = host_and_port(&imap_host, 993);
        if email.is_empty()
            || imap_host.is_empty()
            || (!imap_ssl && !imap_tls && !is_loopback_host(&parsed_host))
        {
            continue;
        }
        let imap_user = text(mail, "ImapUserName");
        let smtp_ssl = flag(mail, "SmtpUseSsl");
        let smtp_starttls = flag(mail, "SmtpUseTls");
        let raw_smtp_host = text(mail, "SmtpHost");
        let (parsed_smtp_host, _) = host_and_port(&raw_smtp_host, 587);
        let smtp_host = if smtp_ssl || smtp_starttls || is_loopback_host(&parsed_smtp_host) {
            raw_smtp_host
        } else {
            String::new()
        };
        found.push(OnlineAccount {
            path: path.as_str().to_string(),
            provider: text(account, "ProviderName"),
            display_name: text(mail, "Name"),
            imap_user: if imap_user.is_empty() { email.clone() } else { imap_user },
            imap_starttls: !imap_ssl && imap_tls,
            smtp_host,
            smtp_tls: smtp_ssl,
            imap_host,
            email,
            oauth: is_oauth,
        });
    }
    found.sort_by(|a, b| a.email.cmp(&b.email));
    found
}

/// Splits "host:port" (including bracketed IPv6 literals such as "[::1]:993").
pub fn host_and_port(text: &str, default_port: u16) -> (String, u16) {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix('[') {
        if let Some((host, after)) = rest.split_once(']') {
            if let Some(port) = after.strip_prefix(':').and_then(|p| p.parse().ok()) {
                return (host.to_string(), port);
            }
            return (host.to_string(), default_port);
        }
    }
    match text.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => match port.parse() {
            Ok(p) => (host.to_string(), p),
            Err(_) => (text.to_string(), default_port),
        },
        _ => (text.to_string(), default_port),
    }
}

/// Fetches a fresh credential (OAuth2 access token or GOA-managed IMAP/SMTP
/// password) from GNOME Settings for the account signing in as `user` on `host`.
/// Safe to call from a background thread.
pub fn secret(host: &str, user: &str, oauth: bool) -> Result<String, String> {
    let account = accounts()
        .into_iter()
        .find(|a| host_and_port(&a.imap_host, 993).0.eq_ignore_ascii_case(host) && a.imap_user.eq_ignore_ascii_case(user))
        .ok_or_else(|| format!("{user} is not signed in under Online Accounts in GNOME Settings"))?;
    // Renews the sign-in if it has run out.
    call(&account.path, ACCOUNT, "EnsureCredentials")?;
    if oauth || account.oauth {
        let reply = call(&account.path, OAUTH2, "GetAccessToken")?;
        reply
            .get::<(String, i32)>()
            .map(|(token, _expires)| token)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| "GNOME Settings did not return a sign-in token".to_string())
    } else {
        for key in ["imap-password", "smtp-password"] {
            let args = (key,).to_variant();
            if let Ok(reply) = call_with_args(&account.path, PASSWORD, "GetPassword", Some(&args)) {
                if let Some((pw,)) = reply.get::<(String,)>() {
                    if !pw.is_empty() {
                        return Ok(pw);
                    }
                }
            }
        }
        Err("GNOME Settings did not return a saved password for this account".to_string())
    }
}
