//! A stand-in for GNOME Online Accounts, for testing Hato's Google sign-in
//! path without a Google account. It offers one account whose access token
//! is the one the engine's test mail servers accept.
//!
//!   dbus-run-session -- sh -c 'cargo run --example mock_goa & cargo run'
//!
//! Never run this in your normal desktop session: it would take the place
//! of the real Online Accounts service until it is stopped.

use gtk::gio::prelude::*;
use gtk::{gio, glib};
use std::collections::HashMap;

const GOOGLE_PATH: &str = "/org/gnome/OnlineAccounts/Accounts/account_1";
const IMAP_PATH: &str = "/org/gnome/OnlineAccounts/Accounts/account_2";
const XML: &str = r#"<node>
  <interface name="org.freedesktop.DBus.ObjectManager">
    <method name="GetManagedObjects"><arg type="a{oa{sa{sv}}}" direction="out"/></method>
  </interface>
  <interface name="org.gnome.OnlineAccounts.Account">
    <method name="EnsureCredentials"><arg type="i" direction="out"/></method>
  </interface>
  <interface name="org.gnome.OnlineAccounts.OAuth2Based">
    <method name="GetAccessToken"><arg type="s" direction="out"/><arg type="i" direction="out"/></method>
  </interface>
  <interface name="org.gnome.OnlineAccounts.PasswordBased">
    <method name="GetPassword"><arg type="s" direction="in"/><arg type="s" direction="out"/></method>
  </interface>
</node>"#;

fn main() {
    let imap = std::env::var("HATO_TEST_IMAP_PORT").unwrap_or_else(|_| "14143".into());
    let smtp = std::env::var("HATO_TEST_SMTP_PORT").unwrap_or_else(|_| "14025".into());
    let node = gio::DBusNodeInfo::for_xml(XML).expect("the interface description is valid");
    let main_loop = glib::MainLoop::new(None, false);
    let _owner = gio::bus_own_name(
        gio::BusType::Session,
        "org.gnome.OnlineAccounts",
        gio::BusNameOwnerFlags::NONE,
        move |conn, _| {
            let manager = node.lookup_interface("org.freedesktop.DBus.ObjectManager").unwrap();
            let (imap, smtp) = (imap.clone(), smtp.clone());
            conn.register_object("/org/gnome/OnlineAccounts", &manager)
                .method_call(move |_, _, _, _, _, _, invocation| {
                    let google_account: HashMap<String, glib::Variant> = HashMap::from([
                        ("ProviderName".to_string(), "Google".to_variant()),
                        ("MailDisabled".to_string(), false.to_variant()),
                    ]);
                    let google_mail: HashMap<String, glib::Variant> = HashMap::from([
                        ("EmailAddress".to_string(), "you@example.test".to_variant()),
                        ("Name".to_string(), "You".to_variant()),
                        ("ImapHost".to_string(), format!("127.0.0.1:{imap}").to_variant()),
                        ("ImapUserName".to_string(), "you".to_variant()),
                        ("ImapUseSsl".to_string(), true.to_variant()),
                        ("SmtpHost".to_string(), format!("127.0.0.1:{smtp}").to_variant()),
                        ("SmtpUseSsl".to_string(), false.to_variant()),
                    ]);
                    let google_ifaces: HashMap<String, HashMap<String, glib::Variant>> = HashMap::from([
                        ("org.gnome.OnlineAccounts.Account".to_string(), google_account),
                        ("org.gnome.OnlineAccounts.Mail".to_string(), google_mail),
                        ("org.gnome.OnlineAccounts.OAuth2Based".to_string(), HashMap::new()),
                    ]);

                    let imap_account: HashMap<String, glib::Variant> = HashMap::from([
                        ("ProviderName".to_string(), "IMAP and SMTP".to_string().to_variant()),
                        ("MailDisabled".to_string(), false.to_variant()),
                    ]);
                    let imap_mail: HashMap<String, glib::Variant> = HashMap::from([
                        ("EmailAddress".to_string(), "icloud@example.test".to_variant()),
                        ("Name".to_string(), "You".to_variant()),
                        ("ImapHost".to_string(), format!("127.0.0.1:{imap}").to_variant()),
                        ("ImapUserName".to_string(), "icloud".to_variant()),
                        ("ImapUseSsl".to_string(), false.to_variant()),
                        ("SmtpHost".to_string(), format!("127.0.0.1:{smtp}").to_variant()),
                        ("SmtpUseSsl".to_string(), false.to_variant()),
                    ]);
                    let imap_ifaces: HashMap<String, HashMap<String, glib::Variant>> = HashMap::from([
                        ("org.gnome.OnlineAccounts.Account".to_string(), imap_account),
                        ("org.gnome.OnlineAccounts.Mail".to_string(), imap_mail),
                        ("org.gnome.OnlineAccounts.PasswordBased".to_string(), HashMap::new()),
                    ]);

                    let p1 = glib::variant::ObjectPath::try_from(GOOGLE_PATH.to_string()).unwrap();
                    let p2 = glib::variant::ObjectPath::try_from(IMAP_PATH.to_string()).unwrap();
                    let objects = HashMap::from([(p1, google_ifaces), (p2, imap_ifaces)]);
                    invocation.return_value(Some(&(objects,).to_variant()));
                })
                .build()
                .expect("the manager object registers");
            for name in ["org.gnome.OnlineAccounts.Account", "org.gnome.OnlineAccounts.OAuth2Based"] {
                let info = node.lookup_interface(name).unwrap();
                conn.register_object(GOOGLE_PATH, &info)
                    .method_call(move |_, _, _, _, method, _, invocation| match method {
                        "GetAccessToken" => {
                            println!("mock_goa: a token was asked for");
                            invocation.return_value(Some(&("test-token", 3600i32).to_variant()))
                        }
                        _ => invocation.return_value(Some(&(3600i32,).to_variant())),
                    })
                    .build()
                    .expect("the account object registers");
            }
            for name in ["org.gnome.OnlineAccounts.Account", "org.gnome.OnlineAccounts.PasswordBased"] {
                let info = node.lookup_interface(name).unwrap();
                conn.register_object(IMAP_PATH, &info)
                    .method_call(move |_, _, _, _, method, _, invocation| match method {
                        "GetPassword" => {
                            println!("mock_goa: a password was asked for");
                            invocation.return_value(Some(&("test-password",).to_variant()))
                        }
                        _ => invocation.return_value(Some(&(3600i32,).to_variant())),
                    })
                    .build()
                    .expect("the password account object registers");
            }
        },
        |_, _| println!("mock_goa: ready"),
        |_, _| eprintln!("mock_goa: could not take the name"),
    );
    main_loop.run();
}
