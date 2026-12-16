//! Connection secrets in the OS keyring (Windows Credential Manager, macOS
//! Keychain, Secret Service). Same service and slot as the previous app.
//! `OMNI_SQL_DEV_KEYRING_FILE` switches to a JSON file, for tests and
//! headless development only.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context as _, Result};
use omni_core::ConnectionConfig;

pub const SERVICE: &str = "dev.omnisql";

fn dev_file() -> Option<PathBuf> {
    if cfg!(debug_assertions) || cfg!(test) {
        std::env::var_os("OMNI_SQL_DEV_KEYRING_FILE").map(PathBuf::from)
    } else {
        None
    }
}

fn load(path: &PathBuf) -> BTreeMap<String, String> {
    std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub fn get(config: &ConnectionConfig) -> Result<Option<String>> {
    let slot = config.password_slot();
    if let Some(path) = dev_file() {
        return Ok(load(&path).get(&slot).cloned());
    }
    match keyring::Entry::new(SERVICE, &slot)?.get_password() {
        Ok(p) => Ok(Some(p)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading keyring slot {slot}")),
    }
}

pub fn set(config: &ConnectionConfig, password: &str) -> Result<()> {
    let slot = config.password_slot();
    if let Some(path) = dev_file() {
        let mut all = load(&path);
        all.insert(slot, password.to_string());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, serde_json::to_string_pretty(&all)?)?;
        return Ok(());
    }
    keyring::Entry::new(SERVICE, &slot)?
        .set_password(password)
        .with_context(|| format!("writing keyring slot {slot}"))
}

pub fn delete(config: &ConnectionConfig) -> Result<()> {
    let slot = config.password_slot();
    if let Some(path) = dev_file() {
        let mut all = load(&path);
        all.remove(&slot);
        std::fs::write(&path, serde_json::to_string_pretty(&all)?)?;
        return Ok(());
    }
    match keyring::Entry::new(SERVICE, &slot)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e).with_context(|| format!("deleting keyring slot {slot}")),
    }
}
