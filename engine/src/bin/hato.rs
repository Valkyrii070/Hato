//! A small command-line front end for trying the engine before the app exists.
//!
//!   hato add <name> <host> <user> [--port N] [--local-test]
//!   hato sync <name>
//!   hato list <name> [--limit N]
//!   hato show <name> <uid> [--offline]
//!   hato accounts

use hato_engine::{fetch_body, sync_inbox, Account, Error, Result, Security, Store};
use std::path::PathBuf;

fn db_path() -> PathBuf {
    if let Ok(p) = std::env::var("HATO_DB") {
        return PathBuf::from(p);
    }
    let base = std::env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".local/share")
        });
    base.join("hato").join("hato.db")
}

/// Asks for the password in the terminal. It is never taken from the command
/// line, where it would end up in shell history.
fn password_for(account: &Account) -> Result<String> {
    // For automated tests against a server on this computer only.
    if account.security == Security::PlainLocalOnly {
        if let Ok(p) = std::env::var("HATO_TEST_PASSWORD") {
            return Ok(p);
        }
    }
    let prompt = format!("Password for {} on {}: ", account.username, account.host);
    Ok(rpassword::prompt_password(prompt)?)
}

fn need_account(store: &Store, name: &str) -> Result<Account> {
    store
        .account(name)?
        .ok_or_else(|| Error::Other(format!("no account called \"{name}\". Add it with: hato add")))
}

fn when(ts: i64) -> String {
    // Days-since-epoch arithmetic, UTC. Enough for a test tool.
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", secs / 3600, (secs % 3600) / 60)
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1).cloned())
}

async fn run(args: Vec<String>) -> Result<()> {
    let store = Store::open(&db_path())?;
    let positional: Vec<&String> = {
        let mut out = Vec::new();
        let mut skip = false;
        for a in &args {
            if skip {
                skip = false;
                continue;
            }
            if a == "--port" || a == "--limit" {
                skip = true;
                continue;
            }
            if a.starts_with("--") {
                continue;
            }
            out.push(a);
        }
        out
    };
    match positional.first().map(|s| s.as_str()) {
        Some("add") if positional.len() == 4 => {
            let local = args.iter().any(|a| a == "--local-test");
            let port = flag_value(&args, "--port")
                .and_then(|p| p.parse().ok())
                .unwrap_or(if local { 143 } else { 993 });
            let security = if local { Security::PlainLocalOnly } else { Security::Tls };
            let a = store.add_account(positional[1], positional[2], port, positional[3], security)?;
            println!("Added {} ({} on {}:{})", a.name, a.username, a.host, a.port);
        }
        Some("accounts") => {
            for a in store.accounts()? {
                println!("{}  {} on {}:{}", a.name, a.username, a.host, a.port);
            }
        }
        Some("sync") if positional.len() == 2 => {
            let account = need_account(&store, positional[1])?;
            let password = password_for(&account)?;
            let r = sync_inbox(&store, &account, &password).await?;
            println!(
                "Inbox in step: {} on server, {} new, {} removed, {} flag changes{}",
                r.total_on_server,
                r.added,
                r.removed,
                r.flags_changed,
                if r.rebuilt { " (local copy rebuilt)" } else { "" }
            );
        }
        Some("list") if positional.len() == 2 => {
            let account = need_account(&store, positional[1])?;
            let limit = flag_value(&args, "--limit").and_then(|p| p.parse().ok()).unwrap_or(25);
            let unread = store.unread_count(&account)?;
            match store.last_sync(&account)? {
                Some(t) => println!("All Inboxes  {unread} unread  (as of {} UTC)", when(t)),
                None => println!("Not synced yet. Run: hato sync {}", account.name),
            }
            for m in store.inbox(&account, limit)? {
                let who = if m.from_name.is_empty() { &m.from_addr } else { &m.from_name };
                println!(
                    "{}{} {:>6}  {}  {:<24.24}  {}",
                    if m.seen { ' ' } else { '*' },
                    if m.flagged { '!' } else { ' ' },
                    m.uid,
                    when(m.date),
                    who,
                    m.subject
                );
            }
        }
        Some("show") if positional.len() == 3 => {
            let account = need_account(&store, positional[1])?;
            let uid: u32 = positional[2]
                .parse()
                .map_err(|_| Error::Other("the message number must be a whole number".into()))?;
            let body = match store.body(&account, uid)? {
                Some(b) => b,
                None if args.iter().any(|a| a == "--offline") => {
                    return Err(Error::Other(
                        "that message has not been downloaded yet, so it cannot be shown offline".into(),
                    ))
                }
                None => {
                    let password = password_for(&account)?;
                    fetch_body(&store, &account, &password, uid).await?
                }
            };
            println!("{}", body.text);
        }
        _ => {
            eprintln!(
                "hato add <name> <host> <user> [--port N] [--local-test]\n\
                 hato sync <name>\nhato list <name> [--limit N]\n\
                 hato show <name> <uid> [--offline]\nhato accounts"
            );
            std::process::exit(2);
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(args).await {
        eprintln!("hato: {e}");
        std::process::exit(1);
    }
}
