//! Connection secrets in the OS keyring (Windows Credential Manager, macOS
//! Keychain, Secret Service). Same service and slot as the previous app.
//! `OMNI_SQL_DEV_KEYRING_FILE` switches to a JSON file, for tests and
//! headless development only.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context as _, Result};
use omni_core::ConnectionConfig;

pub const SERVICE: &str = "dev.omnisql";

/// The Microsoft Store version has entries of its own: it can hold the same
/// connections as an installed copy (`installed`), and removing one here must
/// not remove the other copy's password.
fn service() -> &'static str {
    if omni_core::paths::package_family().is_some() { "dev.omnisql.store" } else { SERVICE }
}

/// Copies the password an ordinary copy of the app saved for this connection,
/// if any, to this version's own entry.
pub fn adopt(config: &ConnectionConfig) -> Result<()> {
    if service() == SERVICE || dev_file().is_some() {
        return Ok(());
    }
    match keyring::Entry::new(SERVICE, &config.password_slot())?.get_password() {
        Ok(p) => set(config, &p),
        Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e).context("reading the installed copy's password"),
    }
}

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
    match keyring::Entry::new(service(), &slot)?.get_password() {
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
    keyring::Entry::new(service(), &slot)?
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
    match keyring::Entry::new(service(), &slot)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e).with_context(|| format!("deleting keyring slot {slot}")),
    }
}
