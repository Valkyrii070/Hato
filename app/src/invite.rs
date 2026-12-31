//! Inline Calendar Invitation cards (`text/calendar` / `.ics`), RFC 6047 RSVP
//! replies, and Kotori / system calendar launching.

use crate::{msg_key, plain, unix_now, who, worker, Ui};
use gtk::prelude::*;
use gtk::{gio, glib, pango};
use hato_engine::MessageSummary;
use std::rc::Rc;

pub(crate) fn kotori_installed() -> bool {
    static FOUND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FOUND.get_or_init(|| {
        if glib::find_program_in_path("kotori").is_some() {
            return true;
        }
        let mut dirs = vec![glib::user_data_dir().join("applications")];
        for dir in glib::system_data_dirs() {
            dirs.push(dir.join("applications"));
        }
        dirs.into_iter().any(|dir| {
            std::fs::read_dir(dir)
                .ok()
                .map(|entries| {
                    entries.flatten().any(|e| {
                        let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                        name.ends_with(".desktop") && name.contains("kotori")
                    })
                })
                .unwrap_or(false)
        })
    })
}

pub(crate) fn calendar_datetime_glib(dt: &hato_engine::CalendarDateTime) -> Option<glib::DateTime> {
    if dt.utc && !dt.all_day {
        glib::DateTime::from_unix_utc(dt.to_unix_utc())
            .ok()
            .and_then(|t| t.to_local().ok())
    } else {
        glib::DateTime::from_local(
            dt.year,
            dt.month as i32,
            dt.day as i32,
            dt.hour as i32,
            dt.minute as i32,
            dt.second as f64,
        )
        .ok()
    }
}

pub(crate) fn calendar_tile_parts(dt: &hato_engine::CalendarDateTime) -> (String, String, String) {
    if let Some(t) = calendar_datetime_glib(dt) {
        let month = t.format("%b").map(|s| s.to_string().to_ascii_uppercase()).unwrap_or_default();
        let day = t.format("%-e").map(|s| s.to_string()).unwrap_or_default();
        let wday = t.format("%a").map(|s| s.to_string()).unwrap_or_default();
        return (month, day, wday);
    }
    const MONTHS: [&str; 12] = ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"];
    let month = MONTHS.get(dt.month.saturating_sub(1) as usize).copied().unwrap_or("CAL");
    (month.to_string(), dt.day.to_string(), String::new())
}

pub(crate) fn format_invite_when(
    start: &hato_engine::CalendarDateTime,
    end: Option<&hato_engine::CalendarDateTime>,
) -> String {
    let Some(s) = calendar_datetime_glib(start) else {
        return format!("{:04}-{:02}-{:02}", start.year, start.month, start.day);
    };
    let date_part = s.format("%a, %b %-e").map(|v| v.to_string()).unwrap_or_default();
    if start.all_day {
        if let Some(e) = end.and_then(calendar_datetime_glib) {
            // RFC 5545 all-day DTEND is exclusive (e.g. 25..27 is Dec 25 – Dec 26).
            if let Ok(last) = e.add_days(-1) {
                if last.year() != s.year() || last.day_of_year() != s.day_of_year() {
                    let end_part = last.format("%a, %b %-e").map(|v| v.to_string()).unwrap_or_default();
                    return format!("{date_part} – {end_part}  ·  All day");
                }
            }
        }
        return format!("{date_part}  ·  All day");
    }
    let start_time = s.format("%-I:%M %p").map(|v| v.to_string()).unwrap_or_default();
    let Some(e) = end.and_then(calendar_datetime_glib) else {
        return format!("{date_part}  ·  {start_time}");
    };
    let same_day = s.year() == e.year() && s.day_of_year() == e.day_of_year();
    if same_day {
        let same_half = (s.hour() < 12) == (e.hour() < 12);
        let s_str = if same_half {
            s.format("%-I:%M").map(|v| v.to_string()).unwrap_or(start_time)
        } else {
            start_time
        };
        let e_str = e.format("%-I:%M %p").map(|v| v.to_string()).unwrap_or_default();
        format!("{date_part}  ·  {s_str} – {e_str}")
    } else {
        let e_full = e.format("%a, %b %-e, %-I:%M %p").map(|v| v.to_string()).unwrap_or_default();
        format!("{date_part}, {start_time} – {e_full}")
    }
}

pub(crate) fn is_calendar_attachment(info: &hato_engine::AttachmentInfo) -> bool {
    let mime = info.mime.to_ascii_lowercase();
    mime.starts_with("text/calendar")
        || mime.starts_with("application/ics")
        || info.name.to_ascii_lowercase().ends_with(".ics")
}


impl Ui {
    /// Renders an inline Calendar Invitation card (Board 3) when the message
    /// carries a `text/calendar` `.ics` part.
    pub(crate) fn show_calendar_invite(self: &Rc<Self>, m: &MessageSummary, invite: Option<hato_engine::CalendarInvite>) {
        while let Some(child) = self.invite_box.first_child() {
            self.invite_box.remove(&child);
        }
        let Some(invite) = invite else {
            self.invite_box.set_visible(false);
            return;
        };

        let card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .css_classes(["hato-invite-card"])
            .build();

        // Top row: calendar date tile + event metadata + Open in Calendar/Kotori pill.
        let top = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(14)
            .valign(gtk::Align::Center)
            .build();

        let (month, day, wday) = calendar_tile_parts(&invite.start);
        let tile = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .overflow(gtk::Overflow::Hidden)
            .valign(gtk::Align::Start)
            .css_classes(["hato-cal-tile"])
            .build();
        tile.append(
            &gtk::Label::builder()
                .label(&month)
                .xalign(0.5)
                .css_classes(["hato-cal-month"])
                .build(),
        );
        tile.append(
            &gtk::Label::builder()
                .label(&day)
                .xalign(0.5)
                .css_classes(["hato-cal-day", "numeric"])
                .build(),
        );
        if !wday.is_empty() {
            tile.append(
                &gtk::Label::builder()
                    .label(&wday)
                    .xalign(0.5)
                    .css_classes(["hato-cal-wday"])
                    .build(),
            );
        }
        top.append(&tile);

        let organizer_label = invite
            .organizer_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(invite.organizer_email.as_deref())
            .unwrap_or_else(|| who(m));
        let eyebrow_text = match invite.method {
            hato_engine::CalendarMethod::Cancel => format!("Cancelled by {organizer_label}"),
            hato_engine::CalendarMethod::Reply => format!("Response from {}", who(m)),
            _ => format!("Invitation from {organizer_label}"),
        };
        let info_col = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .hexpand(true)
            .valign(gtk::Align::Center)
            .build();
        info_col.append(
            &gtk::Label::builder()
                .label(&eyebrow_text)
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::End)
                .css_classes(["hato-invite-eyebrow"])
                .build(),
        );
        info_col.append(
            &gtk::Label::builder()
                .label(&invite.summary)
                .xalign(0.0)
                .wrap(true)
                .css_classes(["hato-invite-title"])
                .build(),
        );
        info_col.append(
            &gtk::Label::builder()
                .label(format_invite_when(&invite.start, invite.end.as_ref()))
                .xalign(0.0)
                .wrap(true)
                .css_classes(["hato-invite-when"])
                .build(),
        );
        if let Some(loc) = &invite.location {
            let loc_row = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(5)
                .margin_top(2)
                .build();
            let pin = gtk::Image::from_icon_name("mark-location-symbolic");
            pin.set_pixel_size(13);
            loc_row.append(&pin);
            loc_row.append(
                &gtk::Label::builder()
                    .label(loc)
                    .xalign(0.0)
                    .ellipsize(pango::EllipsizeMode::End)
                    .css_classes(["hato-invite-loc"])
                    .build(),
            );
            info_col.append(&loc_row);
        }
        top.append(&info_col);

        let open_inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        open_inner.append(&gtk::Image::from_icon_name("x-office-calendar-symbolic"));
        let open_label = if kotori_installed() { "Open in Kotori" } else { "Open in Calendar" };
        open_inner.append(&gtk::Label::new(Some(open_label)));
        let open_btn = gtk::Button::builder()
            .child(&open_inner)
            .valign(gtk::Align::Start)
            .tooltip_text("Open this invitation in your calendar app")
            .css_classes(["hato-invite-open", "flat"])
            .build();
        {
            let ui = self.clone();
            let inv = invite.clone();
            open_btn.connect_clicked(move |_| ui.open_invite_in_calendar(&inv));
        }
        top.append(&open_btn);
        card.append(&top);

        // Status strip when cancelled, when a reply arrived, or after responding in this session.
        let chosen = self.rsvp_states.borrow().get(&msg_key(m)).copied();
        let status_info: Option<(&str, String)> = if invite.method == hato_engine::CalendarMethod::Cancel {
            Some(("window-close-symbolic", "This event has been cancelled.".to_string()))
        } else if let Some(st) = chosen {
            let icon = match st {
                hato_engine::RsvpStatus::Accepted => "emblem-ok-symbolic",
                hato_engine::RsvpStatus::Tentative => "dialog-question-symbolic",
                hato_engine::RsvpStatus::Declined => "window-close-symbolic",
            };
            Some((icon, format!("{} — response recorded for {organizer_label}.", st.label())))
        } else if invite.method == hato_engine::CalendarMethod::Reply {
            invite.attendee_status.as_deref().map(|stat| {
                let (icon, verb) = match stat {
                    "ACCEPTED" => ("emblem-ok-symbolic", "accepted"),
                    "TENTATIVE" => ("dialog-question-symbolic", "tentatively accepted"),
                    "DECLINED" => ("window-close-symbolic", "declined"),
                    _ => ("x-office-calendar-symbolic", "responded to"),
                };
                (icon, format!("{} {verb} this invitation.", who(m)))
            })
        } else {
            None
        };
        if let Some((icon_name, msg)) = status_info {
            let bar = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(8)
                .css_classes(["hato-invite-status"])
                .build();
            bar.append(&gtk::Image::from_icon_name(icon_name));
            bar.append(
                &gtk::Label::builder()
                    .label(&msg)
                    .xalign(0.0)
                    .wrap(true)
                    .hexpand(true)
                    .build(),
            );
            card.append(&bar);
        }

        // Accept / Maybe / Decline buttons for actionable invitations.
        if matches!(
            invite.method,
            hato_engine::CalendarMethod::Request | hato_engine::CalendarMethod::Publish
        ) {
            let buttons = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(8)
                .build();
            for (label, status) in [
                ("Accept", hato_engine::RsvpStatus::Accepted),
                ("Maybe", hato_engine::RsvpStatus::Tentative),
                ("Decline", hato_engine::RsvpStatus::Declined),
            ] {
                let highlighted = match chosen {
                    Some(st) => st == status,
                    None => status == hato_engine::RsvpStatus::Accepted,
                };
                let btn = gtk::Button::builder().label(label).build();
                if highlighted {
                    btn.add_css_class("suggested-action");
                    btn.add_css_class("pill");
                } else {
                    btn.add_css_class("hato-invite-btn");
                    btn.add_css_class("flat");
                }
                let ui = self.clone();
                let msg = m.clone();
                let inv = invite.clone();
                btn.connect_clicked(move |_| ui.send_calendar_rsvp(&msg, &inv, status));
                buttons.append(&btn);
            }
            card.append(&buttons);
        }

        self.invite_box.append(&card);
        self.invite_box.set_visible(true);
    }

    /// Saves the invitation `.ics` into Hato's cache folder and hands it to the
    /// desktop handler (Kotori, GNOME Calendar, etc.).
    pub(crate) fn open_invite_in_calendar(self: &Rc<Self>, invite: &hato_engine::CalendarInvite) {
        let dir = glib::user_cache_dir().join("hato").join("invites");
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.toast(&format!("Could not prepare invitation file: {e}"));
            return;
        }
        let stem: String = invite
            .summary
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .take(48)
            .collect();
        let stem = stem.trim_matches('-');
        let filename = format!("{}.ics", if stem.is_empty() { "invite" } else { stem });
        let path = dir.join(filename);
        if let Err(e) = std::fs::write(&path, invite.raw_ics.as_bytes()) {
            self.toast(&format!("Could not save invitation: {e}"));
            return;
        }
        let file = gio::File::for_path(&path);
        let launcher = gtk::FileLauncher::new(Some(&file));
        let ui = self.clone();
        launcher.launch(Some(&self.window), gio::Cancellable::NONE, move |res| {
            if let Err(e) = res {
                ui.toast(&format!("Could not open calendar app: {e}"));
            }
        });
    }

    /// Sends an RFC 6047 iTIP `METHOD:REPLY` RSVP email (queuing to Outbox if offline).
    pub(crate) fn send_calendar_rsvp(
        self: &Rc<Self>,
        m: &MessageSummary,
        invite: &hato_engine::CalendarInvite,
        status: hato_engine::RsvpStatus,
    ) {
        let key = msg_key(m);
        let Some(db) = self.db.clone() else {
            self.rsvp_states.borrow_mut().insert(key, status);
            self.show_calendar_invite(m, Some(invite.clone()));
            self.toast(&format!("Sample mail preview: marked as {}", status.label()));
            return;
        };
        let Some(account) = self.store.account(&m.account).ok().flatten() else {
            self.toast("Account not found");
            return;
        };
        let Some(smtp) = account.smtp.as_ref() else {
            self.toast("Sending is not set up for this account yet");
            return;
        };
        let out = hato_engine::Outgoing::calendar_reply(
            m,
            invite,
            &smtp.from_addr,
            &smtp.from_name,
            status,
            unix_now(),
        );
        if out.to.is_empty() {
            self.toast("Could not determine who to send the RSVP to");
            return;
        }
        let ui = self.clone();
        let m = m.clone();
        let invite = invite.clone();
        let acct = account.clone();
        self.credential(&account, true, None, move |secret| {
            let Some(password) = secret else { return };
            let ui2 = ui.clone();
            let acct_name = acct.name.clone();
            let m2 = m.clone();
            let inv2 = invite.clone();
            let now = unix_now();
            worker::run(
                db,
                move |store, rt| match rt.block_on(hato_engine::send_message(&acct, &password, &out)) {
                    Ok(_) => Ok(false),
                    Err(hato_engine::Error::Connect(_)) => {
                        store
                            .queue_outgoing(&acct.name, &out, now)
                            .map_err(|e| e.to_string())?;
                        Ok(true)
                    }
                    Err(e) => Err(plain(&e)),
                },
                move |res| match res.and_then(|r| r) {
                    Ok(queued) => {
                        ui2.rsvp_states.borrow_mut().insert(key, status);
                        let still_open = ui2
                            .current
                            .borrow()
                            .as_ref()
                            .is_some_and(|c| msg_key(c) == msg_key(&m2));
                        if still_open {
                            ui2.show_calendar_invite(&m2, Some(inv2));
                        }
                        if queued {
                            ui2.update_titles();
                            ui2.toast(&format!("Offline — {} saved to Outbox for {acct_name}", status.label()));
                        } else {
                            ui2.toast(&format!("{} — reply sent", status.label()));
                        }
                    }
                    Err(why) => ui2.toast(&why),
                },
            );
        });
    }

}

#[cfg(test)]
mod tests {
    use super::{calendar_tile_parts, format_invite_when};

    #[test]
    fn calendar_invite_formatting_handles_timed_and_all_day_events() {
        let start = hato_engine::CalendarDateTime::parse("20261223T123000", None, false).unwrap();
        let end = hato_engine::CalendarDateTime::parse("20261223T133000", None, false).unwrap();
        let (month, day, wday) = calendar_tile_parts(&start);
        assert_eq!((month.as_str(), day.as_str(), wday.as_str()), ("DEC", "23", "Wed"));
        let when = format_invite_when(&start, Some(&end));
        assert!(when.contains("Dec 23") && when.contains("12:30") && when.contains("1:30"), "{when}");

        let all_start = hato_engine::CalendarDateTime::parse("20261225", None, true).unwrap();
        let all_end = hato_engine::CalendarDateTime::parse("20261227", None, true).unwrap();
        let all_when = format_invite_when(&all_start, Some(&all_end));
        assert!(all_when.contains("Dec 25") && all_when.contains("Dec 26") && all_when.contains("All day"), "{all_when}");
    }
}
