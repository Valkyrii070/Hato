//! A small command-line front end for trying the engine before the app exists.
//!
//!   hato add <name> <host> <user> [--port N] [--local-test]
//!   hato smtp <name> <host> <from-address> [--port N] [--tls] [--display "Name"] [--local-test]
//!   hato sync [name]                             (every account when no name is given)
//!   hato list <name> [--limit N]
//!   hato inbox [--limit N]                       (all accounts in one list)
//!   hato threads [name] [--limit N]              (mail grouped into conversations)
//!   hato search <words>
//!   hato show <name> <uid> [--offline]
//!   hato read|unread|flag|unflag|archive|delete <name> <uid> [--later]
//!                                                (--later: no connection; done at the next sync)
//!   hato reply <name> <uid>                      (message text from standard input)
//!   hato send <name> <to> --subject "Subject"    (message text from standard input)
//!   hato accounts

use hato_engine::{
    archive, delete, fetch_body, send_message, set_flagged, set_seen, sync_inbox, Account, Action,
    Error, Outgoing, Result, Security, SmtpSecurity, Store,
};
use std::io::Read;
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

fn print_row(m: &hato_engine::MessageSummary, with_account: bool) {
    let who = if m.from_name.is_empty() { &m.from_addr } else { &m.from_name };
    let account = if with_account { format!("{:<8.8} ", m.account) } else { String::new() };
    println!(
        "{}{} {account}{:>6}  {}  {:<24.24}  {}",
        if m.seen { ' ' } else { '*' },
        if m.flagged { '!' } else { ' ' },
        m.uid,
        when(m.date),
        who,
        m.subject
    );
}

fn uid_arg(s: &str) -> Result<u32> {
    s.parse()
        .map_err(|_| Error::Other("the message number must be a whole number".into()))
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
            if matches!(a.as_str(), "--port" | "--limit" | "--subject" | "--display") {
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
            let starttls = args.iter().any(|a| a == "--starttls");
            let port = flag_value(&args, "--port")
                .and_then(|p| p.parse().ok())
                .unwrap_or(if local || starttls { 143 } else { 993 });
            let security = if local {
                Security::PlainLocalOnly
            } else if starttls {
                Security::StartTls
            } else {
                Security::Tls
            };
            let a = store.add_account(positional[1], positional[2], port, positional[3], security)?;
            println!("Added {} ({} on {}:{})", a.name, a.username, a.host, a.port);
        }
        Some("smtp") if positional.len() == 4 => {
            let local = args.iter().any(|a| a == "--local-test");
            let tls = args.iter().any(|a| a == "--tls");
            let security = if local {
                SmtpSecurity::PlainLocalOnly
            } else if tls {
                SmtpSecurity::Tls
            } else {
                SmtpSecurity::StartTls
            };
            let port = flag_value(&args, "--port")
                .and_then(|p| p.parse().ok())
                .unwrap_or(if tls { 465 } else { 587 });
            let display = flag_value(&args, "--display").unwrap_or_default();
            store.set_smtp(positional[1], positional[2], port, security, positional[3], &display)?;
            println!("Sending for {} goes through {}:{} as {}", positional[1], positional[2], port, positional[3]);
        }
        Some(cmd @ ("read" | "unread" | "flag" | "unflag" | "archive" | "junk" | "delete")) if positional.len() == 3 => {
            let account = need_account(&store, positional[1])?;
            let uid = uid_arg(positional[2])?;
            if args.iter().any(|a| a == "--later") {
                store.queue(
                    &account,
                    match cmd {
                        "read" => Action::SetSeen { uid, seen: true },
                        "unread" => Action::SetSeen { uid, seen: false },
                        "flag" => Action::SetFlagged { uid, flagged: true },
                        "unflag" => Action::SetFlagged { uid, flagged: false },
                        "archive" => Action::Archive { uid },
                        "junk" => Action::Junk { uid },
                        _ => Action::Delete { uid },
                    },
                )?;
                println!(
                    "Done here. {} waiting for the next sync.",
                    store.pending_count(&account)?
                );
                return Ok(());
            }
            let password = password_for(&account)?;
            match cmd {
                "read" => set_seen(&store, &account, &password, uid, true).await?,
                "unread" => set_seen(&store, &account, &password, uid, false).await?,
                "flag" => set_flagged(&store, &account, &password, uid, true).await?,
                "unflag" => set_flagged(&store, &account, &password, uid, false).await?,
                "archive" => {
                    let folder = archive(&store, &account, &password, uid).await?;
                    println!("Moved to {folder}");
                }
                "junk" => {
                    let folder = hato_engine::junk(&store, &account, &password, uid).await?;
                    println!("Moved to {folder}");
                }
                _ => {
                    let folder = delete(&store, &account, &password, uid).await?;
                    println!("Moved to {folder}");
                }
            }
            println!("Done");
        }
        Some(cmd @ ("reply" | "send")) if positional.len() == 3 => {
            let account = need_account(&store, positional[1])?;
            let mut body = String::new();
            std::io::stdin().read_to_string(&mut body)?;
            let out = if cmd == "reply" {
                let uid = uid_arg(positional[2])?;
                let original = store
                    .message(&account, uid)?
                    .ok_or_else(|| Error::Other("that message is not in the inbox".into()))?;
                let reply = Outgoing::reply_to(&original, &body);
                match store.body(&account, uid)? {
                    Some(b) => reply.in_conversation(&b.raw),
                    None => reply,
                }
            } else {
                Outgoing {
                    to: vec![positional[2].clone()],
                    subject: flag_value(&args, "--subject").unwrap_or_default(),
                    body,
                    ..Default::default()
                }
            };
            let password = password_for(&account)?;
            let report = send_message(&account, &password, &out).await?;
            println!("Sent to {}", out.to.join(", "));
            match report.saved_copy {
                Ok(folder) => println!("Copy saved in {folder}"),
                Err(why) => println!("Sent, but the copy could not be saved: {why}"),
            }
        }
        Some("accounts") => {
            for a in store.accounts()? {
                println!("{}  {} on {}:{}", a.name, a.username, a.host, a.port);
            }
        }
        Some("sync") if positional.len() <= 2 => {
            let accounts = match positional.get(1) {
                Some(name) => vec![need_account(&store, name)?],
                None => store.accounts()?,
            };
            if accounts.is_empty() {
                println!("No accounts yet. Add one with: hato-cli add");
            }
            let mut failed = false;
            for account in accounts {
                let password = password_for(&account)?;
                // One account failing does not stop the others.
                match sync_inbox(&store, &account, &password).await {
                    Ok(r) => {
                        println!(
                            "{}: {} on server, {} new ({} downloaded), {} removed, {} flag changes{}{}{}",
                            account.name,
                            r.total_on_server,
                            r.added,
                            r.bodies_downloaded,
                            r.removed,
                            r.flags_changed,
                            if r.rebuilt { " (local copy rebuilt)" } else { "" },
                            if r.actions_sent > 0 {
                                format!(", {} offline actions carried out", r.actions_sent)
                            } else {
                                String::new()
                            },
                            if r.actions_failed > 0 {
                                format!(", {} offline actions not applied", r.actions_failed)
                            } else {
                                String::new()
                            }
                        );
                        for warning in r.warnings {
                            eprintln!("{}: {warning}", account.name);
                            failed = true;
                        }
                        failed |= r.actions_failed > 0;
                    }
                    Err(e) => {
                        failed = true;
                        eprintln!("{}: {e}", account.name);
                    }
                }
            }
            if failed {
                std::process::exit(1);
            }
        }
        Some("inbox") if positional.len() == 1 => {
            let limit = flag_value(&args, "--limit").and_then(|p| p.parse().ok()).unwrap_or(25);
            for m in store.all_inboxes(limit)? {
                print_row(&m, true);
            }
        }
        Some("threads") if positional.len() <= 2 => {
            let account = match positional.get(1) {
                Some(name) => Some(need_account(&store, name)?),
                None => None,
            };
            let limit = flag_value(&args, "--limit").and_then(|p| p.parse().ok()).unwrap_or(25);
            for c in store.conversations(account.as_ref(), limit)? {
                println!(
                    "{}{} {:<8.8}  {}  {:<28.28}  {}{}",
                    if c.unread > 0 { '*' } else { ' ' },
                    if c.flagged { '!' } else { ' ' },
                    c.account,
                    when(c.latest_date),
                    c.participants.join(", "),
                    c.subject,
                    if c.count > 1 { format!("  ({})", c.count) } else { String::new() }
                );
            }
        }
        Some("search") if positional.len() >= 2 => {
            let words = positional[1..].iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" ");
            let found = store.search(&words, 50)?;
            if found.is_empty() {
                println!("Nothing found for \"{words}\"");
            }
            for m in found {
                print_row(&m, true);
            }
        }
        Some("list") if positional.len() == 2 => {
            let account = need_account(&store, positional[1])?;
            let limit = flag_value(&args, "--limit").and_then(|p| p.parse().ok()).unwrap_or(25);
            let unread = store.unread_count(&account)?;
            match store.last_sync(&account)? {
                Some(t) => println!("{}  {unread} unread  (as of {} UTC)", account.name, when(t)),
                None => println!("Not synced yet. Run: hato-cli sync {}", account.name),
            }
            for m in store.inbox(&account, limit)? {
                print_row(&m, false);
            }
        }
        Some("show") if positional.len() == 3 => {
            let account = need_account(&store, positional[1])?;
            let uid = uid_arg(positional[2])?;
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
                "hato-cli add <name> <host> <user> [--port N] [--starttls] [--local-test]\n\
                 hato-cli smtp <name> <host> <from-address> [--port N] [--tls] [--display \"Name\"]\n\
                 hato-cli sync [name]\nhato-cli list <name> [--limit N]\n\
                 hato-cli inbox [--limit N]\nhato-cli threads [name] [--limit N]\nhato-cli search <words>\n\
                 hato-cli show <name> <uid> [--offline]\n\
                 hato-cli read|unread|flag|unflag|archive|delete <name> <uid> [--later]\n\
                 hato-cli reply <name> <uid>   (text from standard input)\n\
                 hato-cli send <name> <to> --subject \"Subject\"   (text from standard input)\n\
                 hato-cli accounts"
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
        eprintln!("hato-cli: {e}");
        std::process::exit(1);
    }
}
