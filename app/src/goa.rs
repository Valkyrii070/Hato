//! Accounts from GNOME Settings › Online Accounts.
//!
//! Google does not let small apps sign in to Gmail with their own key, so
//! Hato does what Geary does: it uses the Google account already signed in to
//! in GNOME Settings, and asks GNOME for a short-lived access token each time
//! it connects. Hato never sees the Google password.

use gtk::gio;
use gtk::glib;

const BUS: &str = "org.gnome.OnlineAccounts";
const ROOT: &str = "/org/gnome/OnlineAccounts";
const ACCOUNT: &str = "org.gnome.OnlineAccounts.Account";
const MAIL: &str = "org.gnome.OnlineAccounts.Mail";
const OAUTH2: &str = "org.gnome.OnlineAccounts.OAuth2Based";

/// A mail account that GNOME Settings can sign in to with a token.
#[derive(Debug, Clone)]
pub struct OnlineAccount {
    pub path: String,
    /// For example "Google".
    pub provider: String,
    pub email: String,
    pub display_name: String,
    pub imap_host: String,
    pub imap_starttls: bool,
    pub imap_user: String,
    pub smtp_host: String,
    pub smtp_tls: bool,
}

fn call(path: &str, interface: &str, method: &str) -> Result<glib::Variant, String> {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).map_err(|e| e.to_string())?;
    bus.call_sync(
        Some(BUS),
        path,
        interface,
        method,
        None,
        None,
        gio::DBusCallFlags::NONE,
        15_000,
        gio::Cancellable::NONE,
    )
    .map_err(|e| e.message().to_string())
}

/// Mail accounts in GNOME Settings that sign in with a token. Empty when
/// Online Accounts is not running or has none. Safe to call from a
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
        if !interfaces.contains_key(OAUTH2) {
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
        if email.is_empty() || imap_host.is_empty() || (!imap_ssl && !imap_tls) {
            continue;
        }
        let imap_user = text(mail, "ImapUserName");
        let smtp_ssl = flag(mail, "SmtpUseSsl");
        let smtp_starttls = flag(mail, "SmtpUseTls");
        let smtp_host = if smtp_ssl || smtp_starttls { text(mail, "SmtpHost") } else { String::new() };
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

/// A fresh access token for the GNOME Settings account that signs in as
/// `user` on `host`. Safe to call from a background thread.
pub fn token(host: &str, user: &str) -> Result<String, String> {
    let account = accounts()
        .into_iter()
        .find(|a| host_and_port(&a.imap_host, 993).0.eq_ignore_ascii_case(host) && a.imap_user.eq_ignore_ascii_case(user))
        .ok_or_else(|| format!("{user} is not signed in under Online Accounts in GNOME Settings"))?;
    // Renews the sign-in if it has run out.
    call(&account.path, ACCOUNT, "EnsureCredentials")?;
    let reply = call(&account.path, OAUTH2, "GetAccessToken")?;
    reply
        .get::<(String, i32)>()
        .map(|(token, _expires)| token)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "GNOME Settings did not return a sign-in token".to_string())
}
