//! The window for writing a new message or a reply.

use crate::{worker, Ui};
use adw::prelude::*;
use gtk::glib;
use hato_engine::{send_message, MessageSummary, Outgoing};
use std::rc::Rc;

fn quoted(original: &MessageSummary, text: &str) -> String {
    let when = glib::DateTime::from_unix_local(original.date)
        .and_then(|t| t.format("%b %-e, %Y at %H:%M"))
        .map(|s| s.to_string())
        .unwrap_or_default();
    let who = if original.from_name.is_empty() { &original.from_addr } else { &original.from_name };
    let mut out = format!("\n\nOn {when}, {who} wrote:\n");
    for line in text.trim_end().lines() {
        out.push_str("> ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Opens the compose window. With `reply_to`, it is addressed and quoted as a reply.
pub fn open(ui: &Rc<Ui>, reply_to: Option<(MessageSummary, String)>) {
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

    let mut in_reply_to = None;
    let title = if let Some((original, body)) = &reply_to {
        let draft = Outgoing::reply_to(original, "");
        to.set_text(&draft.to.join(", "));
        subject.set_text(&draft.subject);
        in_reply_to = draft.in_reply_to;
        if let Some(i) = accounts.iter().position(|a| a.name == original.account) {
            from.set_selected(i as u32);
        }
        text.buffer().set_text(&quoted(original, body));
        // Start typing above the quoted text.
        let start = text.buffer().start_iter();
        text.buffer().place_cursor(&start);
        "Reply"
    } else {
        if let crate::View::Account(name) = &*ui.view.borrow() {
            if let Some(i) = accounts.iter().position(|a| &a.name == name) {
                from.set_selected(i as u32);
            }
        }
        "New Message"
    };

    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_start(12)
        .margin_end(12)
        .margin_bottom(12)
        .build();
    body.append(&fields);
    body.append(&text_scroll);
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&body));

    let cancel = gtk::Button::with_label("Cancel");
    let send = gtk::Button::builder().label("Send").css_classes(["suggested-action", "pill"]).build();
    let header = adw::HeaderBar::builder()
        .show_end_title_buttons(false)
        .show_start_title_buttons(false)
        .title_widget(&adw::WindowTitle::new(title, ""))
        .build();
    header.pack_start(&cancel);
    header.pack_end(&send);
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

    {
        let window = window.clone();
        cancel.connect_clicked(move |_| window.close());
    }
    let (focus_text, focus_to) = (text.clone(), to.clone());
    {
        let ui = ui.clone();
        let window = window.clone();
        let send_button = send.clone();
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
            let Some(db) = ui.db.clone() else {
                note("Sample mail cannot be sent");
                return;
            };

            let ui2 = ui.clone();
            let window = window.clone();
            let toasts = toasts.clone();
            let send_button = send_button.clone();
            let name = account.name.clone();
            ui.with_password(&account.clone(), move |password| {
                send_button.set_sensitive(false);
                send_button.set_label("Sending…");
                let ui3 = ui2.clone();
                worker::run(
                    db,
                    move |_store, rt| {
                        rt.block_on(send_message(&account, &password, &out))
                            .map(|r| r.saved_copy.is_ok())
                            .map_err(|e| (false, crate::plain(&e)))
                    },
                    move |result| match result {
                        Ok(Ok(saved)) => {
                            ui3.toast(if saved {
                                "Message sent"
                            } else {
                                "Message sent, but no copy could be saved in Sent"
                            });
                            window.close();
                        }
                        Ok(Err((_, why))) | Err(why) => {
                            // The password may have been wrong: ask again next time.
                            ui3.passwords.borrow_mut().remove(&name);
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
    if reply_to.is_some() {
        focus_text.grab_focus();
    } else {
        focus_to.grab_focus();
    }
}
