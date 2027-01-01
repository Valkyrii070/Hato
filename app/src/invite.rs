//! Inline Calendar Invitation cards (`text/calendar` / `.ics`), RFC 6047 RSVP
//! replies, and Kotori / system calendar launching.

use crate::{compose, plain, quick_key, unix_now, who, worker, Ui};
use gtk::prelude::*;
use gtk::{gio, glib, pango};
use hato_engine::{CalendarDateTime, MessageSummary};
use std::rc::Rc;

/// Resolve an invitation's wall clock before converting it to the user's zone.
/// Keep calendar dates and floating times independent of time zone transitions.
fn event_datetime(dt: &CalendarDateTime) -> Option<glib::DateTime> {
    let zone = if dt.all_day {
        glib::TimeZone::utc()
    } else if let Some(id) = dt.tzid.as_deref() {
        // GLib accepts filesystem paths too. Only pass zone names from mail.
        if !id.split('/').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"_+-".contains(&b))
        }) {
            return None;
        }
        // GTK's GLib 2.66 bindings return UTC for unknown zone identifiers.
        #[allow(deprecated)]
        let tz = glib::TimeZone::new(Some(id));
        if tz.identifier().as_str() != id {
            return None;
        }
        tz
    } else {
        glib::TimeZone::utc()
    };
    glib::DateTime::new(
        &zone, dt.year, dt.month as i32, dt.day as i32,
        dt.hour as i32, dt.minute as i32, dt.second as f64,
    )
    .ok()
}

fn calendar_datetime_glib(dt: &CalendarDateTime) -> Option<glib::DateTime> {
    let time = event_datetime(dt)?;
    if !dt.all_day && (dt.utc || dt.tzid.is_some()) {
        time.to_local().ok()
    } else {
        Some(time)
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

fn format_invite_when(start: &CalendarDateTime, end: Option<&CalendarDateTime>) -> (String, Option<String>) {
    let local = calendar_datetime_glib(start);
    let local_end = end.and_then(calendar_datetime_glib);
    let Some(s) = local.filter(|_| end.is_none() || local_end.is_some()) else {
        // A private VTIMEZONE may be unknown to GLib. Preserve its stated time.
        let original = |d: &CalendarDateTime| {
            let date = format!("{:04}-{:02}-{:02}", d.year, d.month, d.day);
            if d.all_day {
                return date;
            }
            let zone = d.tzid.as_deref().unwrap_or(if d.utc { "UTC" } else { "" });
            format!("{date} {:02}:{:02} {zone}", d.hour, d.minute).trim_end().to_string()
        };
        let mut range = original(start);
        if let Some(e) = end {
            range.push_str(&format!(" – {}", original(e)));
        }
        return (range, Some("Original time · Check the time zone in Calendar".into()));
    };
    let zoned = !start.all_day && (start.utc || start.tzid.is_some());
    let primary = format_range(&s, local_end.as_ref(), start.all_day, zoned);
    let source = event_datetime(start).filter(|t| zoned && t.utc_offset() != s.utc_offset()).map(|t| {
        let original_end = local_end.as_ref().and_then(|e| e.to_timezone(&t.timezone()).ok());
        let mut line = format_range(&t, original_end.as_ref(), false, true);
        if let Some((_, city)) = start.tzid.as_deref().and_then(|id| id.rsplit_once('/')) {
            line.push_str(" · ");
            line.push_str(&city.replace('_', " "));
        }
        line
    });
    (primary, source)
}

fn format_range(s: &glib::DateTime, end: Option<&glib::DateTime>, all_day: bool, zoned: bool) -> String {
    let date_part = s.format("%a, %b %-e").map(|v| v.to_string()).unwrap_or_default();
    if all_day {
        if let Some(e) = end {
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
    let clock = if zoned { "%-I:%M %p %Z" } else { "%-I:%M %p" };
    let start_time = s.format(clock).map(|v| v.to_string()).unwrap_or_default();
    let Some(e) = end else {
        return format!("{date_part}  ·  {start_time}");
    };
    let same_day = s.year() == e.year() && s.day_of_year() == e.day_of_year();
    if same_day {
        let same_half = (s.hour() < 12) == (e.hour() < 12);
        let same_offset = s.utc_offset() == e.utc_offset();
        let e_str = e.format(clock).map(|v| v.to_string()).unwrap_or_default();
        if same_half && same_offset {
            let s_str = s.format("%-I:%M").map(|v| v.to_string()).unwrap_or(start_time);
            format!("{date_part} · {s_str}–{e_str}")
        } else if same_offset {
            let s_str = s.format("%-I:%M %p").map(|v| v.to_string()).unwrap_or(start_time);
            format!("{date_part} · {s_str} – {e_str}")
        } else {
            format!("{date_part} · {start_time} – {e_str}")
        }
    } else {
        let e_full = e.format(&format!("%a, %b %-e, {clock}")).map(|v| v.to_string()).unwrap_or_default();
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
            .spacing(12)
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
        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        heading.append(
            &gtk::Label::builder()
                .label(&eyebrow_text)
                .tooltip_text(&eyebrow_text)
                .hexpand(true)
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::End)
                .css_classes(["hato-invite-eyebrow"])
                .build(),
        );
        // FileLauncher opens the default handler, even if another app is installed.
        let open_label = if gio::AppInfo::default_for_type("text/calendar", false)
            .is_some_and(|app| app.name().eq_ignore_ascii_case("Kotori"))
        {
            "Open in Kotori"
        } else {
            "Open in Calendar"
        };
        let open_inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        open_inner.append(&gtk::Image::from_icon_name("x-office-calendar-symbolic"));
        let open_text = gtk::Label::new(Some(open_label));
        self.reader_bin
            .bind_property("current-breakpoint", &open_text, "visible")
            .transform_to(|_, current: Option<adw::Breakpoint>| Some(current.is_none()))
            .sync_create()
            .build();
        open_inner.append(&open_text);
        let open_btn = gtk::Button::builder()
            .child(&open_inner)
            .tooltip_text(open_label)
            .css_classes(["hato-invite-open", "flat"])
            .build();
        {
            let ui = self.clone();
            let inv = invite.clone();
            open_btn.connect_clicked(move |_| ui.open_invite_in_calendar(&inv));
        }
        open_btn.update_property(&[gtk::accessible::Property::Label(open_label)]);
        heading.append(&open_btn);
        info_col.append(&heading);
        info_col.append(
            &gtk::Label::builder()
                .label(&invite.summary)
                .xalign(0.0)
                .wrap(true)
                .wrap_mode(pango::WrapMode::WordChar)
                .css_classes(["hato-invite-title"])
                .build(),
        );
        let (when, source) = format_invite_when(&invite.start, invite.end.as_ref());
        info_col.append(
            &gtk::Label::builder()
                .label(&when)
                .xalign(0.0)
                .wrap(true)
                .wrap_mode(pango::WrapMode::WordChar)
                .css_classes(["hato-invite-when"])
                .build(),
        );
        if let Some(source) = source {
            info_col.append(
                &gtk::Label::builder()
                    .label(source)
                    .xalign(0.0)
                    .wrap(true)
                    .wrap_mode(pango::WrapMode::WordChar)
                    .css_classes(["hato-invite-source"])
                    .build(),
            );
        }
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
                    .tooltip_text(loc)
                    .xalign(0.0)
                    .ellipsize(pango::EllipsizeMode::End)
                    .css_classes(["hato-invite-loc"])
                    .build(),
            );
            info_col.append(&loc_row);
        }
        top.append(&info_col);

        card.append(&top);

        // Status strip when cancelled, when a reply arrived, or after responding in this session.
        let chosen = self.rsvp_states.borrow().get(&quick_key(m)).copied();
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
                    .wrap_mode(pango::WrapMode::WordChar)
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
            let buttons = gtk::FlowBox::builder()
                .halign(gtk::Align::Start)
                .selection_mode(gtk::SelectionMode::None)
                .min_children_per_line(1)
                .max_children_per_line(3)
                .column_spacing(8)
                .row_spacing(6)
                .css_classes(["hato-invite-actions"])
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
                let btn = gtk::Button::builder()
                    .label(label)
                    .tooltip_text(format!("Reply to {organizer_label} by email"))
                    .build();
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
                btn.set_sensitive(chosen != Some(status) && !self.sending_rsvps.borrow().contains(&quick_key(m)));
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
        let key = quick_key(m);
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
        if account.smtp.is_none() {
            self.toast("Sending is not set up for this account yet");
            return;
        }
        let out = match compose::calendar_response(&self.store, &account, m, invite, status) {
            Ok(out) if !out.to.is_empty() => out,
            Ok(_) => {
                self.toast("Could not determine who to send the RSVP to");
                return;
            }
            Err(e) => {
                self.toast(&plain(&e));
                return;
            }
        };
        if !self.sending_rsvps.borrow_mut().insert(key.clone()) {
            return;
        }
        let ui = self.clone();
        let m = m.clone();
        let invite = invite.clone();
        self.credential(&account.clone(), true, None, move |secret| {
            let Some(password) = secret else {
                ui.sending_rsvps.borrow_mut().remove(&key);
                return;
            };
            // Queue first. A dropped SMTP acknowledgement must not leave
            // the user guessing whether another click will send a duplicate.
            let queued = compose::check_sender(&ui.store, &account, &out)
                .and_then(|_| ui.store.queue_rsvp(&account, &out, unix_now()));
            let id = match queued {
                Ok(id) => id,
                Err(e) => {
                    ui.sending_rsvps.borrow_mut().remove(&key);
                    ui.toast(&plain(&e));
                    return;
                }
            };
            let ui2 = ui.clone();
            let acct = account.clone();
            let secret = password.clone();
            worker::run(
                db,
                move |store, rt| rt.block_on(hato_engine::flush_outbox_item(store, &acct, &secret, id))
                    .map_err(|e| plain(&e)),
                move |res| {
                    ui2.sending_rsvps.borrow_mut().remove(&key);
                    match res.and_then(|r| r) {
                        Ok(r) if r.sent > 0 => {
                            ui2.save_verified_secret(&account, &password);
                            ui2.rsvp_states.borrow_mut().insert(key.clone(), status);
                            if r.copy_failed > 0 {
                                ui2.toast("Response sent, but a Sent copy could not be saved");
                            } else {
                                ui2.toast(&format!("{} — reply sent", status.label()));
                            }
                        }
                        Ok(r) if r.sign_in_failed => {
                            ui2.mark_sign_in_rejected(&account);
                            ui2.toast("Sign in again to send the invitation response in your Outbox");
                        }
                        Ok(r) if r.waiting > 0 && r.refused == 0 => {
                            ui2.toast("Invitation response queued in the Outbox");
                        }
                        Ok(_) => ui2.toast("Check your Outbox and Sent before responding again"),
                        Err(why) => ui2.toast(&format!("Check the Outbox before retrying. {why}")),
                    }
                    if ui2.current.borrow().as_ref().is_some_and(|c| quick_key(c) == key) {
                        ui2.show_calendar_invite(&m, Some(invite));
                    }
                    ui2.rebuild_nav();
                },
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{calendar_tile_parts, event_datetime, format_invite_when};
    use hato_engine::CalendarDateTime;

    #[test]
    fn named_times_preserve_the_event_zone_before_local_display() {
        let zone = "America/Los_Angeles";
        let start = CalendarDateTime::parse("20261223T123000", Some(zone.into()), false).unwrap();
        let source = event_datetime(&start).unwrap();
        let utc = source.to_utc().unwrap();
        assert_eq!((utc.hour(), utc.minute()), (20, 30));
        let (when, original) = format_invite_when(&start, None);
        let local = source.to_local().unwrap();
        assert!(when.contains(local.timezone_abbreviation().as_str()));
        if source.utc_offset() != local.utc_offset() {
            let original = original.unwrap();
            assert!(original.contains("12:30") && original.contains("Los Angeles"));
        } else {
            assert!(original.is_none());
        }
    }

    #[test]
    fn unknown_zones_show_the_supplied_time_without_a_guessed_conversion() {
        let start = CalendarDateTime::parse("20261223T123000", Some("Custom/Unknown".into()), false).unwrap();
        let (when, note) = format_invite_when(&start, None);
        assert_eq!(when, "2026-12-23 12:30 Custom/Unknown");
        assert!(note.is_some());
    }

    #[test]
    fn calendar_invite_formatting_handles_timed_and_all_day_events() {
        let start = hato_engine::CalendarDateTime::parse("20261223T123000", None, false).unwrap();
        let end = hato_engine::CalendarDateTime::parse("20261223T133000", None, false).unwrap();
        let (month, day, wday) = calendar_tile_parts(&start);
        assert_eq!((month.as_str(), day.as_str(), wday.as_str()), ("DEC", "23", "Wed"));
        let (when, source) = format_invite_when(&start, Some(&end));
        assert!(source.is_none());
        assert!(when.contains("Dec 23") && when.contains("12:30") && when.contains("1:30"), "{when}");

        let all_start = hato_engine::CalendarDateTime::parse("20261225", None, true).unwrap();
        let all_end = hato_engine::CalendarDateTime::parse("20261227", None, true).unwrap();
        let (all_when, source) = format_invite_when(&all_start, Some(&all_end));
        assert!(source.is_none());
        assert!(all_when.contains("Dec 25") && all_when.contains("Dec 26") && all_when.contains("All day"), "{all_when}");

        // Malformed all-day events carrying a TZID or UTC flag must never shift day or show a clock time.
        let zoned_all_day = CalendarDateTime::parse("20261225", Some("America/New_York".into()), true).unwrap();
        assert_eq!(calendar_tile_parts(&zoned_all_day), ("DEC".into(), "25".into(), "Fri".into()));
        let (zoned_all_when, zoned_all_source) = format_invite_when(&zoned_all_day, None);
        assert!(zoned_all_source.is_none());
        assert!(zoned_all_when.contains("Dec 25") && zoned_all_when.contains("All day"), "{zoned_all_when}");

        // Same-day AM -> PM ranges with identical UTC offset show the timezone abbreviation once.
        let am = CalendarDateTime::parse("20261223T113000", Some("America/Los_Angeles".into()), false).unwrap();
        let pm = CalendarDateTime::parse("20261223T123000", Some("America/Los_Angeles".into()), false).unwrap();
        let (when_cross, _) = format_invite_when(&am, Some(&pm));
        let local_tz = event_datetime(&am).unwrap().to_local().unwrap().timezone_abbreviation();
        assert_eq!(when_cross.matches(local_tz.as_str()).count(), 1, "{when_cross}");
    }
}
