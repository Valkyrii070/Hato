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
    let (imap, state) = common::start().await;
    {
        // Extra mail for trying the app: a conversation, a formatted
        // message with a remote picture, and one with a file attached.
        let mut s = state.lock().unwrap();
        let mut uid = s.next_uid;
        let mut push = |s: &mut common::Server, mut m: common::Msg| {
            m.uid = uid;
            uid += 1;
            s.inbox().push(m);
        };
        push(&mut s, common::reply(0, "", "Sam Okafor <sam@example.test>", "Re: Cabin weekend, final plan", "Sat, 19 Dec 2026 08:10:00 +0000", "I can bring the firewood.", &[3]));
        push(&mut s, common::reply(0, "", "Ingrid Solheim <ingrid@example.test>", "Re: Cabin weekend, final plan", "Sat, 19 Dec 2026 09:30:00 +0000", "Perfect. See you both Friday.", &[3]));
        let html = "From: Harbour Cycling <news@harbour.example>\r\nTo: you@example.test\r\nSubject: Winter rides are open\r\nDate: Sun, 20 Dec 2026 10:00:00 +0000\r\nMessage-ID: <news1@harbour.example>\r\nMIME-Version: 1.0\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<html><body style=\"font-family:sans-serif\"><h1 style=\"color:#1a5fb4\">Winter rides are open</h1><p>Three new <b>Sunday routes</b> start in January.</p><img src=\"https://harbour.example/track.png\" width=\"1\" height=\"1\"><p><a href=\"https://harbour.example/rides?id=42\">See the routes</a></p><script>document.body.innerHTML='SCRIPT RAN'</script></body></html>\r\n";
        push(&mut s, common::Msg { uid: 0, flags: vec![], raw: html.as_bytes().to_vec() });
        let file = "From: Jonas Weber <jonas@example.test>\r\nTo: you@example.test, kim@example.test\r\nCc: sam@example.test\r\nSubject: Lunch menu\r\nDate: Mon, 21 Dec 2026 12:00:00 +0000\r\nMessage-ID: <menu1@example.test>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n--b1\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nThe menu is attached.\r\n--b1\r\nContent-Type: text/plain; name=\"menu.txt\"\r\nContent-Disposition: attachment; filename=\"menu.txt\"\r\n\r\nSoup\r\nBread\r\n--b1--\r\n";
        push(&mut s, common::Msg { uid: 0, flags: vec![], raw: file.as_bytes().to_vec() });
        s.next_uid = uid;
    }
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
