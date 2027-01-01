//! Regression cases for content as it arrives over MIME and the local IMAP fixture.
mod common;

use base64::{engine::general_purpose::STANDARD, Engine};
use hato_engine::{
    attachment_data, attachments, build_rsvp_ics, calendar_invite, draft_from_message,
    html_with_inline_images, parse_ics, recipients, sync_inbox, Attachment, CalendarDateTime,
    Draft, Outgoing, RsvpStatus, Security, SmtpSecurity, Store,
};

#[test]
fn calendar_organizers_may_contain_multibyte_characters() {
    let raw = concat!(
        "Content-Type: text/calendar; charset=utf-8; method=REQUEST\r\n\r\n",
        "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:foo@example.test\r\n",
        "DTSTART:20280229T121500Z\r\nORGANIZER:山本太郎@example.test\r\n",
        "SUMMARY:確認\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    let invite = calendar_invite(raw.as_bytes()).unwrap();
    assert_eq!(
        invite.organizer_email.as_deref(),
        Some("山本太郎@example.test")
    );
    assert_eq!(invite.summary, "確認");
}

#[test]
fn calendar_skips_impossible_dates_and_malformed_times() {
    for value in [
        "20260229",
        "19000229",
        "20260431T120000",
        "20261201T120000-0600",
        "20261201T120000Zone",
        "20261201T+10000",
        "00000101",
        "202606日",
    ] {
        assert!(
            CalendarDateTime::parse(value, None, false).is_none(),
            "{value}"
        );
    }
    assert!(CalendarDateTime::parse("20261215T120000Z", None, true).is_none());
    for value in ["20000229", "20280229T121500Z", "20281231t235960z"] {
        assert!(
            CalendarDateTime::parse(value, None, false).is_some(),
            "{value}"
        );
    }
}

#[test]
fn rsvp_targets_only_the_rescheduled_occurrence() {
    let ics = concat!(
        "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:weekly@example.test\r\n",
        "RECURRENCE-ID;TZID=America/Chicago:20270205T090000\r\n",
        "DTSTART;TZID=America/Chicago:20270205T110000\r\n",
        "ORGANIZER;CN=\"García, Ana; R&D\":mailto:ana@example.test\r\n",
        "END:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    let inv = parse_ics(ics, None).unwrap();
    let reply = build_rsvp_ics(
        &inv,
        "me@example.test",
        "Mårten",
        RsvpStatus::Tentative,
        100,
    );
    assert!(
        reply.contains("RECURRENCE-ID;TZID=America/Chicago:20270205T090000\r\n"),
        "{reply}"
    );
    assert_eq!(
        parse_ics(&reply, None).unwrap().organizer_name,
        inv.organizer_name
    );
}

#[test]
fn rsvp_wraps_unicode_text_and_addresses_without_splitting_characters() {
    let title = "五ヶ国語での会議 🍵 ".repeat(24);
    let ics = format!("BEGIN:VEVENT\nUID:event@example.test\nDTSTART:20280229T083000Z\nSUMMARY:{title}\nEND:VEVENT\n");
    let inv = parse_ics(&ics, None).unwrap();
    let reply = build_rsvp_ics(
        &inv,
        "me@example.test",
        &"é".repeat(55),
        RsvpStatus::Accepted,
        100,
    );
    assert!(reply.lines().all(|s| s.len() <= 75));
    let parsed = parse_ics(&reply, None).unwrap();
    assert_eq!(parsed.summary, title);
    assert_eq!(parsed.attendee_status.as_deref(), Some("ACCEPTED"));
}

#[test]
fn text_attachment_downloads_retain_original_bytes_and_sizes() {
    let body = b"caf\xe9,45\x80";
    for (transfer, encoded) in [
        ("base64", STANDARD.encode(body).into_bytes()),
        ("quoted-printable", b"caf=E9,45=80".to_vec()),
        ("8bit", body.to_vec()),
    ] {
        let mut raw = format!(
            "MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n\
            --m\r\nContent-Type: text/plain\r\n\r\nSee attached.\r\n\
            --m\r\nContent-Type: text/csv; charset=windows-1252\r\n\
            Content-Disposition: attachment; filename*=utf-8''caf%C3%A9.csv\r\n\
            Content-Transfer-Encoding: {transfer}\r\n\r\n"
        )
        .into_bytes();
        raw.extend(encoded);
        raw.extend_from_slice(b"\r\n--m--\r\n");
        let files = attachments(&raw);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "café.csv");
        assert_eq!(attachment_data(&raw, 0).unwrap(), body, "{transfer}");
        assert_eq!(files[0].size, body.len(), "{transfer}");
    }
}

#[test]
fn repeated_inline_logos_are_bounded_without_truncating_the_message() {
    let logo = STANDARD.encode(vec![0xaa; 256 * 1024]);
    let raw = format!(
        "Content-Type: image/png\r\nContent-ID: <logo@example.test>\r\n\
        Content-Transfer-Encoding: base64\r\n\r\n{logo}\r\n"
    );
    let html = "<img src='CID:logo%40example.test'>".repeat(64) + "<p>終わり</p>";
    let shown = html_with_inline_images(raw.as_bytes(), &html);
    assert!(shown.starts_with("<img src='data:image/png;base64,"));
    assert!(shown.ends_with("<p>終わり</p>"));
    assert!(
        shown.len() <= html.len() + 16 * 1024 * 1024,
        "expanded to {} bytes",
        shown.len()
    );
}

#[tokio::test]
async fn multi_recipient_server_draft_round_trips_through_reply_and_attachments() {
    let (port, _) = common::start().await;
    let store = Store::open_in_memory().unwrap();
    store
        .add_account("user", "127.0.0.1", port, "user", Security::PlainLocalOnly)
        .unwrap();
    let account = store
        .set_smtp(
            "user",
            "127.0.0.1",
            25,
            SmtpSecurity::PlainLocalOnly,
            "me@example.test",
            "Doe, Sam",
        )
        .unwrap();
    let draft = Draft {
        account: "user".into(),
        to: "\"García, Ana\" <ana@example.test>; 市川 <mai@example.test>".into(),
        cc: "\"Søren, Max\" <max@example.test>".into(),
        bcc: "秘密 <hidden@example.test>, 茶 <日本語@example.test>, prénom@example.test".into(),
        subject: "議事録 🦆 ".repeat(40) + "fin",
        body: "Draft text.".into(),
        references: vec!["first@example.test".into(), "second@example.test".into()],
        in_reply_to: Some("second@example.test".into()),
        ..Draft::default()
    };
    let file = Attachment {
        name: "café-会議の記録.txt".into(),
        mime: "text/plain; charset=utf-8".into(),
        data: "☕️".repeat(4096).into_bytes(),
    };
    store
        .save_draft_with_attachments(&draft, std::slice::from_ref(&file), 42)
        .unwrap();
    sync_inbox(&store, &account, common::TEST_PASSWORD)
        .await
        .unwrap();
    let summary = store
        .folder_messages(&account, "Drafts", 1)
        .unwrap()
        .remove(0);
    let saved = store.body_of(&summary).unwrap().unwrap();
    let reopened = draft_from_message(&summary, &saved);
    assert_eq!(reopened.to, "ana@example.test, mai@example.test");
    assert_eq!(reopened.cc, "max@example.test");
    assert_eq!(
        reopened.bcc,
        "hidden@example.test, 日本語@example.test, prénom@example.test"
    );
    assert_eq!(reopened.from_addr.as_deref(), Some("me@example.test"));
    assert_eq!(summary.from_name, "Doe, Sam");
    assert_eq!(reopened.subject, draft.subject);
    assert_eq!(reopened.references, draft.references);
    assert_eq!(reopened.in_reply_to, draft.in_reply_to);
    let reply = Outgoing::reply_all(&summary, &recipients(&saved.raw), "ana@example.test", "Ok")
        .in_conversation(&saved.raw);
    assert_eq!(reply.to, ["me@example.test", "mai@example.test"]);
    assert_eq!(reply.cc, ["max@example.test"]);
    assert!(reply.bcc.is_empty());
    assert_eq!(attachments(&saved.raw)[0].name, file.name);
    assert_eq!(attachments(&saved.raw)[0].mime, "text/plain");
    assert_eq!(attachment_data(&saved.raw, 0).unwrap(), file.data);
}

#[tokio::test]
async fn deferred_message_matches_entire_image_ids_and_only_embeds_raster_images() {
    let (port, server) = common::start().await;
    let mut raw = b"From: me@example.test\r\nSubject: Mixed inline images\r\n\
        Message-ID: <deferred@example.test>\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n"
        .to_vec();
    raw.resize(600 * 1024, b'A');
    let bs = concat!(
        r#"(("TEXT" "HTML" ("CHARSET" "UTF-8") NIL NIL "7BIT" 130 1)"#,
        r#"("IMAGE" "PNG" NIL "<image1>" NIL "BASE64" 4 NIL ("INLINE" NIL))"#,
        r#"("IMAGE" "PNG" NIL "<image10>" NIL "BASE64" 4 NIL ("INLINE" NIL))"#,
        r#"("IMAGE" "SVG+XML" NIL "<icon>" NIL "BASE64" 8 NIL ("INLINE" NIL))"#,
        r#"("APPLICATION" "PDF" ("NAME" "large.pdf") NIL NIL "BASE64" 600000 NIL ("ATTACHMENT" ("FILENAME" "large.pdf"))) "MIXED")"#
    );
    {
        let mut s = server.lock().unwrap();
        s.inbox().push(common::Msg {
            uid: 42,
            flags: vec![],
            raw,
        });
        s.next_uid = 43;
        s.custom_bodystructure.insert(42, bs.to_owned());
        s.custom_sections.insert(
            (42, "1".into()),
            b"<img src='CID:IMAGE1'><img src='cid:image10'><img src='cid:icon'>".to_vec(),
        );
        s.custom_sections.insert((42, "2".into()), b"QUJD".to_vec());
        s.custom_sections.insert((42, "3".into()), b"REVG".to_vec());
        s.custom_sections
            .insert((42, "4".into()), b"PHN2Zz4=".to_vec());
    }
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    sync_inbox(&store, &account, common::TEST_PASSWORD)
        .await
        .unwrap();
    let body = hato_engine::fetch_body_in(&store, &account, common::TEST_PASSWORD, "INBOX", 42)
        .await
        .unwrap();
    assert_eq!(body.html.as_deref(), Some("<img src='data:image/png;base64,QUJD'><img src='data:image/png;base64,REVG'><img src='cid:icon'>"));
}

#[test]
fn attachment_names_keep_their_extension_after_utf8_truncation() {
    let long_name = "旅行日程".repeat(24) + ".pdf";
    let raw = format!("Content-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"../{long_name}\"\r\n\r\n%PDF");
    let files = attachments(raw.as_bytes());
    assert_eq!(files.len(), 1);
    let name = &files[0].name;
    assert!(name.starts_with("旅行"));
    assert!(name.len() <= 200);
    assert!(name.ends_with(".pdf"), "{name}");
}

#[tokio::test]
async fn deferred_invitation_caches_one_small_section_and_leaves_files_on_server() {
    let (port, server) = common::start().await;
    let headers = b"From: Ana <ana@example.test>\r\nSubject: Meeting with materials\r\n\
        Message-ID: <training@example.test>\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n";
    let mut raw = headers.to_vec();
    raw.resize(4 * 1024 * 1024, b'A');
    let ics = concat!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:training@example.test\r\n",
        "DTSTART:20270916T130000Z\r\nSUMMARY:Café meeting\r\n",
        "ORGANIZER:mailto:ana@example.test\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    let encoded = STANDARD.encode(ics);
    let bs = format!(
        concat!(
            r#"(("APPLICATION" "ICS" ("NAME" "year.ics") NIL NIL "8BIT" 900000)"#,
            r#"(("TEXT" "PLAIN" ("CHARSET" "UTF-8") NIL NIL "7BIT" 7 1)"#,
            r#"("TEXT" "CALENDAR" ("METHOD" "REQUEST") "<cal>" NIL "BASE64" {} 3 NIL ("INLINE" NIL)) "ALTERNATIVE")"#,
            r#"("APPLICATION" "PDF" ("NAME" "large.pdf") NIL NIL "BASE64" 3000000 NIL ("ATTACHMENT" ("FILENAME" "large.pdf")))"#,
            r#"("APPLICATION" "OCTET-STREAM" ("NAME" "other.ics") NIL NIL "8BIT" 256) "MIXED")"#
        ),
        encoded.len()
    );
    {
        let mut s = server.lock().unwrap();
        s.inbox().push(common::Msg {
            uid: 42,
            flags: vec![],
            raw,
        });
        s.next_uid = 43;
        s.custom_bodystructure.insert(42, bs);
        s.custom_sections
            .insert((42, "2.1".into()), b"Join us".to_vec());
        s.custom_sections
            .insert((42, "2.2".into()), encoded.into_bytes());
    }
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    sync_inbox(&store, &account, common::TEST_PASSWORD)
        .await
        .unwrap();
    {
        let mut s = server.lock().unwrap();
        s.full_body_fetches = 0;
        s.section_fetches = 0;
    }
    let body = hato_engine::fetch_body_in(&store, &account, common::TEST_PASSWORD, "INBOX", 42)
        .await
        .unwrap();
    assert_eq!(body.text, "Join us");
    assert_eq!(body.raw, headers);
    let parts = store.message_parts(&account, "INBOX", 42).unwrap();
    assert_eq!(parts.len(), 4);
    let cached = |section| {
        store
            .cached_part_data(&account, "INBOX", 42, section)
            .unwrap()
    };
    assert_eq!(cached("2.2").as_deref(), Some(ics.as_bytes()));
    for section in ["1", "3", "4"] {
        assert!(cached(section).is_none());
    }
    let (section, invite) =
        hato_engine::calendar::cached_calendar_invite(&store, &account, "INBOX", 42, &parts)
            .unwrap();
    assert_eq!(section, "2.2");
    assert_eq!(invite.summary, "Café meeting");
    assert_eq!(invite.method, hato_engine::CalendarMethod::Request);
    assert_eq!(invite.raw_ics, ics);
    let s = server.lock().unwrap();
    assert_eq!(s.full_body_fetches, 0);
    assert_eq!(s.section_fetches, 2);
}

#[tokio::test]
async fn truncated_calendar_section_is_never_saved_as_a_complete_file() {
    let (port, server) = common::start().await;
    let mut raw = b"From: me@example.test\r\nSubject: Truncated invite\r\n\
        Message-ID: <short@example.test>\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n"
        .to_vec();
    raw.resize(600 * 1024, b'A');
    let bs = concat!(
        r#"(("TEXT" "PLAIN" NIL NIL NIL "7BIT" 4 1)"#,
        r#"("APPLICATION" "OCTET-STREAM" ("NAME" "invite.ICS") NIL NIL "8BIT" 512)"#,
        r#"("APPLICATION" "PDF" NIL NIL NIL "BASE64" 600000) "MIXED")"#
    );
    {
        let mut s = server.lock().unwrap();
        s.inbox().push(common::Msg {
            uid: 42,
            flags: vec![],
            raw,
        });
        s.next_uid = 43;
        s.custom_bodystructure.insert(42, bs.into());
        s.custom_sections.insert((42, "1".into()), b"Join".to_vec());
        s.custom_sections.insert(
            (42, "2".into()),
            b"BEGIN:VEVENT\nDTSTART:20280101\n".to_vec(),
        );
    }
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    sync_inbox(&store, &account, common::TEST_PASSWORD)
        .await
        .unwrap();
    let body = hato_engine::fetch_body_in(&store, &account, common::TEST_PASSWORD, "INBOX", 42)
        .await
        .unwrap();
    assert_eq!(body.text, "Join");
    let parts = store.message_parts(&account, "INBOX", 42).unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].name, "invite.ICS");
    assert_eq!(server.lock().unwrap().section_fetches, 2);
    assert!(store
        .cached_part_data(&account, "INBOX", 42, "2")
        .unwrap()
        .is_none());
    assert!(
        hato_engine::calendar::cached_calendar_invite(&store, &account, "INBOX", 42, &parts)
            .is_none()
    );
}

#[tokio::test]
async fn oversized_calendar_without_plain_body_stays_on_the_server() {
    let (port, server) = common::start().await;
    let mut raw = b"From: me@example.test\r\nSubject: Year calendar\r\n\
        Message-ID: <year@example.test>\r\nContent-Type: text/calendar\r\n\r\n"
        .to_vec();
    raw.resize(900_000, b'A');
    {
        let mut s = server.lock().unwrap();
        s.inbox().push(common::Msg {
            uid: 42,
            flags: vec![],
            raw,
        });
        s.next_uid = 43;
        s.custom_bodystructure.insert(
            42,
            r#"("TEXT" "CALENDAR" ("NAME" "year.ics") NIL NIL "8BIT" 899800 5000)"#.into(),
        );
    }
    let store = Store::open_in_memory().unwrap();
    let account = store
        .add_account("test", "127.0.0.1", port, "you", Security::PlainLocalOnly)
        .unwrap();
    sync_inbox(&store, &account, common::TEST_PASSWORD)
        .await
        .unwrap();
    server.lock().unwrap().full_body_fetches = 0;
    hato_engine::fetch_body_in(&store, &account, common::TEST_PASSWORD, "INBOX", 42)
        .await
        .unwrap();
    let parts = store.message_parts(&account, "INBOX", 42).unwrap();
    let s = server.lock().unwrap();
    assert_eq!(s.full_body_fetches, 0);
    assert_eq!(s.section_fetches, 0);
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].name, "year.ics");
}
