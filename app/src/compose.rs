//! The window for writing a new message, a reply or a forward.

use crate::{human_size, worker, Ui, View};
use adw::prelude::*;
use gtk::{gio, glib};
use hato_engine::{send_message, Attachment, Draft, MessageSummary, Outgoing};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Attachments above this total are refused: most mail servers refuse them too.
const MAX_ATTACHED_BYTES: usize = 25 * 1024 * 1024;

/// How a compose window starts out.
pub enum Start {
    New,
    Reply(MessageSummary),
    ReplyAll(MessageSummary),
    Forward(MessageSummary),
    Draft(Draft),
}

fn sent_line(m: &MessageSummary) -> String {
    glib::DateTime::from_unix_local(m.date)
        .and_then(|t| t.format("%b %-e, %Y at %H:%M"))
        .map(|s| s.to_string())
        .unwrap_or_default()
}

fn quoted(original: &MessageSummary, text: &str) -> String {
    let who = if original.from_name.is_empty() { &original.from_addr } else { &original.from_name };
    let mut out = format!("\n\nOn {}, {who} wrote:\n", sent_line(original));
    for line in text.trim_end().lines() {
        out.push_str("> ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn forwarded(original: &MessageSummary, text: &str) -> String {
    let from = if original.from_name.is_empty() {
        original.from_addr.clone()
    } else {
        format!("{} <{}>", original.from_name, original.from_addr)
    };
    format!(
        "\n\n---------- Forwarded message ----------\nFrom: {from}\nDate: {}\nSubject: {}\n\n{}\n",
        sent_line(original),
        original.subject,
        text.trim_end()
    )
}

pub fn open(ui: &Rc<Ui>, start: Start) {
    let accounts = ui.store.accounts().unwrap_or_default();
    if accounts.is_empty() {
        ui.toast("Add an account before writing mail");
        return;
    }

    let names: Vec<String> = accounts
        .iter()
        .map(|a| match &a.smtp {
            Some(s) if !s.from_addr.is_empty() => format!("{}  ({})", a.name, s.from_addr),
            _ => a.name.clone(),
        })
        .collect();
    let from = adw::ComboRow::builder()
        .title("From")
        .model(&gtk::StringList::new(&names.iter().map(|s| s.as_str()).collect::<Vec<_>>()))
        .build();
    let to = adw::EntryRow::builder().title("To").build();
    let cc = adw::EntryRow::builder().title("Cc").build();
    let subject = adw::EntryRow::builder().title("Subject").build();
    let fields = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    fields.append(&from);
    fields.append(&to);
    fields.append(&cc);
    fields.append(&subject);

    let text = gtk::TextView::builder()
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(14)
        .bottom_margin(14)
        .left_margin(16)
        .right_margin(16)
        .vexpand(true)
        .css_classes(["hato-compose-text"])
        .build();
    text.update_property(&[gtk::accessible::Property::Label("Message")]);
    let text_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&text)
        .css_classes(["hato-compose-card"])
        .build();

    // ----- how it starts -----
    let pick_account = |name: &str| {
        if let Some(i) = accounts.iter().position(|a| a.name == name) {
            from.set_selected(i as u32);
        }
    };
    let my_address = |name: &str| -> String {
        accounts
            .iter()
            .find(|a| a.name == name)
            .and_then(|a| a.smtp.as_ref().map(|s| s.from_addr.clone()))
            .unwrap_or_default()
    };
    let attached: Rc<RefCell<Vec<Attachment>>> = Rc::new(RefCell::new(Vec::new()));
    let draft_id = Rc::new(Cell::new(0i64));
    let mut in_reply_to = None;
    let mut cursor_at_top = false;
    let title = match &start {
        Start::New => {
            if let View::Account(name) = &*ui.view.borrow() {
                pick_account(name);
            }
            "New Message"
        }
        Start::Reply(m) | Start::ReplyAll(m) => {
            let body = ui.body_of(m);
            let quote = quoted(m, body.as_ref().map(|b| b.text.as_str()).unwrap_or(""));
            let out = if matches!(start, Start::ReplyAll(_)) {
                let sent_to = body.as_ref().map(|b| hato_engine::recipients(&b.raw)).unwrap_or_default();
                Outgoing::reply_all(m, &sent_to, &my_address(&m.account), "")
            } else {
                Outgoing::reply_to(m, "")
            };
            to.set_text(&out.to.join(", "));
            cc.set_text(&out.cc.join(", "));
            subject.set_text(&out.subject);
            in_reply_to = out.in_reply_to;
            pick_account(&m.account);
            text.buffer().set_text(&quote);
            cursor_at_top = true;
            "Reply"
        }
        Start::Forward(m) => {
            let body = ui.body_of(m);
            subject.set_text(&Outgoing::forward(m, "").subject);
            pick_account(&m.account);
            text.buffer()
                .set_text(&forwarded(m, body.as_ref().map(|b| b.text.as_str()).unwrap_or("")));
            cursor_at_top = true;
            // The original's files go along with it.
            if let Some(b) = &body {
                for info in hato_engine::attachments(&b.raw) {
                    if let Some(data) = hato_engine::attachment_data(&b.raw, info.index) {
                        attached.borrow_mut().push(Attachment { name: info.name, mime: info.mime, data });
                    }
                }
            }
            "Forward"
        }
        Start::Draft(d) => {
            draft_id.set(d.id);
            pick_account(&d.account);
            to.set_text(&d.to);
            cc.set_text(&d.cc);
            subject.set_text(&d.subject);
            text.buffer().set_text(&d.body);
            in_reply_to = d.in_reply_to.clone();
            "Draft"
        }
    };
    if cursor_at_top {
        let start_iter = text.buffer().start_iter();
        text.buffer().place_cursor(&start_iter);
    }

    // ----- attachments -----
    let chips = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .max_children_per_line(6)
        .column_spacing(6)
        .row_spacing(6)
        .visible(false)
        .build();
    let rebuild_chips: Rc<dyn Fn()> = {
        let chips = chips.clone();
        let attached = attached.clone();
        let again: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
        let again2 = again.clone();
        let f: Rc<dyn Fn()> = Rc::new(move || {
            chips.remove_all();
            for (i, a) in attached.borrow().iter().enumerate() {
                let chip = gtk::Box::builder()
                    .orientation(gtk::Orientation::Horizontal)
                    .spacing(6)
                    .css_classes(["hato-chip"])
                    .build();
                chip.append(&gtk::Image::from_icon_name("mail-attachment-symbolic"));
                chip.append(&gtk::Label::new(Some(&format!("{}  ·  {}", a.name, human_size(a.data.len())))));
                let remove = gtk::Button::builder()
                    .icon_name("window-close-symbolic")
                    .tooltip_text(format!("Remove {}", a.name))
                    .css_classes(["flat", "circular"])
                    .build();
                let attached = attached.clone();
                let again = again2.clone();
                remove.connect_clicked(move |_| {
                    if i < attached.borrow().len() {
                        attached.borrow_mut().remove(i);
                    }
                    // Rebuild once this click has been handled.
                    let again = again.clone();
                    glib::idle_add_local_once(move || {
                        if let Some(f) = again.borrow().as_ref() {
                            f();
                        }
                    });
                });
                chip.append(&remove);
                chips.insert(&chip, -1);
            }
            chips.set_visible(!attached.borrow().is_empty());
        });
        *again.borrow_mut() = Some(f.clone());
        f
    };
    rebuild_chips();

    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_start(12)
        .margin_end(12)
        .margin_bottom(12)
        .build();
    body.append(&fields);
    body.append(&chips);
    body.append(&text_scroll);
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&body));

    let cancel = gtk::Button::with_label("Cancel");
    let send = gtk::Button::builder().label("Send").css_classes(["suggested-action", "pill"]).build();
    let attach = gtk::Button::builder()
        .icon_name("mail-attachment-symbolic")
        .tooltip_text("Attach Files")
        .build();
    let header = adw::HeaderBar::builder()
        .show_end_title_buttons(false)
        .show_start_title_buttons(false)
        .title_widget(&adw::WindowTitle::new(title, ""))
        .build();
    header.pack_start(&cancel);
    header.pack_end(&send);
    header.pack_end(&attach);
    let view = adw::ToolbarView::builder().content(&toasts).build();
    view.add_top_bar(&header);

    let window = adw::Window::builder()
        .transient_for(&ui.window)
        .title(title)
        .default_width(640)
        .default_height(620)
        .width_request(360)
        .height_request(420)
        .content(&view)
        .build();
    window.add_css_class("hato");

    // What the window holds now, as a draft.
    let snapshot: Rc<dyn Fn() -> Draft> = {
        let (from, to, cc, subject, text) = (from.clone(), to.clone(), cc.clone(), subject.clone(), text.clone());
        let accounts = accounts.clone();
        let draft_id = draft_id.clone();
        let in_reply_to = in_reply_to.clone();
        Rc::new(move || {
            let b = text.buffer();
            Draft {
                id: draft_id.get(),
                account: accounts.get(from.selected() as usize).map(|a| a.name.clone()).unwrap_or_default(),
                to: to.text().to_string(),
                cc: cc.text().to_string(),
                subject: subject.text().to_string(),
                body: b.text(&b.start_iter(), &b.end_iter(), false).to_string(),
                in_reply_to: in_reply_to.clone(),
                updated: 0,
            }
        })
    };
    let initial = snapshot();
    let finished = Rc::new(Cell::new(false));

    {
        let window = window.clone();
        cancel.connect_clicked(move |_| window.close());
    }
    {
        // Closing with changes asks whether to keep them as a draft.
        let ui = ui.clone();
        let snapshot = snapshot.clone();
        let finished = finished.clone();
        let attached = attached.clone();
        window.connect_close_request(move |window| {
            if finished.get() {
                return glib::Propagation::Proceed;
            }
            let now = snapshot();
            if now == initial {
                return glib::Propagation::Proceed;
            }
            let dialog = adw::AlertDialog::builder()
                .heading("Save This Draft?")
                .body(if attached.borrow().is_empty() {
                    "You can pick it up again from Drafts."
                } else {
                    "You can pick it up again from Drafts. Attached files are not kept with a draft."
                })
                .default_response("save")
                .close_response("back")
                .build();
            dialog.add_response("back", "Keep Writing");
            dialog.add_response("discard", "Discard");
            dialog.add_response("save", "Save");
            dialog.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
            dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
            let ui = ui.clone();
            let finished = finished.clone();
            let window2 = window.clone();
            dialog.connect_response(None, move |_, response| {
                match response {
                    "save" => {
                        let unix = glib::DateTime::now_local().map(|t| t.to_unix()).unwrap_or(0);
                        match ui.store.save_draft(&now, unix) {
                            Ok(_) => ui.toast("Saved to Drafts"),
                            Err(e) => ui.toast(&format!("The draft could not be saved: {e}")),
                        }
                    }
                    "discard" => {
                        if now.id != 0 {
                            let _ = ui.store.delete_draft(now.id);
                        }
                    }
                    _ => return,
                }
                finished.set(true);
                window2.close();
                ui.refresh();
            });
            dialog.present(Some(window));
            glib::Propagation::Stop
        });
    }
    {
        let window = window.clone();
        let attached = attached.clone();
        let rebuild_chips = rebuild_chips.clone();
        let toasts = toasts.clone();
        attach.connect_clicked(move |_| {
            let dialog = gtk::FileDialog::builder().title("Attach Files").modal(true).build();
            let attached = attached.clone();
            let rebuild_chips = rebuild_chips.clone();
            let toasts = toasts.clone();
            dialog.open_multiple(Some(&window), gio::Cancellable::NONE, move |result| {
                let Ok(files) = result else { return };
                for i in 0..files.n_items() {
                    let Some(file) = files.item(i).and_downcast::<gio::File>() else { continue };
                    let name = file
                        .basename()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "attachment".into());
                    let data = match file.load_contents(gio::Cancellable::NONE) {
                        Ok((data, _)) => data.to_vec(),
                        Err(e) => {
                            toasts.add_toast(adw::Toast::new(&format!("{name} could not be read: {}", e.message())));
                            continue;
                        }
                    };
                    let total: usize = attached.borrow().iter().map(|a| a.data.len()).sum();
                    if total + data.len() > MAX_ATTACHED_BYTES {
                        toasts.add_toast(adw::Toast::new(&format!(
                            "{name} was not attached: files can add up to 25 MB"
                        )));
                        continue;
                    }
                    let (kind, _) = gio::content_type_guess(Some(name.as_str()), &data[..]);
                    let mime = gio::content_type_get_mime_type(&kind)
                        .map(|m| m.to_string())
                        .unwrap_or_else(|| "application/octet-stream".into());
                    attached.borrow_mut().push(Attachment { name, mime, data });
                }
                rebuild_chips();
            });
        });
    }
    {
        let ui = ui.clone();
        let window = window.clone();
        let send_button = send.clone();
        let (to, cc, text) = (to.clone(), cc.clone(), text.clone());
        send.connect_clicked(move |_| {
            let note = |msg: &str| toasts.add_toast(adw::Toast::new(msg));
            let split = |s: glib::GString| -> Vec<String> {
                s.split([',', ';'])
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect()
            };
            let out = Outgoing {
                to: split(to.text()),
                cc: split(cc.text()),
                subject: subject.text().to_string(),
                body: {
                    let b = text.buffer();
                    b.text(&b.start_iter(), &b.end_iter(), false).to_string()
                },
                in_reply_to: in_reply_to.clone(),
                attachments: attached.borrow().clone(),
            };
            if out.to.is_empty() {
                note("Add at least one recipient");
                return;
            }
            let Some(account) = accounts.get(from.selected() as usize).cloned() else { return };
            if account.smtp.is_none() {
                note("Sending is not set up for this account yet");
                return;
            }
            if ui.db.is_none() {
                note("Sample mail cannot be sent");
                return;
            }

            let ui2 = ui.clone();
            let window = window.clone();
            let toasts = toasts.clone();
            let send_button = send_button.clone();
            let finished = finished.clone();
            let draft_id = draft_id.clone();
            let over: gtk::Widget = window.clone().upcast();
            ui.credential(&account.clone(), true, Some(over), move |secret| {
                let Some(password) = secret else { return };
                send_button.set_sensitive(false);
                send_button.set_label("Sending…");
                let ui3 = ui2.clone();
                let acct = account.clone();
                worker::run_plain(
                    move |rt| {
                        rt.block_on(send_message(&account, &password, &out))
                            .map(|r| r.saved_copy.is_ok())
                            .map_err(|e| crate::plain(&e))
                    },
                    move |result| match result {
                        Ok(Ok(saved)) => {
                            if draft_id.get() != 0 {
                                let _ = ui3.store.delete_draft(draft_id.get());
                            }
                            ui3.toast(if saved {
                                "Message sent"
                            } else {
                                "Message sent, but no copy could be saved in Sent"
                            });
                            finished.set(true);
                            window.close();
                            ui3.refresh();
                        }
                        Ok(Err(why)) | Err(why) => {
                            // The password may have been wrong: ask again next time.
                            ui3.passwords.borrow_mut().remove(&acct.name);
                            send_button.set_sensitive(true);
                            send_button.set_label("Send");
                            toasts.add_toast(adw::Toast::new(&why));
                        }
                    },
                );
            });
        });
    }

    window.present();
    if cursor_at_top && !to.text().is_empty() {
        text.grab_focus();
    } else {
        to.grab_focus();
    }
}
