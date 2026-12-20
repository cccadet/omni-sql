//! The real OS keyring (Windows Credential Manager, macOS Keychain), not the
//! development file. Opt-in, since it writes to the user's keyring:
//! `OMNI_SQL_OS_KEYRING=1 cargo test --workspace --test os_keyring`.
//! Each run uses a fresh slot and removes it.

use omni_core::{ConnectionConfig, Dialect};
use omni_store::secrets;

fn enabled() -> bool {
    let on = std::env::var("OMNI_SQL_OS_KEYRING").is_ok_and(|v| v == "1");
    if on {
        assert!(
            std::env::var_os("OMNI_SQL_DEV_KEYRING_FILE").is_none(),
            "unset OMNI_SQL_DEV_KEYRING_FILE: it replaces the OS keyring"
        );
    }
    on
}

/// Removes the slot even when an assertion fails.
struct Cleanup(ConnectionConfig);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = secrets::delete(&self.0);
    }
}

#[test]
fn stores_reads_and_deletes_a_password() {
    if !enabled() {
        return;
    }
    let config = ConnectionConfig::new(Dialect::Postgres);
    let _cleanup = Cleanup(config.clone());
    assert_eq!(secrets::get(&config).unwrap(), None);
    secrets::set(&config, "première senha ✓").unwrap();
    assert_eq!(secrets::get(&config).unwrap().as_deref(), Some("première senha ✓"));
    secrets::set(&config, "segunda").unwrap();
    assert_eq!(secrets::get(&config).unwrap().as_deref(), Some("segunda"), "a new password replaces the old one");
    secrets::delete(&config).unwrap();
    assert_eq!(secrets::get(&config).unwrap(), None);
    secrets::delete(&config).expect("deleting a missing slot is not an error");
}

/// The previous app (`@napi-rs/keyring`) kept a generic password with the
/// service as `-s` and the slot as `-a`; `security` writes the same item.
#[cfg(target_os = "macos")]
#[test]
fn reads_a_password_written_as_the_previous_app_did() {
    if !enabled() {
        return;
    }
    let config = ConnectionConfig::new(Dialect::Postgres);
    let _cleanup = Cleanup(config.clone());
    let status = std::process::Command::new("security")
        .args(["add-generic-password", "-U", "-s", secrets::SERVICE, "-a", &config.password_slot(), "-w", "da versão anterior"])
        .status()
        .unwrap();
    assert!(status.success(), "security add-generic-password: {status}");
    assert_eq!(secrets::get(&config).unwrap().as_deref(), Some("da versão anterior"));
}
