//! Built-in sample mail populated when running Hato in `--demo` mode.

use super::{Security, Store};
use crate::error::Result;

impl Store {
    /// Fills an empty store with two made-up accounts and a few messages,
    /// dated so the newest arrived a few minutes before `now` (Unix time).
    pub fn fill_with_demo_mail(&self, now: i64) -> Result<()> {
        if !self.accounts()?.is_empty() {
            return Ok(());
        }
        let day = 86_400;
        let base = now - 10 * 3600 - 20 * 60;
        let icloud = self.add_account("iCloud", "imap.example.test", 993, "you@example.test", Security::Tls)?;
        let gmail = self.add_account("Gmail", "imap.example.test", 993, "you@example.test", Security::Tls)?;
        let a = self.mailbox_id(icloud.id, "INBOX")?;
        let b = self.mailbox_id(gmail.id, "INBOX")?;
        #[allow(clippy::type_complexity)]
        let mail: [(i64, u32, &str, &str, &str, i64, bool, bool, Option<&str>, &str); 8] = [
            (a, 1, "Cabin weekend, final plan", "Ingrid Solheim", "ingrid@example.test", base + 9 * 3600 + 42 * 60, false, true, None,
             "Hi all,\n\nThe cabin is booked from Friday to Sunday. Check-in is at 4, and the host leaves the key in the lockbox by the side door.\n\nMateo is bringing the food for Saturday. Priya, could you bring the board games? If you can bring firewood, that would be great.\n\nSee you Friday,\nIngrid"),
            (a, 2, "Re: Cabin weekend, final plan", "Priya Nair", "priya@example.test", base + 10 * 3600 + 5 * 60, false, false, Some("m1@example.test"),
             "I can bring the board games, and I have room for one more in the car if anyone needs a ride."),
            (a, 3, "Re: Build fails on the new runner", "Mateo Rivera", "mateo@example.test", base + 8 * 3600 + 15 * 60, false, false, None,
             "Found it. The cache key was stale, so the runner kept restoring last week's dependencies. I have pushed a fix; could you re-run the pipeline when you get a moment?"),
            (b, 1, "Your hold is ready for pickup", "City Library", "library@example.test", base + 7 * 3600, true, false, None,
             "The book you asked for is waiting at the front desk. We will keep it for you until next Friday."),
            (a, 4, "Lunch next week?", "Jonas Weber", "jonas@example.test", base - 4 * day + 16 * 3600, true, false, None,
             "Hi,\n\nI am in town Wednesday through Friday. I sent an invite for lunch on Wednesday, but any of those days work for me if another is better.\n\nJonas"),
            (b, 2, "Minutes from Tuesday", "Harbour Cycling Club", "club@example.test", base - 3 * day + 19 * 3600, true, false, None,
             "Thanks to everyone who came. The spring ride calendar is attached, and we still need two volunteers for the March repair day."),
            (b, 3, "Receipt for your order", "Corner Bookshop", "orders@example.test", base - 5 * day + 11 * 3600, true, false, None,
             "Thank you for your order. It will be ready to collect from Thursday."),
            (a, 5, "Photos from the hike", "Priya Nair", "priya@example.test", base - 6 * day + 20 * 3600, true, true, None,
             "Finally sorted through them. The one from the ridge came out better than I expected."),
        ];
        for (mailbox, uid, subject, name, addr, date, seen, flagged, reply_to, body) in mail {
            let id = format!("m{uid}@{}", if mailbox == a { "example.test" } else { "example.org" });
            let thread = reply_to.map(|s| s.to_string()).unwrap_or_else(|| id.clone());
            self.insert_message(mailbox, uid, subject, name, addr, date, seen, flagged, body.len() as u32, Some(&id), &thread, "you@example.test")?;
            if mailbox == a && uid == 4 {
                let raw = format!(
                    "From: {name} <{addr}>\r\n\
                     To: you@example.test\r\n\
                     Subject: {subject}\r\n\
                     Message-ID: <{id}>\r\n\
                     MIME-Version: 1.0\r\n\
                     Content-Type: multipart/mixed; boundary=\"hato-demo-cal\"\r\n\r\n\
                     --hato-demo-cal\r\n\
                     Content-Type: text/plain; charset=utf-8\r\n\r\n\
                     {body}\r\n\
                     --hato-demo-cal\r\n\
                     Content-Type: text/calendar; charset=utf-8; method=REQUEST; name=\"invite.ics\"\r\n\
                     Content-Disposition: attachment; filename=\"invite.ics\"\r\n\r\n\
                     BEGIN:VCALENDAR\r\n\
                     VERSION:2.0\r\n\
                     PRODID:-//Hato//Demo//EN\r\n\
                     METHOD:REQUEST\r\n\
                     BEGIN:VEVENT\r\n\
                     UID:lunch-jonas@example.test\r\n\
                     DTSTART:20261223T123000\r\n\
                     DTEND:20261223T133000\r\n\
                     SUMMARY:Lunch with Jonas\r\n\
                     LOCATION:Café Nord\r\n\
                     ORGANIZER;CN=\"Jonas Weber\":mailto:jonas@example.test\r\n\
                     END:VEVENT\r\n\
                     END:VCALENDAR\r\n\
                     --hato-demo-cal--\r\n"
                );
                self.save_body(mailbox, uid, body, None, raw.as_bytes())?;
            } else if mailbox == b && uid == 2 {
                let raw = format!(
                    "From: {name} <{addr}>\r\n\
                     To: you@example.test\r\n\
                     Subject: {subject}\r\n\
                     Message-ID: <{id}>\r\n\
                     List-Unsubscribe: <https://harbourcycling.example.test/unsubscribe>, <mailto:unsubscribe@harbourcycling.example.test?subject=unsubscribe>\r\n\
                     List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
                     Content-Type: text/plain; charset=utf-8\r\n\r\n\
                     {body}\r\n"
                );
                self.save_body(mailbox, uid, body, None, raw.as_bytes())?;
            } else {
                self.save_body(mailbox, uid, body, None, body.as_bytes())?;
            }
            self.mark_synced(mailbox, base + 10 * 3600)?;
        }
        self.add_vip("ingrid@example.test", "Ingrid Solheim")?;
        Ok(())
    }
}
