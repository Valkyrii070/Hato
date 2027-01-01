//! Outgoing message dispatch, Undo-Send countdown scheduling, offline Outbox
//! fallback, and inline Quick-Reply sending.

use super::format::{quoted, signature_block};
use super::{open, Start};
use crate::{worker, Ui};
use gtk::prelude::EditableExt;
use hato_engine::{Draft, MessageSummary, Outgoing};
use std::rc::Rc;

fn undo_send_title(out: &Outgoing) -> String {
    let total = out.to.len() + out.cc.len() + out.bcc.len();
    if total == 1 {
        if let Some(rcpt) = out.to.first().or(out.cc.first()).or(out.bcc.first()) {
            let trimmed = rcpt.trim();
            if !trimmed.is_empty() && trimmed.chars().count() <= 40 {
                return format!("Sending to {trimmed}…");
            }
        }
    }
    "Sending message…".into()
}

/// Persist delivery and its attachments before the editor can be closed.
/// Opening, sending, rescheduling and undoing all use the same queue row.
pub(super) fn submit(
    ui: &Rc<Ui>,
    account: hato_engine::Account,
    password: String,
    out: &Outgoing,
    draft: &Draft,
    editing: Option<i64>,
) -> hato_engine::Result<()> {
    super::check_sender(&ui.store, &account, out)?;
    let delay = ui.settings.borrow().undo_send_seconds;
    let id = ui.store.queue_composed(draft, out, editing, crate::unix_now(), None, delay > 0)?;
    if delay == 0 {
        dispatch(ui, account, password, id);
        return Ok(());
    }

    let toast = adw::Toast::builder()
        .title(undo_send_title(out))
        .button_label("Undo")
        .timeout(delay)
        .build();
    ui.pending_sends.borrow_mut().insert(id);
    {
        let ui = ui.clone();
        toast.connect_button_clicked(move |_| {
            if !ui.pending_sends.borrow_mut().remove(&id) {
                return;
            }
            match ui.store.undo_send(id, crate::unix_now()) {
                Ok((draft, files)) => open(&ui, Start::Draft(draft, files)),
                Err(e) => ui.toast(&format!("Delivery paused in Outbox. Could not restore draft: {e}")),
            }
            ui.rebuild_nav();
            ui.refresh();
        });
    }
    {
        let ui = ui.clone();
        toast.connect_dismissed(move |_| {
            if ui.pending_sends.borrow_mut().remove(&id) {
                match ui.store.finish_send_delay(id) {
                    Ok(()) => dispatch(&ui, account.clone(), password.clone(), id),
                    Err(e) => ui.toast(&format!("Check the Outbox before retrying: {e}")),
                }
            }
        });
    }
    ui.add_toast(toast);
    Ok(())
}

fn dispatch(ui: &Rc<Ui>, account: hato_engine::Account, password: String, id: i64) {
    let Some(db) = ui.db.clone() else { return };
    let ui = ui.clone();
    let acct = account.clone();
    let secret = password.clone();
    worker::run(
        db,
        move |store, rt| {
            rt.block_on(hato_engine::flush_outbox_item(store, &acct, &secret, id))
                .map_err(|e| crate::plain(&e))
        },
        move |result| {
            match result {
                Ok(Ok(report)) if report.sent > 0 => {
                    ui.save_verified_secret(&account, &password);
                    ui.toast(if report.copy_failed > 0 {
                        "Message sent, but no copy could be saved in Sent"
                    } else {
                        "Message sent"
                    });
                }
                Ok(Ok(report)) if report.sign_in_failed => {
                    ui.mark_sign_in_rejected(&account);
                    ui.toast("Sign in again to send the message in your Outbox");
                }
                Ok(Ok(report)) if report.refused > 0 => {
                    ui.toast("Check delivery in the Outbox and Sent before retrying");
                }
                Ok(Ok(report)) if report.waiting > 0 => {
                    ui.toast("Check the Outbox for delivery status");
                }
                Ok(Ok(_)) => {} // Another sync already handled it.
                Ok(Err(e)) | Err(e) => ui.toast(&format!("Check the Outbox before retrying: {e}")),
            }
            ui.rebuild_nav();
            ui.refresh();
        },
    );
}

/// The inline editor retains ownership of its text until the Outbox commit.
pub fn send_quick_reply(ui: &Rc<Ui>, original: &MessageSummary, reply_text: &str) {
    if ui.db.is_none() {
        ui.toast("Sample mail cannot be sent");
        return;
    }
    if ui.quick_sending.get() {
        return;
    }
    let Some(account) = ui.store.account(&original.account).ok().flatten() else {
        ui.toast("Account not found");
        return;
    };
    if account.smtp.is_none() {
        ui.toast("Sending is not set up for this account yet");
        return;
    }
    let Some(body) = ui.body_of(original) else {
        ui.toast("Download the original message first so Hato can check both addresses");
        return;
    };
    let identities = match super::sender_identities(&ui.store, std::slice::from_ref(&account)) {
        Ok(ids) => ids,
        Err(e) => {
            ui.toast(&format!("Could not check sender aliases: {e}"));
            return;
        }
    };
    let sent = ui.is_sent_folder(&original.account, &original.folder);
    let (mut out, sender) = super::reply::plan(original, &body.raw, sent, false, &identities);
    let Some(sender) = sender else {
        ui.toast("Open the full reply to choose a sender");
        return;
    };
    if !ui.quick_message.borrow().as_ref().is_some_and(|reply| {
        reply.account_id == account.id && reply.key == crate::quick_key(original)
            && reply.draft.to == out.to.join(", ")
            && reply.draft.from_addr.as_deref() == Some(sender.from_addr.as_str())
    }) {
        ui.toast("Reply addresses changed. Open the full reply to review them");
        return;
    }
    let sig = signature_block(ui, &account.name);
    let quote = quoted(original, &body.text);
    out.body = format!("{reply_text}{sig}{quote}");
    sender.apply_to(&mut out);
    if out.to.first().is_none_or(|addr| addr.trim().is_empty()) {
        ui.toast("Could not determine a reply address");
        return;
    }
    let draft = Draft {
        account: account.name.clone(),
        from_addr: out.from_addr.clone(),
        ..Draft::default()
    };
    let key = crate::quick_key(original);
    let text = ui.quick_reply.text();
    let owned = ui.clone();
    ui.quick_sending.set(true);
    ui.credential(&account.clone(), true, None, move |secret| {
        owned.quick_sending.set(false);
        let Some(password) = secret else { return };
        // The user may have navigated away or edited while GOA looked up credentials.
        if owned.quick_reply.text() != text || owned.current.borrow().as_ref().map(crate::quick_key).as_ref() != Some(&key) {
            owned.toast("Reply changed. Review it before sending");
            return;
        }
        match submit(&owned, account, password, &out, &draft, None) {
            Ok(()) => owned.quick_reply.set_text(""),
            Err(e) => owned.toast(&format!("Reply could not be queued: {e}")),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::undo_send_title;
    use hato_engine::Outgoing;

    #[test]
    fn undo_send_title_formats_single_and_multiple_recipients() {
        let one = Outgoing {
            to: vec!["alice@example.com".into()],
            cc: vec![],
            bcc: vec![],
            subject: String::new(),
            body: String::new(),
            html: None,
            in_reply_to: None,
            references: vec![],
            attachments: vec![],
            ..Outgoing::default()
        };
        assert_eq!(undo_send_title(&one), "Sending to alice@example.com…");

        let mut two = one.clone();
        two.cc = vec!["bob@example.com".into()];
        assert_eq!(undo_send_title(&two), "Sending message…");
    }
}
