//! Beta update channel (Windows only). The stable channel keeps using the
//! updater endpoint from `tauri.conf.json` through the JS plugin; the beta
//! channel compares the beta and stable manifests and installs the newer one,
//! so a beta user also receives stable releases that supersede their beta.

use serde::Serialize;
use std::time::Duration;
use tauri::ipc::Channel;
use tauri::{AppHandle, Url};
use tauri_plugin_updater::{Update, UpdaterExt};

/// Rewritten by `release-beta.yml` on every beta tag; a prerelease, so it is never "latest".
const BETA_MANIFEST: &str = "https://github.com/cccadet/omni-sql/releases/download/beta-channel/latest.json";
const STABLE_MANIFEST: &str = "https://github.com/cccadet/omni-sql/releases/latest/download/latest.json";
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// Same shape as the JS plugin's `DownloadEvent`, so the UI handles both channels alike.
#[derive(Clone, Serialize)]
#[serde(tag = "event", content = "data")]
pub enum DownloadEvent {
    Started {
        #[serde(rename = "contentLength")]
        content_length: Option<u64>,
    },
    Progress {
        #[serde(rename = "chunkLength")]
        chunk_length: usize,
    },
    Finished,
}

async fn check_manifest(app: &AppHandle, manifest: &str) -> Result<Option<Update>, String> {
    let url = Url::parse(manifest).map_err(|error| error.to_string())?;
    app.updater_builder()
        .endpoints(vec![url])
        .map_err(|error| error.to_string())?
        .timeout(CHECK_TIMEOUT)
        .build()
        .map_err(|error| error.to_string())?
        .check()
        .await
        .map_err(|error| error.to_string())
}

/// Picks the newer of two candidate versions; an unparsable version never wins.
fn newer<'a>(left: Option<&'a str>, right: Option<&'a str>) -> Option<&'a str> {
    let parse = |value: &str| semver::Version::parse(value.trim_start_matches('v')).ok();
    match (left.and_then(|v| parse(v).map(|p| (v, p))), right.and_then(|v| parse(v).map(|p| (v, p)))) {
        (Some((l, lp)), Some((r, rp))) => Some(if rp > lp { r } else { l }),
        (Some((l, _)), None) => Some(l),
        (None, Some((r, _))) => Some(r),
        (None, None) => None,
    }
}

async fn newest_update(app: &AppHandle) -> Result<Option<Update>, String> {
    // A missing beta manifest (no beta published yet) must not hide stable updates.
    let beta = check_manifest(app, BETA_MANIFEST).await;
    let stable = check_manifest(app, STABLE_MANIFEST).await;
    let (beta, stable) = match (beta, stable) {
        (Err(error), Err(_)) => return Err(error),
        (beta, stable) => (beta.ok().flatten(), stable.ok().flatten()),
    };
    let winner = newer(beta.as_ref().map(|u| u.version.as_str()), stable.as_ref().map(|u| u.version.as_str()))
        .map(str::to_owned);
    Ok(match winner {
        Some(version) if beta.as_ref().is_some_and(|u| u.version == version) => beta,
        Some(_) => stable,
        None => None,
    })
}

/// Downloads and installs the newest beta-or-stable update. Returns the
/// installed version, or `None` when the app is already current.
#[tauri::command]
pub async fn install_beta_update(app: AppHandle, on_event: Channel<DownloadEvent>) -> Result<Option<String>, String> {
    if super::is_portable_install() {
        return Err("portable copies are updated from the release page".to_string());
    }
    let Some(update) = newest_update(&app).await? else { return Ok(None) };
    let progress = on_event.clone();
    let mut started = false;
    let bytes = update
        .download(
            move |chunk_length, content_length| {
                if !started {
                    started = true;
                    let _ = progress.send(DownloadEvent::Started { content_length });
                }
                let _ = progress.send(DownloadEvent::Progress { chunk_length });
            },
            || {},
        )
        .await
        .map_err(|error| error.to_string())?;
    let _ = on_event.send(DownloadEvent::Finished);
    super::prepare_update_install(app.clone())?;
    update.install(bytes).map_err(|error| error.to_string())?;
    Ok(Some(update.version.clone()))
}

#[cfg(test)]
mod tests {
    use super::newer;

    #[test]
    fn a_stable_release_supersedes_its_own_beta() {
        assert_eq!(newer(Some("0.27.0-beta.2"), Some("0.27.0")), Some("0.27.0"));
    }

    #[test]
    fn a_newer_beta_wins_over_the_current_stable() {
        assert_eq!(newer(Some("0.28.0-beta.1"), Some("0.27.3")), Some("0.28.0-beta.1"));
        assert_eq!(newer(Some("0.28.0-beta.10"), Some("0.28.0-beta.9")), Some("0.28.0-beta.10"));
    }

    #[test]
    fn a_missing_or_malformed_side_falls_back_to_the_other() {
        assert_eq!(newer(None, Some("0.27.0")), Some("0.27.0"));
        assert_eq!(newer(Some("not-a-version"), Some("0.27.0")), Some("0.27.0"));
        assert_eq!(newer(None, None), None);
    }
}
