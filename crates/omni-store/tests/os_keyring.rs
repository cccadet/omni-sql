//! The real OS keyring (Windows Credential Manager, macOS Keychain), not the
//! development file. Opt-in, since it writes to the user's keyring:
//! `OMNI_SQL_OS_KEYRING=1 cargo test --workspace --test os_keyring`.
//! Each run uses a fresh slot and removes it.

use std::sync::mpsc;
use std::time::Duration;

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

/// Runs one keyring call on its own thread and fails after a minute: a
/// Keychain access dialog nobody answers (a CI runner) would otherwise hang
/// the test with no hint of which call is waiting.
fn within_deadline<T: Send + 'static>(step: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(60))
        .unwrap_or_else(|_| panic!("{step}: no answer from the OS keyring in 60 s (waiting on an access dialog?)"))
}

fn get(config: &ConnectionConfig) -> Option<String> {
    let c = config.clone();
    within_deadline("get", move || secrets::get(&c)).unwrap()
}

fn set(config: &ConnectionConfig, password: &'static str) {
    let c = config.clone();
    within_deadline("set", move || secrets::set(&c, password)).unwrap()
}

fn delete(config: &ConnectionConfig) {
    let c = config.clone();
    within_deadline("delete", move || secrets::delete(&c)).expect("deleting a missing slot is not an error")
}

/// Removes the slot even when an assertion fails.
struct Cleanup(ConnectionConfig);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let c = self.0.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(secrets::delete(&c));
        });
        let _ = rx.recv_timeout(Duration::from_secs(10));
    }
}

#[test]
fn stores_reads_and_deletes_a_password() {
    if !enabled() {
        return;
    }
    let config = ConnectionConfig::new(Dialect::Postgres);
    let _cleanup = Cleanup(config.clone());
    assert_eq!(get(&config), None);
    set(&config, "première senha ✓");
    assert_eq!(get(&config).as_deref(), Some("première senha ✓"));
    set(&config, "segunda");
    assert_eq!(get(&config).as_deref(), Some("segunda"), "a new password replaces the old one");
    delete(&config);
    assert_eq!(get(&config), None);
    delete(&config);
}

/// The previous app (`@napi-rs/keyring`) kept a generic password with the
/// service as `-s` and the slot as `-a`; `security` writes the same item.
/// An item belongs to the program that wrote it, so another one reading it
/// gets a Keychain dialog (users of the previous app see it once and choose
/// "Always Allow"). `-T` stands for that answer here: it trusts this test
/// binary, so only the service/slot mapping is under test.
#[cfg(target_os = "macos")]
#[test]
fn reads_a_password_written_as_the_previous_app_did() {
    if !enabled() {
        return;
    }
    let config = ConnectionConfig::new(Dialect::Postgres);
    let _cleanup = Cleanup(config.clone());
    let exe = std::env::current_exe().unwrap();
    let status = std::process::Command::new("security")
        .args(["add-generic-password", "-U", "-s", secrets::SERVICE, "-a", &config.password_slot(), "-w", "da versão anterior", "-T"])
        .arg(&exe)
        .status()
        .unwrap();
    assert!(status.success(), "security add-generic-password: {status}");
    assert_eq!(get(&config).as_deref(), Some("da versão anterior"));
}
