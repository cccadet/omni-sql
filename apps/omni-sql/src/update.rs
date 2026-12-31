//! Updates. On macOS the app only says that there is a new version and opens
//! its release page: the disk image is installed by hand. On Windows, same manifest, key and installer arguments as the
//! previous (Tauri) app, so an installed v0.28 updates itself to this one and
//! this one keeps updating from the same releases:
//!
//! - `latest.json` of the latest release (stable) and of the `beta-channel`
//!   prerelease (beta, when chosen in Settings); the newer one wins, so a beta
//!   user also gets a stable that supersedes their beta.
//! - The installer is verified against the minisign key the previous app
//!   shipped before it runs; a bad signature never runs anything.
//! - It runs as Tauri ran it: `setup.exe /P /UPDATE /R` (passive, update,
//!   start the app again), and the app quits.

use crate::i18n::t;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;

pub const STABLE_MANIFEST: &str = "https://github.com/cccadet/omni-sql/releases/latest/download/latest.json";
/// Rewritten by the release workflow on every beta tag; a prerelease, so never "latest".
pub const BETA_MANIFEST: &str = "https://github.com/cccadet/omni-sql/releases/download/beta-channel/latest.json";
/// The previous app's `plugins.updater.pubkey`: base64 of the minisign public key file.
const PUBLIC_KEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDM3NzA4RjE2RDE3RkQxRkIKUldUNzBYL1JGbzl3TjQ5TmpZVzhiNjBzT3Nvb3NlYy8rTWd6T2NjeVIvOElrWjQ0VEtSZHIyS1EK";
pub const PLATFORM: &str = "windows-x86_64";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// After this delay at startup, then every [`CHECK_EVERY`].
pub const FIRST_CHECK: Duration = Duration::from_secs(10);
pub const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
/// Installers are well under this; a larger download is refused.
const MAX_INSTALLER_BYTES: u64 = 512 * 1024 * 1024;

// ───────── versions

/// `X.Y.Z` or `X.Y.Z-beta.N`. A release sorts after its betas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    core: (u64, u64, u64),
    beta: Option<u64>,
}

impl Version {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().trim_start_matches('v');
        let (core, beta) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre.strip_prefix("beta.")?.parse().ok()?)),
            None => (text, None),
        };
        let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
        let core = (parts.next()??, parts.next()??, parts.next()??);
        if parts.next().is_some() {
            return None;
        }
        Some(Self { core, beta })
    }

    pub fn is_beta(&self) -> bool {
        self.beta.is_some()
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core.cmp(&other.core).then_with(|| match (self.beta, other.beta) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(a), Some(b)) => a.cmp(&b),
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (a, b, c) = self.core;
        match self.beta {
            Some(n) => write!(f, "{a}.{b}.{c}-beta.{n}"),
            None => write!(f, "{a}.{b}.{c}"),
        }
    }
}

// ───────── manifests

#[derive(Debug, Deserialize)]
struct Manifest {
    version: String,
    #[serde(default)]
    platforms: HashMap<String, ManifestPlatform>,
}

#[derive(Debug, Deserialize)]
struct ManifestPlatform {
    signature: String,
    url: String,
}

/// An installer newer than the running app.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub version: Version,
    pub url: String,
    /// The manifest's signature: base64 of the minisign signature file.
    pub signature: String,
}

/// The update a manifest offers over `current`, if any. A manifest without
/// this platform offers none (the previous app also served macOS). macOS has
/// no entry: every release has its disk images, and with an entry the previous
/// app would try to install them.
pub fn offered(manifest_json: &str, current: Version) -> Result<Option<Update>> {
    offered_to(manifest_json, current, cfg!(target_os = "macos"))
}

fn offered_to(manifest_json: &str, current: Version, macos: bool) -> Result<Option<Update>> {
    let m: Manifest = serde_json::from_str(manifest_json).context("invalid update manifest")?;
    let version = Version::parse(&m.version).ok_or_else(|| anyhow!("invalid version {:?} in the update manifest", m.version))?;
    if version <= current {
        return Ok(None);
    }
    if macos {
        return Ok(Some(Update { version, url: release_page(&version), signature: String::new() }));
    }
    let Some(p) = m.platforms.get(PLATFORM) else { return Ok(None) };
    if !p.url.starts_with("https://") {
        bail!("the update manifest points to a non-HTTPS installer");
    }
    Ok(Some(Update { version, url: p.url.clone(), signature: p.signature.clone() }))
}

/// The newer of the stable and beta offers. A failed beta manifest (none
/// published yet) never hides a stable update; only both failing is an error.
pub fn pick(stable: Result<Option<Update>>, beta: Option<Result<Option<Update>>>) -> Result<Option<Update>> {
    let (stable, beta) = match (stable, beta) {
        (Err(e), None | Some(Err(_))) => return Err(e),
        (stable, beta) => (stable.ok().flatten(), beta.and_then(|b| b.ok().flatten())),
    };
    Ok(match (stable, beta) {
        (Some(s), Some(b)) => Some(if b.version > s.version { b } else { s }),
        (s, b) => s.or(b),
    })
}

// ───────── signatures

fn decode_base64_text(value: &str, what: &str) -> Result<String> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD.decode(value.trim()).with_context(|| format!("invalid {what} encoding"))?;
    String::from_utf8(bytes).with_context(|| format!("invalid {what} text"))
}

/// Checks `bytes` against a Tauri-style signature (base64 of the minisign
/// signature file) with the app's public key.
pub fn verify(bytes: &[u8], signature: &str) -> Result<()> {
    verify_with(PUBLIC_KEY, bytes, signature)
}

fn verify_with(public_key: &str, bytes: &[u8], signature: &str) -> Result<()> {
    let key = minisign_verify::PublicKey::decode(&decode_base64_text(public_key, "public key")?).map_err(|e| anyhow!("invalid public key: {e}"))?;
    let sig = minisign_verify::Signature::decode(&decode_base64_text(signature, "signature")?).map_err(|e| anyhow!("invalid update signature: {e}"))?;
    key.verify(bytes, &sig, false).map_err(|_| anyhow!("{}", t("the update's signature does not match; it was not installed")))
}

// ───────── network

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("omni-sql/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CHECK_TIMEOUT)
        .build()
        .context("cannot start the HTTP client")
}

async fn fetch_offer(client: &reqwest::Client, url: &str, current: Version) -> Result<Option<Update>> {
    let response = client.get(url).timeout(CHECK_TIMEOUT).send().await.with_context(|| format!("checking {url}"))?;
    // No manifest yet (a beta channel never published) is no update.
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let text = response.error_for_status().with_context(|| format!("checking {url}"))?.text().await?;
    offered(&text, current)
}

/// Asks the stable manifest, and the beta one when `beta` is on. Runs on the
/// engine's Tokio runtime.
pub async fn check(beta: bool) -> Result<Option<Update>> {
    let current = Version::parse(CURRENT).ok_or_else(|| anyhow!("invalid app version {CURRENT}"))?;
    let client = client()?;
    // Development builds can point the check at a test manifest.
    let test_manifest = if cfg!(debug_assertions) { std::env::var("OMNI_SQL_UPDATE_MANIFEST").ok() } else { None };
    if let Some(url) = test_manifest {
        return fetch_offer(&client, &url, current).await;
    }
    let stable = fetch_offer(&client, STABLE_MANIFEST, current).await;
    let beta = if beta { Some(fetch_offer(&client, BETA_MANIFEST, current).await) } else { None };
    pick(stable, beta)
}

/// Downloads the installer into `dir`, reporting progress in percent, and
/// verifies it before keeping it. Returns the installer's path.
pub async fn download(update: &Update, dir: &Path, progress: impl Fn(u8)) -> Result<PathBuf> {
    let mut response = client()?.get(&update.url).send().await.context("downloading the update")?.error_for_status().context("downloading the update")?;
    let total = response.content_length().filter(|n| *n > 0);
    if total.is_some_and(|n| n > MAX_INSTALLER_BYTES) {
        bail!("the update is unexpectedly large");
    }
    let mut bytes = Vec::with_capacity(total.unwrap_or(0) as usize);
    let mut last = u8::MAX;
    while let Some(chunk) = response.chunk().await.context("downloading the update")? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() as u64 > MAX_INSTALLER_BYTES {
            bail!("the update is unexpectedly large");
        }
        if let Some(total) = total {
            let pct = ((bytes.len() as u64 * 100) / total).min(100) as u8;
            if pct != last {
                last = pct;
                progress(pct);
            }
        }
    }
    verify(&bytes, &update.signature)?;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("omni-sql_{}_x64-setup.exe", update.version));
    std::fs::write(&path, &bytes).with_context(|| format!("saving {}", path.display()))?;
    Ok(path)
}

/// The Microsoft Store installed this copy, and updates it.
pub fn from_store() -> bool {
    omni_core::paths::package_family().is_some()
}

/// Checks run in release builds on Windows and macOS, the platforms releases
/// ship for, except in the Microsoft Store version.
/// `OMNI_SQL_UPDATE_CHECK=1` turns them on in a development build (to test
/// the flow), `0` turns them off.
pub fn enabled() -> bool {
    if from_store() {
        return false;
    }
    let shipped = cfg!(any(windows, target_os = "macos"));
    match std::env::var("OMNI_SQL_UPDATE_CHECK").as_deref() {
        Ok("1") => shipped,
        Ok("0") => false,
        _ => shipped && !cfg!(debug_assertions),
    }
}

/// The update is installed by hand, from the release page: on macOS, and in
/// the portable zip, which has a `.portable` file beside the executable (the
/// installer would not update that copy).
pub fn by_hand() -> bool {
    cfg!(target_os = "macos") || std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.join(".portable"))).is_some_and(|marker| marker.exists())
}

pub fn release_page(version: &Version) -> String {
    format!("https://github.com/cccadet/omni-sql/releases/tag/v{version}")
}

/// Where downloads go; cleared before each one.
pub fn download_dir() -> PathBuf {
    std::env::temp_dir().join("omni-sql-update")
}

/// Starts the installer as the previous app's updater did. The caller quits.
pub fn launch(installer: &Path) -> Result<()> {
    std::process::Command::new(installer)
        .args(["/P", "/UPDATE", "/R"])
        .spawn()
        .with_context(|| format!("starting {}", installer.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn versions_order_releases_after_their_betas() {
        assert!(v("0.29.0") > v("0.29.0-beta.9"));
        assert!(v("0.29.0-beta.2") > v("0.29.0-beta.1"));
        assert!(v("0.30.0-beta.1") > v("0.29.0"));
        assert!(v("1.0.0") > v("0.99.99"));
        assert_eq!(v("v0.28.0"), v("0.28.0"));
        for bad in ["0.28", "0.28.0.1", "0.28.0-rc.1", "x.y.z", ""] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        assert_eq!(v("0.29.0-beta.3").to_string(), "0.29.0-beta.3");
    }

    const MANIFEST: &str = r#"{"version":"0.30.0","pub_date":"2026-12-19T00:00:00Z","platforms":{
        "windows-x86_64":{"signature":"c2ln","url":"https://github.com/cccadet/omni-sql/releases/download/v0.30.0/omni-sql_0.30.0_x64-setup.exe"},
        "darwin-aarch64":{"signature":"x","url":"https://example.com/a.tar.gz"}}}"#;

    #[test]
    fn a_manifest_offers_only_a_newer_windows_installer() {
        let u = offered_to(MANIFEST, v("0.29.0"), false).unwrap().expect("newer");
        assert_eq!(u.version, v("0.30.0"));
        assert!(u.url.ends_with("_x64-setup.exe"));
        assert_eq!(offered_to(MANIFEST, v("0.30.0"), false).unwrap(), None, "same version");
        assert_eq!(offered_to(MANIFEST, v("0.31.0-beta.1"), false).unwrap(), None, "older than the running beta");
        let mac_only = r#"{"version":"0.30.0","platforms":{"darwin-aarch64":{"signature":"x","url":"https://example.com/a"}}}"#;
        assert_eq!(offered_to(mac_only, v("0.29.0"), false).unwrap(), None);
        let http = MANIFEST.replace("https://github.com", "http://github.com");
        assert!(offered_to(&http, v("0.29.0"), false).is_err());
        assert!(offered_to("not json", v("0.29.0"), false).is_err());
        // macOS has no entry: a newer version leads to its release page.
        let mac = offered_to(MANIFEST, v("0.29.0"), true).unwrap().expect("newer");
        assert_eq!(mac.url, "https://github.com/cccadet/omni-sql/releases/tag/v0.30.0");
        assert_eq!(offered_to(MANIFEST, v("0.30.0"), true).unwrap(), None, "same version");
    }

    fn update(version: &str) -> Update {
        Update { version: v(version), url: "https://x".into(), signature: String::new() }
    }

    #[test]
    fn beta_users_get_the_newer_of_both_channels() {
        let stable = || Ok(Some(update("0.30.0")));
        assert_eq!(pick(stable(), Some(Ok(Some(update("0.30.0-beta.2"))))).unwrap().unwrap().version, v("0.30.0"));
        assert_eq!(pick(stable(), Some(Ok(Some(update("0.31.0-beta.1"))))).unwrap().unwrap().version, v("0.31.0-beta.1"));
        assert_eq!(pick(stable(), Some(Err(anyhow!("404")))).unwrap().unwrap().version, v("0.30.0"), "a broken beta manifest does not hide stable");
        assert_eq!(pick(Err(anyhow!("offline")), Some(Ok(Some(update("0.31.0-beta.1"))))).unwrap().unwrap().version, v("0.31.0-beta.1"));
        assert!(pick(Err(anyhow!("offline")), Some(Err(anyhow!("offline")))).is_err());
        assert!(pick(Err(anyhow!("offline")), None).is_err());
        assert_eq!(pick(Ok(None), None).unwrap(), None);
    }

    /// A throwaway key and signature made with `tauri signer generate` and
    /// `tauri signer sign` (base64 of each minisign file), as releases are signed.
    const TEST_KEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDQ4Mzg2QzdBM0E2ODE4QTMKUldTakdHZzZlbXc0U0I0NkEvSi8yOExrTWNvbHYrajdOeWlHa1Jidy9BdTM3eW54Um9IaG05d1cK";

    #[test]
    fn signatures_must_match_the_key_and_the_bytes() {
        let sig = include_str!("../tests/fixtures/update.txt.sig.b64").trim();
        let bytes = include_bytes!("../tests/fixtures/update.txt");
        verify_with(TEST_KEY, bytes, sig).expect("the signed bytes verify");
        let mut tampered = bytes.to_vec();
        tampered[0] ^= 1;
        assert!(verify_with(TEST_KEY, &tampered, sig).is_err(), "changed bytes");
        assert!(verify(bytes, sig).is_err(), "signed with another key than the app's");
        assert!(verify_with(TEST_KEY, bytes, "bm90IGEgc2lnbmF0dXJl").is_err(), "garbage");
    }

    /// A published installer against the app's real key. Opt-in, since it
    /// needs a downloaded release asset: set OMNI_SQL_UPDATE_SAMPLE to the
    /// `.exe` (its `.sig` beside it), e.g. `omni-sql_0.28.0_x64-setup.exe`.
    #[test]
    fn a_published_installer_verifies_with_the_app_key() {
        let Some(exe) = std::env::var_os("OMNI_SQL_UPDATE_SAMPLE").map(PathBuf::from) else { return };
        let bytes = std::fs::read(&exe).unwrap();
        let sig = std::fs::read_to_string(exe.with_extension("exe.sig")).unwrap();
        verify(&bytes, &sig).expect("published installer verifies");
    }
}
