# Hato Live Account Verification Checklist (iCloud & Gmail)

Use this checklist when daily-driving Hato against real **iCloud Mail** and **Gmail** accounts on a GNOME desktop.

## 1. GNOME Online Accounts (Zero-Password Setup)
- [ ] **Google / Gmail:** Sign in under **GNOME Settings → Online Accounts → Google** (with Mail enabled). Open Hato → **Add an Account** → verify Google appears under **GNOME Online Accounts** → click **Use**.
- [ ] **Microsoft / Outlook:** Sign in under **GNOME Settings → Online Accounts → Microsoft 365** → verify it appears in Hato and connects via OAuth2.
- [ ] **iCloud via GNOME Settings (optional password-free path):** Add an **IMAP and SMTP** account in **GNOME Settings → Online Accounts** (`imap.mail.me.com:993`, `smtp.mail.me.com:587`, app-specific password) → press **Refresh** in Hato's Add Account dialog → verify it appears as **iCloud · IMAP via GNOME** and connects with 1 click.
- [ ] **iCloud direct fallback:** Choose **iCloud** under *Or sign in directly* with an Apple app-specific password; confirm password is saved in GNOME Keyring (and never written to Hato's SQLite DB).

## 2. Sync, Folders & Push Delivery
- [ ] Confirm `All Inboxes` merges iCloud and Gmail cleanly by date with blue (iCloud) and green (Gmail) account dots.
- [ ] Confirm Gmail's `[Gmail]/All Mail` maps to **Archive**, `[Gmail]/Sent Mail` maps to **Sent**, `[Gmail]/Spam` maps to **Junk**, `[Gmail]/Starred` is not duplicated, and `[Gmail]/Important` shows cleanly as **Important**.
- [ ] Send yourself a test message to both iCloud and Gmail; confirm IMAP IDLE delivers it promptly and fires a GNOME desktop notification.
- [ ] Send an email from Gmail and confirm **only one copy** appears in Sent (no duplicates).
- [ ] Send an email from iCloud and confirm a copy is saved in Sent Messages.

## 3. Daily-Driver Workflows
- [ ] **From Aliases & Reply-To:** Add an iCloud alias / Hide My Email address or Gmail "Send mail as" address under **Preferences → Accounts → Aliases**. Verify it appears in Compose's **From** dropdown, auto-selects when replying to mail sent to that alias, and delivers with the expected `From` and `Reply-To` headers.
- [ ] **Compose Rich Features:** Test Bold/Italic/Underline (`Ctrl+B`/`I`/`U`), **Insert Link** (`Ctrl+K`), **Bulleted List** (`Ctrl+Shift+L`), drag-and-drop attachments, and **Clipboard Image Paste** (`Ctrl+V`).
- [ ] **Undo Send & Send Later:** Verify Undo Send cancels cleanly and restores the draft; verify **Send later** queues in Outbox with a scheduled timestamp and delivers once the time arrives.
- [ ] **Calendar Invitations:** Open an `.ics` invite from iCloud Calendar or Google Calendar; confirm the inline card displays date/time/location and **Accept / Maybe / Decline** sends a valid RFC 6047 iTIP reply.
- [ ] **Smart Mailboxes & Hygiene:** Pin a sender to **VIPs**, set a **Remind Me** reminder (confirm one-shot desktop notification fires when due), test **Always for Sender** remote images + Preferences management, test **List-Unsubscribe**, **Save All Attachments**, and **View Message Source…**.
- [ ] **OS `mailto:` Handler:** Set Hato as default mail app in GNOME Settings (or run `hato "mailto:test@example.com?subject=Hello"`) and verify Compose opens pre-filled both on cold start and when Hato is already running.
