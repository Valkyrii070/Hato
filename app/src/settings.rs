//! The few choices Hato remembers, kept in a small file in the user's
//! configuration folder.

use gtk::glib;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// Show each conversation as one row in the list.
    pub conversations: bool,
    /// Check for mail this often. 0 means only when asked.
    pub check_minutes: u32,
    /// Show a notification when new mail arrives while Hato is in the background.
    pub notify: bool,
    /// Load pictures from the internet in messages without asking.
    pub remote_images: bool,
    /// Keep passwords in the desktop's keyring.
    pub keyring: bool,
    /// Seconds to wait before sending a message so the user can Undo. 0 sends immediately.
    pub undo_send_seconds: u32,
    path: Option<PathBuf>,
}

const GROUP: &str = "hato";

impl Settings {
    fn defaults(path: Option<PathBuf>) -> Settings {
        Settings {
            conversations: true,
            check_minutes: 10,
            notify: true,
            remote_images: false,
            keyring: true,
            undo_send_seconds: 5,
            path,
        }
    }

    /// Settings that are never written to disk, for the sample mail.
    pub fn temporary() -> Settings {
        Settings::defaults(None)
    }

    pub fn load() -> Settings {
        let path = std::env::var_os("HATO_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| glib::user_config_dir().join("hato").join("settings.ini"));
        let mut s = Settings::defaults(Some(path.clone()));
        let file = glib::KeyFile::new();
        if file.load_from_file(&path, glib::KeyFileFlags::NONE).is_ok() {
            let flag = |key: &str, default: bool| file.boolean(GROUP, key).unwrap_or(default);
            s.conversations = flag("conversations", s.conversations);
            s.notify = flag("notify", s.notify);
            s.remote_images = flag("remote-images", s.remote_images);
            s.keyring = flag("keyring", s.keyring);
            if let Ok(n) = file.integer(GROUP, "check-minutes") {
                s.check_minutes = n.clamp(0, 240) as u32;
            }
            if let Ok(n) = file.integer(GROUP, "undo-send-seconds") {
                s.undo_send_seconds = n.clamp(0, 30) as u32;
            }
        }
        s
    }

    pub fn save(&self) {
        let Some(path) = &self.path else { return };
        let file = glib::KeyFile::new();
        file.set_boolean(GROUP, "conversations", self.conversations);
        file.set_boolean(GROUP, "notify", self.notify);
        file.set_boolean(GROUP, "remote-images", self.remote_images);
        file.set_boolean(GROUP, "keyring", self.keyring);
        file.set_integer(GROUP, "check-minutes", self.check_minutes as i32);
        file.set_integer(GROUP, "undo-send-seconds", self.undo_send_seconds as i32);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = file.save_to_file(path) {
            eprintln!("hato: could not save settings: {e}");
        }
    }
}
