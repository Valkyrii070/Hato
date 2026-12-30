//! Runs the built-in test mail servers on their own, for trying the app or
//! `hato-cli` by hand without a real account.
//!
//!   cargo run --example test_server
//!
//! It prints the commands to point `hato-cli` at it. The password is the
//! made-up one the tests use. Everything stays on this computer.

#[path = "../tests/common/mod.rs"]
mod common;

#[tokio::main]
async fn main() {
    let (imap, _state) = common::start().await;
    let (smtp, outbox) = common::start_smtp().await;
    println!("Test servers are running. Password: {}", common::TEST_PASSWORD);
    println!("  hato-cli add test 127.0.0.1 you --local-test --port {imap}");
    println!("  hato-cli smtp test 127.0.0.1 you@example.test --local-test --port {smtp} --display \"You\"");
    println!("IMAP_PORT={imap}");
    println!("SMTP_PORT={smtp}");
    println!("Press Ctrl+C to stop.");
    let mut seen = 0;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let sent = outbox.lock().unwrap().clone();
        for m in &sent[seen..] {
            println!("SENT to {:?}:\n{}", m.recipients, m.data);
        }
        seen = sent.len();
    }
}
