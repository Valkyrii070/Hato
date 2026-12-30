//! Passwords in the desktop's keyring (GNOME Keyring, through the Secret
//! Service). Hato never writes a password to a file of its own.

use hato_engine::Account;
use std::collections::HashMap;

fn attributes(account: &Account) -> HashMap<&'static str, String> {
    HashMap::from([
        ("application", "hato".to_string()),
        ("host", account.host.clone()),
        ("user", account.username.clone()),
    ])
}

/// The saved password for an account, if there is one.
pub async fn lookup(account: &Account) -> Result<Option<String>, String> {
    let keyring = oo7::Keyring::new().await.map_err(|e| e.to_string())?;
    let _ = keyring.unlock().await;
    let items = keyring
        .search_items(&attributes(account))
        .await
        .map_err(|e| e.to_string())?;
    let Some(item) = items.first() else { return Ok(None) };
    let secret = item.secret().await.map_err(|e| e.to_string())?;
    Ok(String::from_utf8(secret.to_vec()).ok())
}

pub async fn save(account: &Account, password: &str) -> Result<(), String> {
    let keyring = oo7::Keyring::new().await.map_err(|e| e.to_string())?;
    let _ = keyring.unlock().await;
    keyring
        .create_item(
            &format!("Hato: {} on {}", account.username, account.host),
            &attributes(account),
            password,
            true,
        )
        .await
        .map_err(|e| e.to_string())
}

pub async fn forget(account: &Account) -> Result<(), String> {
    let keyring = oo7::Keyring::new().await.map_err(|e| e.to_string())?;
    let _ = keyring.unlock().await;
    keyring.delete(&attributes(account)).await.map_err(|e| e.to_string())
}
