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
        // HATO_TEST_BIG=1 puts 1200 older messages first, to try a large inbox.
        if std::env::var_os("HATO_TEST_BIG").is_some() {
            for m in s.inbox().iter_mut() {
                m.uid += 1200;
            }
            s.next_uid += 1200;
            let old: Vec<common::Msg> = (1..=1200u32)
                .map(|n| common::message(n, "\\Seen", "Old List <list@example.test>", &format!("Digest {n}"), "Tue, 01 Dec 2026 08:00:00 +0000", "An older message."))
                .collect();
            s.inbox().splice(0..0, old);
        }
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
        // Too large to be downloaded during sync: fetched when opened.
        let big = format!("From: Mateo Rivera <mateo@example.test>\r\nTo: you@example.test\r\nSubject: The full build log\r\nDate: Mon, 21 Dec 2026 15:00:00 +0000\r\nMessage-ID: <log1@example.test>\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHere is the whole log.\r\n{}", "step ok\r\n".repeat(70_000));
        push(&mut s, common::Msg { uid: 0, flags: vec![], raw: big.into_bytes() });
        s.next_uid = uid;
        // Your own earlier mail, so Sent, conversations and address
        // suggestions have something to show.
        let mut mine = common::reply(uid, "\\Seen", "You <you@example.test>", "Re: Cabin weekend, final plan", "Fri, 18 Dec 2026 20:00:00 +0000", "Count me in. I will bring the firewood too.", &[3]);
        mine.raw = String::from_utf8(mine.raw).unwrap().replace("To: You <you@example.test>", "To: ingrid@example.test, sam@example.test").into_bytes();
        s.folder_mut("Sent Messages").messages.push(mine);
        let mut lunch = common::message(uid + 1, "\\Seen", "You <you@example.test>", "Thursday works", "Tue, 15 Dec 2026 09:00:00 +0000", "Noon at the usual place?");
        lunch.raw = String::from_utf8(lunch.raw).unwrap().replace("To: You <you@example.test>", "To: jonas@example.test").into_bytes();
        s.folder_mut("Sent Messages").messages.push(lunch);
        // A draft started on a phone, with a file attached.
        let phone = "From: You <you@example.test>\r\nTo: ingrid@example.test\r\nSubject: Packing list\r\nDate: Tue, 22 Dec 2026 07:30:00 +0000\r\nMessage-ID: <phone-draft-1@example.test>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"d1\"\r\n\r\n--d1\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nStarted on my phone: boots, torch,\r\n--d1\r\nContent-Type: text/plain; name=\"list.txt\"\r\nContent-Disposition: attachment; filename=\"list.txt\"\r\n\r\nBoots\r\n--d1--\r\n";
        s.folder_mut("Drafts").messages.push(common::Msg { uid: uid + 2, flags: vec!["\\Draft".into(), "\\Seen".into()], raw: phone.as_bytes().to_vec() });
        s.next_uid = uid + 3;
    }
    let (smtp, outbox) = common::start_smtp().await;
    println!("Test servers are running. Password: {}", common::TEST_PASSWORD);
    println!("  hato-cli add test 127.0.0.1 you --local-test --port {imap}");
    println!("  hato-cli smtp test 127.0.0.1 you@example.test --local-test --port {smtp} --display \"You\"");
    println!("IMAP_PORT={imap}");
    println!("SMTP_PORT={smtp}");
    println!("Press Ctrl+C to stop.");
    println!("To have a new message arrive while you watch, create the file /tmp/hato-test-deliver");
    let mut seen = 0;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        if std::fs::remove_file("/tmp/hato-test-deliver").is_ok() {
            let mut s = state.lock().unwrap();
            let uid = s.next_uid;
            s.next_uid += 1;
            let m = common::message(uid, "", "Kim Larsen <kim@example.test>", "Arrived just now", "Tue, 22 Dec 2026 09:00:00 +0000", "This came in while Hato was open.");
            s.inbox().push(m);
            println!("DELIVERED a new message");
        }
        let sent = outbox.lock().unwrap().clone();
        for m in &sent[seen..] {
            println!("SENT to {:?}:\n{}", m.recipients, m.data);
        }
        seen = sent.len();
    }
}
