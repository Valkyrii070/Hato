//! Outgoing message dispatch, Undo-Send countdown scheduling, offline Outbox
//! fallback, and inline Quick-Reply sending.

use super::format::{quoted, signature_block};
use super::{open, Start};
use crate::{worker, Ui};
use gtk::glib;
use hato_engine::{send_message, Draft, MessageSummary, OutboxItem, Outgoing};
use std::cell::{Cell, RefCell};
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

pub(super) fn finish_sent(
    ui: &Rc<Ui>,
    acct: &hato_engine::Account,
    password: &str,
    saved: bool,
    as_draft: &Draft,
    draft_id: i64,
    outbox_id: i64,
) {
    ui.save_verified_secret(acct, password);
    if outbox_id != 0 {
        let _ = ui.store.remove_outgoing(outbox_id);
    }
    // Sent: its draft copies go from the server too, including an original from another device.
    let mut id = draft_id;
    if id == 0 && as_draft.origin_id.is_some() {
        id = ui.store.save_draft(as_draft, 0).unwrap_or(0);
    }
    if id != 0 {
        let _ = ui.store.draft_sent(id);
    }
    ui.toast(if saved {
        "Message sent"
    } else {
        "Message sent, but no copy could be saved in Sent"
    });
    ui.rebuild_nav();
    ui.refresh();
}

pub(super) fn queue_offline_outbox(
    ui: &Rc<Ui>,
    acct_name: &str,
    waiting: &Outgoing,
    as_draft: &Draft,
    draft_id: i64,
    outbox_id: i64,
) -> hato_engine::Result<()> {
    let unix = glib::DateTime::now_local().map(|t| t.to_unix()).unwrap_or(0);
    if outbox_id != 0 {
        ui.store.replace_outgoing(outbox_id, acct_name, waiting, unix)?;
    } else {
        ui.store.queue_outgoing(acct_name, waiting, unix)?;
    }
    let mut id = draft_id;
    if id == 0 && as_draft.origin_id.is_some() {
        id = ui.store.save_draft(as_draft, 0).unwrap_or(0);
    }
    if id != 0 {
        let _ = ui.store.draft_sent(id);
    }
    Ok(())
}

pub(super) fn queue_scheduled_outbox(
    ui: &Rc<Ui>,
    acct_name: &str,
    out: &Outgoing,
    as_draft: &Draft,
    draft_id: i64,
    outbox_id: i64,
    send_at: i64,
) -> hato_engine::Result<()> {
    let unix = glib::DateTime::now_local().map(|t| t.to_unix()).unwrap_or(0);
    ui.store.queue_outgoing_at(acct_name, out, unix, Some(send_at))?;
    if outbox_id != 0 {
        let _ = ui.store.remove_outgoing(outbox_id);
    }
    let mut id = draft_id;
    if id == 0 && as_draft.origin_id.is_some() {
        id = ui.store.save_draft(as_draft, 0).unwrap_or(0);
    }
    if id != 0 {
        let _ = ui.store.draft_sent(id);
    }
    Ok(())
}

fn reopen_message(ui: &Rc<Ui>, outbox_id: i64, acct_name: &str, out: Outgoing, as_draft: Draft) {
    if outbox_id != 0 {
        let unix = glib::DateTime::now_local().map(|t| t.to_unix()).unwrap_or(0);
        open(
            ui,
            Start::Outbox(OutboxItem {
                id: outbox_id,
                account: acct_name.to_string(),
                message: out,
                created: unix,
                send_at: None,
                error: None,
            }),
        );
    } else {
        open(ui, Start::Draft(as_draft, out.attachments));
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn schedule_delayed_send(
    ui: Rc<Ui>,
    acct: hato_engine::Account,
    password: String,
    out: Outgoing,
    as_draft: Draft,
    draft_id: i64,
    outbox_id: i64,
    delay: u32,
) {
    let settled = Rc::new(Cell::new(false));
    let payload = Rc::new(RefCell::new(Some((acct, password, out, as_draft))));

    // If Hato closes while the Undo window is still open, save to Outbox so nothing is lost.
    let send_token = {
        let settled = settled.clone();
        let payload = payload.clone();
        let ui_shutdown = ui.clone();
        ui.register_pending_send(Rc::new(move || {
            if !settled.replace(true) {
                if let Some((acct, _, out, as_draft)) = payload.borrow_mut().take() {
                    let _ = queue_offline_outbox(&ui_shutdown, &acct.name, &out, &as_draft, draft_id, outbox_id);
                }
            }
        }))
    };

    let title = payload
        .borrow()
        .as_ref()
        .map(|(_, _, out, _)| undo_send_title(out))
        .unwrap_or_else(|| "Sending message…".into());
    let toast = adw::Toast::builder()
        .title(&title)
        .button_label("Undo")
        .timeout(delay)
        .build();
    {
        let settled = settled.clone();
        let payload = payload.clone();
        let ui = ui.clone();
        toast.connect_button_clicked(move |_| {
            if !settled.replace(true) {
                ui.unregister_pending_send(send_token);
                if let Some((acct, _, out, as_draft)) = payload.borrow_mut().take() {
                    reopen_message(&ui, outbox_id, &acct.name, out, as_draft);
                }
            }
        });
    }
    {
        let settled = settled.clone();
        let payload = payload.clone();
        let ui = ui.clone();
        toast.connect_dismissed(move |_| {
            if !settled.replace(true) {
                ui.unregister_pending_send(send_token);
                if let Some((acct, password, out, as_draft)) = payload.borrow_mut().take() {
                    dispatch_send_background(ui.clone(), acct, password, out, as_draft, draft_id, outbox_id);
                }
            }
        });
    }
    ui.add_toast(toast);
}

pub(super) fn dispatch_send_background(
    ui: Rc<Ui>,
    acct: hato_engine::Account,
    password: String,
    out: Outgoing,
    as_draft: Draft,
    draft_id: i64,
    outbox_id: i64,
) {
    let acct_for_thread = acct.clone();
    let password_for_thread = password.clone();
    let out_for_thread = out.clone();
    worker::run_plain(
        move |rt| {
            rt.block_on(send_message(&acct_for_thread, &password_for_thread, &out_for_thread))
                .map(|r| r.saved_copy.is_ok())
                .map_err(|e| {
                    (
                        matches!(e, hato_engine::Error::Connect(_)),
                        matches!(e, hato_engine::Error::SignIn(_)),
                        crate::plain(&e),
                    )
                })
        },
        move |result| match result {
            Ok(Ok(saved)) => finish_sent(&ui, &acct, &password, saved, &as_draft, draft_id, outbox_id),
            Ok(Err((true, _, _))) => match queue_offline_outbox(&ui, &acct.name, &out, &as_draft, draft_id, outbox_id) {
                Ok(()) => {
                    ui.toast("No connection. The message is in the Outbox and will be sent when you are back online");
                    ui.rebuild_nav();
                    ui.refresh();
                }
                Err(e) => {
                    ui.toast(&e.to_string());
                    reopen_message(&ui, outbox_id, &acct.name, out, as_draft);
                }
            },
            Ok(Err((false, sign_in, why))) => {
                if sign_in {
                    ui.mark_sign_in_rejected(&acct);
                }
                ui.toast(&why);
                reopen_message(&ui, outbox_id, &acct.name, out, as_draft);
            }
            Err(why) => {
                ui.toast(&why);
                reopen_message(&ui, outbox_id, &acct.name, out, as_draft);
            }
        },
    );
}

/// Sends a quick inline reply from the reading pane's bottom bar, honouring the
/// user's signature and Undo Send delay. Returns `true` when accepted for sending.
pub fn send_quick_reply(ui: &Rc<Ui>, original: &MessageSummary, reply_text: &str) -> bool {
    if ui.db.is_none() {
        ui.toast("Sample mail cannot be sent");
        return false;
    }
    let Some(account) = ui.store.account(&original.account).ok().flatten() else {
        ui.toast("Account not found");
        return false;
    };
    if account.smtp.is_none() {
        ui.toast("Sending is not set up for this account yet");
        return false;
    }
    let body = ui.body_of(original);
    let sig = signature_block(ui, &account.name);
    let quote = quoted(original, body.as_ref().map(|b| b.text.as_str()).unwrap_or(""));
    let full_body = format!("{reply_text}{sig}{quote}");
    let out = Outgoing::reply_to(original, &full_body);
    let out = match &body {
        Some(b) => out.in_conversation(&b.raw),
        None => out,
    };
    if out.to.is_empty() {
        ui.toast("Could not determine a reply address");
        return false;
    }
    let as_draft = Draft {
        id: 0,
        account: account.name.clone(),
        to: out.to.join(", "),
        cc: out.cc.join(", "),
        bcc: out.bcc.join(", "),
        remote_id: None,
        origin_id: None,
        subject: out.subject.clone(),
        body: out.body.clone(),
        html: None,
        in_reply_to: out.in_reply_to.clone(),
        references: out.references.clone(),
        updated: 0,
    };
    let ui2 = ui.clone();
    let acct = account.clone();
    ui.credential(&account, true, None, move |secret| {
        let Some(password) = secret else { return };
        let delay = ui2.settings.borrow().undo_send_seconds;
        if delay > 0 {
            schedule_delayed_send(ui2, acct, password, out, as_draft, 0, 0, delay);
        } else {
            dispatch_send_background(ui2, acct, password, out, as_draft, 0, 0);
        }
    });
    true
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
