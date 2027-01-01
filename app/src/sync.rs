//! Background network operations: credentials, IMAP sync, IDLE watchers,
//! loading older mail, server search, on-demand body fetches, and attachment downloads.

use crate::{goa, plain, secrets, unix_now, watch, who, worker, Ui, View};
use adw::prelude::*;
use gtk::gio;
use hato_engine::{flush_outbox, flush_outbox_due, sync_folder, sync_inbox, Account, MessageSummary};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

impl Ui {
    fn account_is_current(&self, account: &Account) -> bool {
        self.store.account(&account.name).ok().flatten().is_some_and(|a| a.id == account.id)
    }

    /// An IDLE notification may arrive while another folder is synchronizing.
    /// Coalesce those notifications and check again after updating the UI.
    pub(crate) fn finish_sync(self: &Rc<Self>) {
        self.syncing.set(false);
        // Folder navigation is independent of background inbox checks. Only
        // fetch the final selection if the user moved through several folders.
        if self.folder_sync_requested.replace(false) {
            let ui = self.clone();
            gtk::glib::idle_add_local_once(move || ui.sync_open_folder());
        }
        if self.sync_requested.replace(false) {
            let ui = self.clone();
            gtk::glib::idle_add_local_once(move || ui.sync_with(false));
        }
    }

    // ----- signing in -----

    /// Calls `then` with what the account signs in with: a token from GNOME
    /// Settings, or its password from this session, the keyring, or (when
    /// `interactive`) a prompt. `None` means there is nothing to sign in with.
    pub(crate) fn credential(
        self: &Rc<Self>,
        account: &Account,
        interactive: bool,
        over: Option<gtk::Widget>,
        then: impl FnOnce(Option<String>) + 'static,
    ) {
        let ui = self.clone();
        let requested = account.clone();
        let then: Box<dyn FnOnce(Option<String>)> = Box::new(move |secret| {
            then(secret.filter(|_| ui.account_is_current(&requested)));
        });
        if account.goa {
            let (host, user, oauth) = (account.host.clone(), account.username.clone(), account.oauth);
            let ui = self.clone();
            worker::run_plain(
                move |_rt| goa::secret(&host, &user, oauth),
                move |result| match result.and_then(|r| r) {
                    Ok(secret) => then(Some(secret)),
                    Err(why) => {
                        if interactive {
                            ui.toast(&why);
                        }
                        then(None);
                    }
                },
            );
            return;
        }
        let cached = self.passwords.borrow().get(&account.name).cloned();
        if let Some(p) = cached {
            then(Some(p));
            return;
        }
        let ui = self.clone();
        let account = account.clone();
        let for_keyring = account.clone();
        let ask = move |then: Box<dyn FnOnce(Option<String>)>| {
            if interactive {
                ui.ask_password(&account, over, then);
            } else {
                then(None);
            }
        };
        if self.settings.borrow().keyring && !self.rejected.borrow().contains(&for_keyring.name) {
            let ui = self.clone();
            let requested = for_keyring.clone();
            let a = for_keyring;
            worker::run_plain(
                move |rt| rt.block_on(secrets::lookup(&a)),
                move |result| match result.and_then(|r| r) {
                    _ if !ui.account_is_current(&requested) => then(None),
                    Ok(Some(p)) => {
                        ui.passwords.borrow_mut().insert(requested.name.clone(), p.clone());
                        then(Some(p));
                    }
                    _ => ask(then),
                },
            );
        } else {
            ask(then);
        }
    }

    /// Asks for a password in a dialog over `over`, or over the main window.
    pub(crate) fn ask_password(
        self: &Rc<Self>,
        account: &Account,
        over: Option<gtk::Widget>,
        then: Box<dyn FnOnce(Option<String>)>,
    ) {
        let keyring = self.settings.borrow().keyring;
        let entry = gtk::PasswordEntry::builder()
            .show_peek_icon(true)
            .activates_default(true)
            .build();
        entry.update_property(&[gtk::accessible::Property::Label("Password")]);
        let dialog = adw::AlertDialog::builder()
            .heading(format!("Password for {}", account.name))
            .body(format!(
                "Signing in as {} on {}. {}",
                account.username,
                account.host,
                if keyring {
                    "The password is kept in your keyring."
                } else {
                    "Hato keeps the password until you close it, and never writes it to disk."
                }
            ))
            .extra_child(&entry)
            .default_response("connect")
            .close_response("cancel")
            .build();
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("connect", "Sign In");
        dialog.set_response_appearance("connect", adw::ResponseAppearance::Suggested);
        // Sign In is available once something has been typed.
        dialog.set_response_enabled("connect", false);
        {
            let dialog = dialog.clone();
            entry.connect_changed(move |e| {
                dialog.set_response_enabled("connect", !e.text().is_empty());
            });
        }
        dialog.set_focus(Some(&entry));
        let ui = self.clone();
        let account = account.clone();
        let then = RefCell::new(Some(then));
        dialog.connect_response(None, move |_, response| {
            let Some(then) = then.borrow_mut().take() else { return };
            let password = entry.text().to_string();
            if response != "connect" || password.is_empty() || !ui.account_is_current(&account) {
                then(None);
                return;
            }
            ui.passwords.borrow_mut().insert(account.name.clone(), password.clone());
            ui.rejected.borrow_mut().remove(&account.name);
            then(Some(password));
        });
        match over {
            Some(widget) => dialog.present(Some(&widget)),
            None => dialog.present(Some(&self.window)),
        }
    }

    /// Persists a password to the desktop keyring only after the server has
    /// accepted it, so a mistyped password never overwrites a saved one.
    pub(crate) fn save_verified_secret(self: &Rc<Self>, account: &Account, secret: &str) {
        if !self.settings.borrow().keyring || account.goa || !self.account_is_current(account) {
            return;
        }
        let (a, p) = (account.clone(), secret.to_string());
        let ui = self.clone();
        worker::run_plain(
            move |rt| rt.block_on(secrets::save(&a, &p)),
            move |r| {
                if r.and_then(|r| r).is_err() {
                    ui.toast("The password could not be saved in the keyring");
                }
            },
        );
    }

    /// Evicts a refused password from the session cache so the user is asked
    /// again next time instead of retrying bad credentials.
    pub(crate) fn mark_sign_in_rejected(&self, account: &Account) {
        hato_engine::close_pooled_sessions(account);
        if !account.goa && self.account_is_current(account) {
            self.passwords.borrow_mut().remove(&account.name);
            self.rejected.borrow_mut().insert(account.name.clone());
        }
    }

    /// Collects what each account signs in with, one at a time. Accounts
    /// with nothing to sign in with are left out.
    #[allow(clippy::type_complexity)]
    pub(crate) fn credentials(
        self: &Rc<Self>,
        mut accounts: Vec<Account>,
        interactive: bool,
        mut have: Vec<(Account, String)>,
        then: Box<dyn FnOnce(Vec<(Account, String)>)>,
    ) {
        if accounts.is_empty() {
            then(have);
            return;
        }
        let account = accounts.remove(0);
        let ui = self.clone();
        let this = account.clone();
        self.credential(&account, interactive, None, move |secret| {
            if let Some(secret) = secret {
                have.push((this, secret));
            }
            ui.credentials(accounts, interactive, have, then);
        });
    }

    // ----- syncing -----

    /// Checks for mail because the user asked.
    pub(crate) fn sync(self: &Rc<Self>) {
        self.sync_with(true);
    }

    /// Syncs with the servers. Queued actions go out first. When not
    /// `interactive` it never asks for anything and stays quiet unless new
    /// mail arrives.
    pub(crate) fn sync_with(self: &Rc<Self>, interactive: bool) {
        let Some(db) = self.db.clone() else {
            if interactive {
                self.toast("Sample mail cannot be synced");
            }
            return;
        };
        if self.syncing.get() {
            if !interactive {
                self.sync_requested.set(true);
            }
            return;
        }
        let mut accounts = self.store.accounts().unwrap_or_default();
        if interactive {
            if let View::Account(name) = &*self.view.borrow() {
                accounts.retain(|a| &a.name == name);
            }
        }
        if accounts.is_empty() {
            if interactive {
                self.toast("There are no accounts to check yet");
            }
            return;
        }
        self.syncing.set(true);
        self.last_check.set(unix_now());
        let ui = self.clone();
        self.credentials(
            accounts,
            interactive,
            Vec::new(),
            Box::new(move |signed_in| {
                if signed_in.is_empty() {
                    ui.finish_sync();
                    return;
                }
                ui.sync_button.set_sensitive(false);
                if interactive {
                    ui.list_title.set_subtitle("Checking for mail…");
                }
                let ui2 = ui.clone();
                worker::run(
                    db,
                    move |store, rt| {
                        signed_in
                            .into_iter()
                            .map(|(account, mut secret)| {
                                // Mail written offline goes out first.
                                let mut out = if interactive {
                                    rt.block_on(flush_outbox(store, &account, &secret))
                                } else {
                                    rt.block_on(flush_outbox_due(store, &account, &secret))
                                };
                                let mut res = rt.block_on(sync_inbox(store, &account, &secret));
                                // If a GNOME Online Accounts credential expired or changed mid-session,
                                // fetch a fresh one from GNOME Online Accounts and retry once.
                                let smtp_rejected = out.as_ref().is_ok_and(|o| o.sign_in_failed);
                                if account.goa && (smtp_rejected || matches!(res, Err(hato_engine::Error::SignIn(_)))) {
                                    hato_engine::close_pooled_sessions(&account);
                                    if let Ok(fresh) = goa::secret(&account.host, &account.username, account.oauth) {
                                        secret = fresh;
                                        if smtp_rejected {
                                            out = out.and_then(|previous| {
                                                let mut retry = rt.block_on(flush_outbox(store, &account, &secret))?;
                                                retry.sent += previous.sent;
                                                retry.refused += previous.refused;
                                                retry.copy_failed += previous.copy_failed;
                                                Ok(retry)
                                            });
                                        }
                                        if matches!(res, Err(hato_engine::Error::SignIn(_))) {
                                            res = rt.block_on(sync_inbox(store, &account, &secret));
                                        }
                                    }
                                }
                                let r = res.map_err(|e| (matches!(e, hato_engine::Error::SignIn(_)), plain(&e)));
                                (account, secret, out.map_err(|e| plain(&e)), r)
                            })
                            .collect::<Vec<_>>()
                    },
                    move |results| {
                        ui2.finish_sync();
                        ui2.sync_button.set_sensitive(true);
                        let mut new = 0;
                        let mut undone = 0;
                        let mut problems: Vec<String> = Vec::new();
                        let mut warnings = Vec::new();
                        let (mut out_sent, mut out_refused) = (0, 0);
                        match results {
                            Ok(results) => {
                                for (account, secret, out, r) in results {
                                    if !ui2.account_is_current(&account) {
                                        continue;
                                    }
                                    let smtp_rejected = out.as_ref().is_ok_and(|o| o.sign_in_failed);
                                    if smtp_rejected {
                                        ui2.mark_sign_in_rejected(&account);
                                        warnings.push(format!("{}: Sign in again to send queued mail", account.name));
                                    }
                                    match out {
                                        Ok(out) => {
                                            out_sent += out.sent;
                                            out_refused += out.refused;
                                            if out.copy_failed > 0 {
                                                warnings.push(format!("{}: Mail sent, but a Sent copy could not be saved", account.name));
                                            }
                                        }
                                        Err(why) => warnings.push(format!("{}: Check the Outbox before retrying. {why}", account.name)),
                                    }
                                    match r {
                                        Ok(r) => {
                                            new += r.added;
                                            undone += r.actions_failed;
                                            for warning in r.warnings {
                                                warnings.push(format!("{}: {warning}", account.name));
                                            }
                                            if !smtp_rejected {
                                                ui2.save_verified_secret(&account, &secret);
                                                ui2.watch(&account, secret);
                                            }
                                        }
                                        Err((sign_in, why)) => {
                                            if sign_in {
                                                ui2.mark_sign_in_rejected(&account);
                                            }
                                            problems.push(format!("{}: {why}", account.name));
                                        }
                                    }
                                }
                            }
                            Err(why) => problems.push(why),
                        }
                        ui2.rebuild_nav();
                        if new > 0 {
                            ui2.notify(new);
                        }
                        if out_refused > 0 {
                            ui2.toast("Check delivery in the Outbox and Sent before retrying");
                        } else if warnings.is_empty() && out_sent == 1 {
                            ui2.toast("The message waiting in the Outbox was sent");
                        } else if warnings.is_empty() && out_sent > 1 {
                            ui2.toast(&format!("{out_sent} messages waiting in the Outbox were sent"));
                        }
                        if undone > 0 {
                            ui2.toast(&format!("{undone} changes could not be applied. Check the affected folders"));
                        }
                        if let Some(warning) = warnings.first() {
                            ui2.toast(warning);
                        }
                        if let Some(p) = problems.first() {
                            if interactive {
                                ui2.toast(p);
                            }
                            return;
                        }
                        if (!interactive && new == 0) || out_sent > 0 || out_refused > 0 || undone > 0 || !warnings.is_empty() {
                            return;
                        }
                        if new == 1 {
                            ui2.toast("1 new message");
                        } else if new > 1 {
                            ui2.toast(&format!("{new} new messages"));
                        } else {
                            ui2.toast("Up to date");
                        }
                    },
                );
            }),
        );
    }

    /// Starts instant delivery for an account that has just signed in.
    pub(crate) fn watch(&self, account: &Account, secret: String) {
        if self.db.is_none() {
            return;
        }
        let mut watching = self.watching.borrow_mut();
        let running = watching.get(&account.name).map(|w| w.is_running()).unwrap_or(false);
        if !running {
            if let Some(watcher) = watch::start(account.clone(), secret, self.changed.clone()) {
                watching.insert(account.name.clone(), watcher);
            }
        }
    }

    /// Stops instant delivery for an account that is being removed.
    pub(crate) fn unwatch(&self, name: &str) {
        if let Some(watcher) = self.watching.borrow_mut().remove(name) {
            watcher.stop();
        }
    }

    /// Brings the folder being looked at in step with the server.
    pub(crate) fn sync_open_folder(self: &Rc<Self>) {
        let View::Folder(name, folder) = self.view.borrow().clone() else { return };
        if self.syncing.get() {
            self.folder_sync_requested.set(true);
            return;
        }
        let (Some(db), Ok(Some(account))) = (self.db.clone(), self.store.account(&name)) else { return };
        self.syncing.set(true);
        let ui = self.clone();
        self.credential(&account.clone(), true, None, move |secret| {
            let Some(secret) = secret else {
                ui.finish_sync();
                return;
            };
            ui.sync_button.set_sensitive(false);
            ui.list_title.set_subtitle("Checking…");
            let ui2 = ui.clone();
            let wanted = View::Folder(name, folder.clone());
            let acct = account.clone();
            let secret_copy = secret.clone();
            worker::run(
                db,
                move |store, rt| {
                    // Changes made elsewhere go out first, so mail just moved
                    // here is here.
                    let explain = |e| (matches!(e, hato_engine::Error::SignIn(_)), plain(&e));
                    let mut warnings = Vec::new();
                    if store.pending_count(&account).map_err(explain)? > 0 {
                        let report = rt.block_on(sync_inbox(store, &account, &secret)).map_err(explain)?;
                        warnings.extend(report.warnings);
                        if report.actions_failed > 0 {
                            warnings.push("Some changes could not be applied. Check the affected folders".into());
                        }
                    }
                    let report = rt.block_on(sync_folder(store, &account, &secret, &folder)).map_err(explain)?;
                    warnings.extend(report.warnings);
                    Ok::<_, (bool, String)>(warnings)
                },
                move |result| {
                    ui2.finish_sync();
                    ui2.sync_button.set_sensitive(true);
                    match result {
                        Ok(Ok(warnings)) => {
                            ui2.save_verified_secret(&acct, &secret_copy);
                            if let Some(warning) = warnings.first() {
                                ui2.toast(warning);
                            }
                        }
                        Ok(Err((sign_in, why))) => {
                            if sign_in {
                                ui2.mark_sign_in_rejected(&acct);
                            }
                            ui2.toast(&why);
                        }
                        Err(why) => ui2.toast(&why),
                    }
                    if *ui2.view.borrow() == wanted {
                        ui2.refresh();
                    }
                },
            );
        });
    }

    /// Tells the desktop about new mail when Hato is not the window in front.
    pub(crate) fn notify(&self, new: u32) {
        if !self.settings.borrow().notify || self.window.is_active() {
            return;
        }
        let newest = self.store.all_inboxes(1).unwrap_or_default();
        let note = match (new, newest.first()) {
            (1, Some(m)) => {
                let n = gio::Notification::new(who(m));
                n.set_body(Some(&m.subject));
                n
            }
            _ => {
                let n = gio::Notification::new(&format!("{new} new messages"));
                if let Some(m) = newest.first() {
                    n.set_body(Some(&format!("Newest from {}", who(m))));
                }
                n
            }
        };
        note.set_default_action("app.show");
        self.app.send_notification(Some("new-mail"), &note);
    }


    /// The folders in view of which only the newer part has been brought in.
    pub(crate) fn partial_folders(&self) -> Vec<(Account, String)> {
        let accounts = self.store.accounts().unwrap_or_default();
        let wanted: Vec<(Account, String)> = match &*self.view.borrow() {
            View::AllInboxes => accounts.into_iter().map(|a| (a, "INBOX".to_string())).collect(),
            View::Account(name) => accounts.into_iter().filter(|a| &a.name == name).map(|a| (a, "INBOX".to_string())).collect(),
            View::Folder(name, folder) => {
                accounts.into_iter().filter(|a| &a.name == name).map(|a| (a, folder.clone())).collect()
            }
            _ => Vec::new(),
        };
        wanted
            .into_iter()
            .filter(|(a, folder)| {
                self.store
                    .folders(a)
                    .map(|f| f.iter().any(|f| &f.name == folder && f.partial))
                    .unwrap_or(false)
            })
            .collect()
    }

    /// Brings in the next thousand older messages of the folders in view.
    pub(crate) fn load_older(self: &Rc<Self>) {
        if self.syncing.get() {
            return;
        }
        let Some(db) = self.db.clone() else { return };
        let targets = self.partial_folders();
        let accounts: Vec<Account> = targets.iter().map(|t| t.0.clone()).collect();
        self.syncing.set(true);
        let ui = self.clone();
        self.credentials(
            accounts,
            true,
            Vec::new(),
            Box::new(move |signed_in| {
                if signed_in.is_empty() {
                    ui.finish_sync();
                    return;
                }
                ui.sync_button.set_sensitive(false);
                ui.older_button.set_sensitive(false);
                ui.older_button.set_label("Loading…");
                let ui2 = ui.clone();
                worker::run(
                    db,
                    move |store, rt| {
                        let mut added = 0;
                        let mut problem = None;
                        let mut verified: Vec<(Account, String)> = Vec::new();
                        let mut rejected: Vec<Account> = Vec::new();
                        for (account, secret) in signed_in {
                            for (_, folder) in targets.iter().filter(|t| t.0.name == account.name) {
                                match rt.block_on(hato_engine::load_older(store, &account, &secret, folder, 1000)) {
                                    Ok(n) => {
                                        added += n;
                                        verified.push((account.clone(), secret.clone()));
                                    }
                                    Err(e) => {
                                        if matches!(e, hato_engine::Error::SignIn(_)) {
                                            rejected.push(account.clone());
                                        }
                                        problem = Some(plain(&e));
                                    }
                                }
                            }
                        }
                        (added, problem, verified, rejected)
                    },
                    move |result| {
                        ui2.finish_sync();
                        ui2.sync_button.set_sensitive(true);
                        ui2.older_button.set_sensitive(true);
                        ui2.older_button.set_label("Load Older Mail");
                        match result {
                            Ok((added, problem, verified, rejected)) => {
                                for (a, s) in verified {
                                    ui2.save_verified_secret(&a, &s);
                                }
                                for a in rejected {
                                    ui2.mark_sign_in_rejected(&a);
                                }
                                if added > 0 {
                                    ui2.list_limit.set(ui2.list_limit.get().saturating_add(added.max(1000)));
                                }
                                ui2.refresh();
                                match (added, problem) {
                                    (_, Some(why)) => ui2.toast(&why),
                                    (0, None) => ui2.toast("There is no older mail"),
                                    (n, None) => ui2.toast(&format!("{n} older messages loaded")),
                                }
                            }
                            Err(why) => {
                                ui2.refresh();
                                ui2.toast(&why);
                            }
                        }
                    },
                );
            }),
        );
    }

    /// Searches the server via IMAP `UID SEARCH` for mail beyond the local window.
    pub(crate) fn search_on_server(self: &Rc<Self>) {
        let Some(db) = self.db.clone() else { return };
        let query = self.search.borrow().trim().to_string();
        if query.is_empty() || self.busy.get() {
            return;
        }
        let view = self.view.borrow().clone();
        let targets: Vec<(Account, String)> = match &view {
            View::Folder(name, folder) => self
                .store
                .account(name)
                .ok()
                .flatten()
                .map(|a| vec![(a, folder.clone())])
                .unwrap_or_default(),
            View::Account(name) => self
                .store
                .account(name)
                .ok()
                .flatten()
                .map(|a| vec![(a, "INBOX".to_string())])
                .unwrap_or_default(),
            View::AllInboxes | View::Vips | View::RemindMe | View::Today | View::Unread | View::Flagged => self
                .store
                .accounts()
                .unwrap_or_default()
                .into_iter()
                .map(|a| (a, "INBOX".to_string()))
                .collect(),
            View::Drafts | View::Outbox => Vec::new(),
        };
        if targets.is_empty() {
            return;
        }
        let accounts: Vec<Account> = targets.iter().map(|(a, _)| a.clone()).collect();
        let folders: HashMap<String, String> = targets.into_iter().map(|(a, f)| (a.name, f)).collect();
        self.busy.set(true);
        self.server_search_button.set_sensitive(false);
        self.server_search_button.set_label("Searching Server…");
        let ui = self.clone();
        self.credentials(
            accounts,
            true,
            Vec::new(),
            Box::new(move |signed_in| {
                if signed_in.is_empty() {
                    ui.busy.set(false);
                    ui.server_search_button.set_sensitive(true);
                    ui.server_search_button.set_label("Search Server");
                    return;
                }
                let ui2 = ui.clone();
                let query2 = query.clone();
                worker::run(
                    db,
                    move |store, rt| {
                        let mut found = Vec::new();
                        let mut problem: Option<String> = None;
                        let mut verified: Vec<(Account, String)> = Vec::new();
                        let mut rejected: Vec<Account> = Vec::new();
                        for (account, secret) in signed_in {
                            let folder = folders
                                .get(&account.name)
                                .cloned()
                                .unwrap_or_else(|| "INBOX".to_string());
                            match rt.block_on(hato_engine::search_server(
                                store, &account, &secret, &folder, &query2, 100,
                            )) {
                                Ok(mut items) => {
                                    verified.push((account, secret));
                                    found.append(&mut items);
                                }
                                Err(e) => {
                                    if matches!(e, hato_engine::Error::SignIn(_)) {
                                        rejected.push(account);
                                    }
                                    problem = Some(plain(&e));
                                }
                            }
                        }
                        (found, problem, verified, rejected)
                    },
                    move |result| {
                        ui2.busy.set(false);
                        ui2.server_search_button.set_sensitive(true);
                        ui2.server_search_button.set_label("Search Server");
                        match result {
                            Ok((found, problem, verified, rejected)) => {
                                for (a, s) in verified {
                                    ui2.save_verified_secret(&a, &s);
                                }
                                for a in rejected {
                                    ui2.mark_sign_in_rejected(&a);
                                }
                                let count = found.len();
                                *ui2.remote_results.borrow_mut() = (query, found);
                                ui2.refresh();
                                match (count, problem) {
                                    (_, Some(why)) if count == 0 => ui2.toast(&why),
                                    (0, None) => ui2.toast("No matches found on the server"),
                                    (1, _) => ui2.toast("Found 1 match on the server"),
                                    (n, _) => ui2.toast(&format!("Found {n} matches on the server")),
                                }
                            }
                            Err(why) => ui2.toast(&why),
                        }
                    },
                );
            }),
        );
    }


    /// Downloads a message that sync left for later (large ones are), then
    /// shows it if it is still the one being looked at.
    pub(crate) fn fetch_current(self: &Rc<Self>, m: MessageSummary) {
        let (Some(db), Ok(Some(account))) = (self.db.clone(), self.store.account(&m.account)) else {
            self.body.set_label("This message has not been downloaded.");
            return;
        };
        let ui = self.clone();
        self.credential(&account.clone(), false, None, move |secret| {
            let Some(secret) = secret else {
                ui.body.set_label("This message has not been downloaded yet. Press Check for Mail to sign in, then open it again.");
                return;
            };
            let ui2 = ui.clone();
            let (folder, uid) = (m.folder.clone(), m.uid);
            worker::run(
                db,
                move |store, rt| {
                    rt.block_on(hato_engine::fetch_body_in(store, &account, &secret, &folder, uid)).map(|_| ()).map_err(|e| plain(&e))
                },
                move |result| {
                    let same = ui2.current.borrow().as_ref()
                        .is_some_and(|c| crate::msg_key(c) == crate::msg_key(&m));
                    if !same {
                        return;
                    }
                    match result {
                        // Never recursively refetch a vanished or replaced hit.
                        Ok(Ok(())) if ui2.body_of(&m).is_some() => ui2.show_message(),
                        Ok(Ok(())) => {
                            ui2.body.set_label("This message changed. Check for mail and reopen it.");
                            ui2.refresh();
                        }
                        Ok(Err(why)) | Err(why) => ui2.body.set_label(&format!("This message could not be downloaded. {why}.")),
                    }
                },
            );
        });
    }

    pub(crate) fn present_save_dialog(self: &Rc<Self>, name: &str, data: Vec<u8>) {
        let dialog = gtk::FileDialog::builder().title("Save Attachment").initial_name(name).modal(true).build();
        let ui = self.clone();
        dialog.save(Some(&self.window), gio::Cancellable::NONE, move |result| {
            let Ok(file) = result else { return };
            let saved = file.replace_contents(
                &data,
                None,
                false,
                gio::FileCreateFlags::REPLACE_DESTINATION,
                gio::Cancellable::NONE,
            );
            let shown = file.basename().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            match saved {
                Ok(_) => ui.toast(&format!("Saved {shown}")),
                Err(e) => ui.toast(&format!("{shown} could not be saved: {}", e.message())),
            }
        });
    }

    pub(crate) fn save_attachment(self: &Rc<Self>, m: &MessageSummary, index: usize, name: &str) {
        let Some(data) = self.body_of(m).and_then(|b| hato_engine::attachment_data(&b.raw, index)) else {
            self.toast("That file could not be read from the message");
            return;
        };
        self.present_save_dialog(name, data);
    }

    pub(crate) fn save_remote_attachment(self: &Rc<Self>, m: &MessageSummary, section: &str, name: &str) {
        let (Some(db), Ok(Some(account))) = (self.db.clone(), self.store.account(&m.account)) else {
            self.toast("That attachment could not be downloaded");
            return;
        };
        if let Ok(Some(cached)) = self.store.cached_part_of(m, section) {
            self.present_save_dialog(name, cached);
            return;
        }
        let ui = self.clone();
        let section = section.to_string();
        let message = m.clone();
        let name = name.to_string();
        self.credential(&account.clone(), false, None, move |secret| {
            let Some(secret) = secret else {
                ui.toast("Sign in first to download this attachment");
                return;
            };
            ui.toast(&format!("Downloading {name}…"));
            let ui2 = ui.clone();
            let save_name = name.clone();
            worker::run(
                db,
                move |store, rt| rt.block_on(download_part(store, &account, &secret, &message, &section)),
                move |result| match result {
                    Ok(Ok(data)) => ui2.present_save_dialog(&save_name, data),
                    Ok(Err(why)) | Err(why) => ui2.toast(&format!("{save_name} could not be downloaded: {why}")),
                },
            );
        });
    }

    /// Saves every attachment of `m` (either already in `body.raw` or deferred
    /// via `BODYSTRUCTURE`) into a user-selected folder with collision-safe names.
    pub(crate) fn save_all_attachments(self: &Rc<Self>, m: &MessageSummary) {
        let Some(body) = self.body_of(m) else {
            self.toast("Reopen the message before saving attachments");
            return;
        };
        // Give deferred sections precedence over the header-only MIME shell.
        // Save cached bytes without prompting for credentials or using IMAP.
        if let Ok(files) = crate::compose::original_files(&self.store, m, &body.raw) {
            if files.is_empty() {
                self.toast("This message has no attachments to save");
                return;
            }
            let files: Vec<_> = files.into_iter().map(|file| (file.name, file.data)).collect();
            let dialog = gtk::FileDialog::builder()
                .title("Save All Attachments")
                .modal(true)
                .build();
            let ui = self.clone();
            dialog.select_folder(Some(&self.window), gio::Cancellable::NONE, move |result| {
                let Ok(dir) = result else { return };
                let (saved, failed) = write_files_to_folder(&dir, &files);
                report_bulk_save(&ui, saved, failed);
            });
            return;
        }

        // Deferred BODYSTRUCTURE attachments: choose folder first, then download missing parts.
        let (Some(db), Ok(Some(account))) = (self.db.clone(), self.store.account(&m.account)) else {
            self.toast("Attachments could not be read from this message");
            return;
        };
        let remote_parts = self
            .store
            .message_parts(&account, &m.folder, m.uid)
            .unwrap_or_default();
        if remote_parts.is_empty() {
            self.toast("Attachments could not be read from this message");
            return;
        }
        let dialog = gtk::FileDialog::builder()
            .title("Save All Attachments")
            .modal(true)
            .build();
        let ui = self.clone();
        let message = m.clone();
        dialog.select_folder(Some(&self.window), gio::Cancellable::NONE, move |result| {
            let Ok(dir) = result else { return };
            let ui2 = ui.clone();
            let parts = remote_parts;
            ui.credential(&account.clone(), false, None, move |secret| {
                let Some(secret) = secret else {
                    ui2.toast("Sign in first to download attachments");
                    return;
                };
                ui2.toast(&format!("Downloading {} attachments…", parts.len()));
                let ui3 = ui2.clone();
                worker::run(
                    db,
                    move |store, rt| {
                        let mut out = Vec::with_capacity(parts.len());
                        for p in parts {
                            let data = rt.block_on(download_part(store, &account, &secret, &message, &p.section))?;
                            out.push((p.name, data));
                        }
                        Ok::<_, String>(out)
                    },
                    move |res| match res {
                        Ok(Ok(files)) => {
                            let (saved, failed) = write_files_to_folder(&dir, &files);
                            report_bulk_save(&ui3, saved, failed);
                        }
                        Ok(Err(why)) | Err(why) => {
                            ui3.toast(&format!("Attachments could not be downloaded: {why}"))
                        }
                    },
                );
            });
        });
    }
}

/// The message may change during either the folder chooser or the download.
async fn download_part(
    store: &hato_engine::Store,
    account: &Account,
    secret: &str,
    message: &MessageSummary,
    section: &str,
) -> Result<Vec<u8>, String> {
    let check = || {
        if store.is_current_message(message).map_err(|e| plain(&e))? {
            Ok(())
        } else {
            Err("The message changed. Reopen it and try again.".to_string())
        }
    };
    check()?;
    let data = hato_engine::fetch_attachment_in(
        store, account, secret, &message.folder, message.uid, section,
    ).await.map_err(|e| plain(&e))?;
    check()?;
    Ok(data)
}

/// Produces a safe, unique filename inside a folder, appending ` (2)`, ` (3)`
/// before the extension if needed.
pub(crate) fn unique_file_name(used: &mut std::collections::HashSet<String>, raw_name: &str) -> String {
    let base_name = raw_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
        .trim_start_matches('.');
    let clean = if base_name.is_empty() { "attachment" } else { base_name };
    let key = clean.to_ascii_lowercase();
    if used.insert(key) {
        return clean.to_string();
    }
    let (stem, ext) = match clean.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s, Some(e)),
        _ => (clean, None),
    };
    let mut n = 2u32;
    loop {
        let candidate = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        if used.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
        n += 1;
    }
}

fn write_files_to_folder(dir: &gio::File, files: &[(String, Vec<u8>)]) -> (usize, usize) {
    let mut used = std::collections::HashSet::new();
    let mut saved = 0usize;
    let mut failed = 0usize;
    for (name, data) in files {
        // Reserve the name with exclusive creation. A separate existence
        // check lets simultaneous Save All operations overwrite one another.
        loop {
            let dest = dir.child(unique_file_name(&mut used, name));
            let stream = match dest.create(gio::FileCreateFlags::PRIVATE, gio::Cancellable::NONE) {
                Ok(stream) => stream,
                Err(e) if e.matches(gio::IOErrorEnum::Exists) => continue,
                Err(_) => {
                    failed += 1;
                    break;
                }
            };
            let written = stream.write_all(data, gio::Cancellable::NONE);
            let closed = stream.close(gio::Cancellable::NONE);
            if matches!(written, Ok((n, None)) if n == data.len()) && closed.is_ok() {
                saved += 1;
            } else {
                let _ = dest.delete(gio::Cancellable::NONE);
                failed += 1;
            }
            break;
        }
    }
    (saved, failed)
}

fn report_bulk_save(ui: &Rc<Ui>, saved: usize, failed: usize) {
    let msg = match (saved, failed) {
        (0, _) => "Attachments could not be saved".to_string(),
        (1, 0) => "Saved 1 attachment".to_string(),
        (n, 0) => format!("Saved {n} attachments"),
        (n, f) => format!("Saved {n} attachments ({f} could not be saved)"),
    };
    ui.toast(&msg);
}

#[cfg(test)]
mod tests {
    use super::unique_file_name;
    use std::collections::HashSet;

    #[test]
    fn unique_file_name_deduplicates_and_strips_paths() {
        let mut used = HashSet::new();
        assert_eq!(unique_file_name(&mut used, "../report.pdf"), "report.pdf");
        assert_eq!(unique_file_name(&mut used, "REPORT.PDF"), "REPORT (2).PDF");
        assert_eq!(unique_file_name(&mut used, "report.pdf"), "report (3).pdf");
        assert_eq!(unique_file_name(&mut used, "README"), "README");
        assert_eq!(unique_file_name(&mut used, "README"), "README (2)");
        assert_eq!(unique_file_name(&mut used, "..."), "attachment");
    }

    #[test]
    fn simultaneous_bulk_exports_never_replace_each_other() {
        let dir = std::env::temp_dir().join(format!("hato-save-{}", gtk::glib::uuid_string_random()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("Notes.txt"), b"original").unwrap();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|threads| {
            for n in 0..8u8 {
                let sync = &barrier;
                let path = &dir;
                threads.spawn(move || {
                    let out = gtk::gio::File::for_path(path);
                    sync.wait();
                    let files = [("Notes.txt".into(), vec![n; 1024])];
                    assert_eq!(super::write_files_to_folder(&out, &files), (1, 0));
                });
            }
        });
        let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap()
            .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
            .collect();
        std::fs::remove_dir_all(&dir).unwrap();
        files.sort();
        let mut expected: Vec<_> = (0..8u8).map(|n| vec![n; 1024]).collect();
        expected.push(b"original".to_vec());
        assert_eq!(files.len(), expected.len());
        assert_eq!(files, expected);
    }
}
