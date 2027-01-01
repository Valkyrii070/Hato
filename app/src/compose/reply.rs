//! Reply addressing shared by the reading pane, inline editor and Compose.
use super::{reply_identity, sender_identities, SenderIdentity};
use crate::{quick_key, QuickKey, Ui};
use adw::prelude::*;
use hato_engine::{Draft, MessageBody, MessageSummary, Outgoing};
use std::rc::Rc;

/// Follow-ups to our own sent mail go to the original recipients. In
/// particular, its Reply-To belongs to us, not to the other participant.
pub(super) fn plan<'a>(
    m: &MessageSummary,
    raw: &[u8],
    sent: bool,
    all: bool,
    ids: &'a [SenderIdentity],
) -> (Outgoing, Option<&'a SenderIdentity>) {
    let recipients = hato_engine::recipients(raw);
    let mine: Vec<_> = ids.iter().filter(|i| i.account.name == m.account).collect();
    let addresses: Vec<_> = mine.iter().map(|i| i.from_addr.clone()).collect();
    if sent {
        let sender = mine
            .into_iter()
            .find(|i| i.from_addr.eq_ignore_ascii_case(&m.from_addr));
        let mut out = Outgoing::reply_to(m, "").in_conversation(raw);
        let mut used = addresses;
        used.push(m.from_addr.clone());
        let mut other = |addr: &String| {
            if addr.is_empty() || used.iter().any(|a| a.eq_ignore_ascii_case(addr)) {
                None
            } else {
                used.push(addr.clone());
                Some(addr.clone())
            }
        };
        out.to = recipients.to.iter().filter_map(&mut other).collect();
        out.cc = recipients.cc.iter().filter_map(other).collect();
        if out.to.is_empty() && !out.cc.is_empty() {
            out.to.push(out.cc.remove(0));
        }
        if !all {
            out.to.truncate(1);
            out.cc.clear();
        }
        return (out, sender);
    }

    let sender = reply_identity(ids, &m.account, &recipients);
    let out = if all {
        let primary = mine
            .iter()
            .find(|i| !i.is_alias)
            .map(|i| i.from_addr.as_str())
            .unwrap_or("");
        Outgoing::reply_all(m, &recipients, primary, "")
            .in_conversation(raw)
            .exclude_addresses(&addresses)
    } else {
        Outgoing::reply_to(m, "").in_conversation(raw)
    };
    (out, sender)
}

#[derive(Clone)]
pub(crate) struct InlineReply {
    pub(crate) key: QuickKey,
    pub(crate) account_id: i64,
    pub(crate) draft: Draft,
}

impl Ui {
    /// Keep the original addressing alongside any typed text, even if the
    /// message is later archived or no longer present when the window closes.
    pub(crate) fn show_reply_target(&self, m: &MessageSummary, body: Option<&MessageBody>) {
        let key = quick_key(m);
        let account = self.store.account(&m.account).ok().flatten();
        let ids = account
            .as_ref()
            .and_then(|a| sender_identities(&self.store, std::slice::from_ref(a)).ok());
        let sent = self.is_sent_folder(&m.account, &m.folder);
        let (out, sender) = plan(
            m,
            body.map_or(&[], |b| b.raw.as_slice()),
            sent,
            false,
            ids.as_deref().unwrap_or_default(),
        );
        let address = out.to.first().map(String::as_str).unwrap_or("");
        let label = if address.is_empty() {
            "Choose a recipient in Compose".to_string()
        } else {
            format!("Reply to {address}")
        };
        let display = if !sent && address == m.from_addr {
            format!("Reply to {}", crate::who(m))
        } else {
            label.clone()
        };
        self.quick_reply
            .set_placeholder_text(Some(&format!("{display}…")));
        self.quick_recipient.set_label(&label);
        self.quick_recipient.set_tooltip_text(Some(address));
        self.quick_reply
            .update_property(&[gtk::accessible::Property::Label(&label)]);
        let next = InlineReply {
            key: key.clone(),
            account_id: account.map_or(0, |a| a.id),
            draft: Draft {
                account: m.account.clone(),
                from_addr: sender
                    .map(|id| id.from_addr.clone())
                    .or_else(|| sent.then(|| m.from_addr.clone())),
                to: out.to.join(", "),
                subject: out.subject,
                in_reply_to: out.in_reply_to,
                references: out.references,
                ..Draft::default()
            },
        };
        let previous = self.quick_message.take();
        if let Some(mut previous) = previous {
            let text = self.quick_reply.text();
            if previous.key == key {
                // Re-rendering after downloading headers is safe while empty.
                // Once typed, never redirect a reply without the user's review.
                self.quick_message.replace(Some(
                    if text.is_empty() || previous.draft.to.is_empty() {
                        next
                    } else {
                        previous
                    },
                ));
                return;
            }
            if !text.trim().is_empty() {
                previous.draft.body = text.to_string();
                self.quick_drafts
                    .borrow_mut()
                    .insert(previous.key.clone(), previous);
            }
        }
        let active = self.quick_drafts.borrow_mut().remove(&key).unwrap_or(next);
        self.quick_reply.set_text(&active.draft.body);
        self.quick_message.replace(Some(active));
    }

    pub(crate) fn unsent_replies(&self) -> Vec<InlineReply> {
        let mut replies: Vec<_> = self.quick_drafts.borrow().values().cloned().collect();
        if let Some(mut active) = self.quick_message.borrow().clone() {
            active.draft.body = self.quick_reply.text().to_string();
            if !active.draft.body.trim().is_empty() {
                replies.push(active);
            }
        }
        replies
    }

    pub(crate) fn confirm_quick_close(self: &Rc<Self>) -> bool {
        if self.db.is_none() || self.unsent_replies().is_empty() {
            return true;
        }
        if self.quick_sending.get() {
            self.toast("Finish signing in or cancel before closing Hato");
            return false;
        }
        let dialog = adw::AlertDialog::builder()
            .heading("Save Unsent Replies?")
            .body("You can continue writing in Drafts. This includes replies on other messages.")
            .default_response("save")
            .close_response("cancel")
            .build();
        dialog.add_response("cancel", "Keep Writing");
        dialog.add_response("discard", "Discard");
        dialog.add_response("save", "Save to Drafts");
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        dialog.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
        let ui = self.clone();
        dialog.connect_response(None, move |_, response| {
            if response == "save" {
                let drafts: Vec<_> = ui
                    .unsent_replies()
                    .into_iter()
                    .map(|r| (r.account_id, r.draft))
                    .collect();
                if let Err(e) = ui.store.save_inline_replies(&drafts, crate::unix_now()) {
                    ui.toast(&format!("Replies not saved. {e}"));
                    return;
                }
            } else if response != "discard" {
                return;
            }
            ui.quick_drafts.borrow_mut().clear();
            ui.quick_reply.set_text("");
            ui.window.close();
        });
        dialog.present(Some(&self.window));
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hato_engine::{SmtpSecurity, Store};

    #[test]
    fn sent_followups_keep_the_sender_and_never_target_our_reply_to_or_blind_copies() {
        let store = Store::open_in_memory().unwrap();
        store.fill_with_demo_mail(1_800_000_000).unwrap();
        let mut original = store.all_inboxes(1).unwrap().remove(0);
        let a = store
            .set_smtp(
                &original.account,
                "127.0.0.1",
                25,
                SmtpSecurity::PlainLocalOnly,
                "me@example.test",
                "Me",
            )
            .unwrap();
        store
            .add_alias(&a.name, "club@example.test", "Club", "")
            .unwrap();
        let ids = sender_identities(&store, &[a]).unwrap();
        original.from_addr = "club@example.test".into();
        let raw = b"From: club@example.test\r\nReply-To: club-replies@example.test\r\nTo: me@example.test, ingrid@example.test, lee@example.test\r\nCc: club@example.test, BOB@example.test, Lee@example.test\r\nBcc: secret@example.test\r\n\r\nHello";
        let (one, sender) = plan(&original, raw, true, false, &ids);
        assert_eq!(one.to, ["ingrid@example.test"]);
        assert!(one.cc.is_empty() && one.bcc.is_empty());
        assert_eq!(sender.unwrap().from_addr, original.from_addr);
        let (all, _) = plan(&original, raw, true, true, &ids);
        assert_eq!(all.to, ["ingrid@example.test", "lee@example.test"]);
        assert_eq!(all.cc, ["BOB@example.test"]);
        assert!(all.bcc.is_empty());
        let (received, _) = plan(&original, raw, false, false, &ids);
        assert_eq!(received.to, ["club-replies@example.test"]);
        assert!(plan(&original, raw, true, false, &[]).1.is_none());
    }
}
