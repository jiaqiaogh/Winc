//! Portable Windows x86 updater following Rayburst's GitHub Release + SHA-256 flow.
//! Only Winc portable builds use this path; installed and other platforms retain appcast.
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use sha2::{Digest, Sha256};
use winc_config::Json;

use super::{Delivery, FIRST_CHECK, CHECK_INTERVAL, CHECK_POLL, download};
use crate::web::{Failure, fetch_with};
use crate::winc::UpdateState;

const RELEASES: &str = "https://api.github.com/repos/jiaqiaogh/Winc/releases?per_page=20";
const MAX_METADATA: u64 = 1024 * 1024;
const MAX_PACKAGE: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Debug)]
struct Release {
    version: String,
    url: String,
    length: u64,
    sha256: String,
}

struct Hooks {
    found: Box<dyn Fn(Option<String>) + Send + Sync>,
    state: Box<dyn Fn(UpdateState) + Send + Sync>,
}
static HOOKS: OnceLock<Hooks> = OnceLock::new();
static RELAUNCH: AtomicBool = AtomicBool::new(false);

struct Work {
    busy: bool,
    item: Option<Release>,
    ready: Option<(PathBuf, String)>,
}
static WORK: Mutex<Work> = Mutex::new(Work {
    busy: false,
    item: None,
    ready: None,
});

fn work<T>(callback: impl FnOnce(&mut Work) -> T) -> T {
    callback(&mut WORK.lock().unwrap_or_else(PoisonError::into_inner))
}

fn report(state: UpdateState) {
    if let Some(hooks) = HOOKS.get() {
        (hooks.state)(state);
    }
}

pub(super) fn active() -> bool {
    super::installer::current_kind().is_none()
}

pub(super) fn delivery() -> Option<Delivery> {
    HOOKS.get().map(|_| Delivery::Install)
}

pub(super) fn start(
    found: impl Fn(Option<String>) + Send + Sync + 'static,
    state: impl Fn(UpdateState) + Send + Sync + 'static,
    tick: impl Fn() + Send + 'static,
) -> bool {
    if HOOKS.set(Hooks { found: Box::new(found), state: Box::new(state) }).is_err() {
        return true;
    }
    let error_path = std::env::temp_dir().join("winc-update-portable").join("install-error.log");
    if let Ok(error) = std::fs::read_to_string(&error_path) {
        let _ = std::fs::remove_file(error_path);
        report(UpdateState::InstallFailed(error.chars().take(200).collect()));
    } else {
        report(UpdateState::Idle);
    }
    std::thread::spawn(move || {
        std::thread::sleep(FIRST_CHECK);
        loop {
            tick();
            let checked = std::time::SystemTime::now();
            while checked.elapsed().is_ok_and(|passed| passed < CHECK_INTERVAL) {
                std::thread::sleep(CHECK_POLL);
            }
        }
    });
    true
}

// Date suffixes are release revisions, not SemVer prereleases.
fn release_key(version: &str) -> Option<String> {
    let (core, date) = version.split_once('-').map_or((version, None), |(c, d)| (c, Some(d)));
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let parts: Vec<_> = core.split('.').collect();
    if parts.len() != 3 || !parts.iter().all(|s| numeric(s)) {
        return None;
    }
    if let Some(date) = date {
        let fields: Vec<_> = date.split('.').collect();
        if fields.len() != 4 || fields[0].len() != 4
            || fields[1..].iter().any(|s| s.len() != 2)
            || !fields.iter().all(|s| numeric(s))
        {
            return None;
        }
        Some(format!("{core}.{date}"))
    } else {
        Some(core.to_owned())
    }
}

fn release_newer(candidate: &str, current: &str) -> bool {
    match (release_key(candidate), release_key(current)) {
        (Some(a), Some(b)) => super::newer(&a, &b),
        _ => false,
    }
}

fn parse_releases(bytes: &[u8]) -> Result<Option<Release>, Failure> {
    let text = std::str::from_utf8(bytes).map_err(|_| Failure::Invalid)?;
    let json = Json::parse(text).ok_or(Failure::Invalid)?;
    let releases = json.as_array().ok_or(Failure::Invalid)?;
    let mut latest: Option<Release> = None;
    for release in releases {
        if release.get("draft").and_then(Json::as_bool) != Some(false)
            || release.get("prerelease").and_then(Json::as_bool) != Some(false)
        {
            continue;
        }
        let Some(tag) = release.get("tag_name").and_then(Json::as_str) else { continue; };
        let version = tag.strip_prefix('v').unwrap_or(tag);
        if !release_newer(version, winc_version::VERSION)
        {
            continue;
        }
        let asset_name = format!("Winc-{version}-Windows-x86-32bit.zip");
        let expected_url = format!("https://github.com/jiaqiaogh/Winc/releases/download/{tag}/{asset_name}");
        let Some(assets) = release.get("assets").and_then(Json::as_array) else { continue; };
        for asset in assets {
            if asset.get("name").and_then(Json::as_str) != Some(asset_name.as_str())
                || asset.get("browser_download_url").and_then(Json::as_str) != Some(expected_url.as_str())
            {
                continue;
            }
            let Some(length) = asset.get("size").and_then(Json::as_number) else { continue; };
            if length.fract() != 0.0 || !(1.0..=MAX_PACKAGE as f64).contains(&length) {
                continue;
            }
            let Some(sha) = asset.get("digest").and_then(Json::as_str)
                .and_then(|s| s.strip_prefix("sha256:")) else { continue; };
            if sha.len() != 64 || !sha.bytes().all(|c| c.is_ascii_hexdigit()) {
                continue;
            }
            let candidate = Release {
                version: version.to_owned(),
                url: expected_url.clone(),
                length: length as u64,
                sha256: sha.to_ascii_lowercase(),
            };
            if latest.as_ref().is_none_or(|old| release_newer(&candidate.version, &old.version)) {
                latest = Some(candidate);
            }
        }
    }
    Ok(latest)
}

pub(super) fn check() {
    if HOOKS.get().is_none() || work(|w| w.ready.is_some() || std::mem::replace(&mut w.busy, true)) {
        return;
    }
    report(UpdateState::Checking);
    std::thread::spawn(|| {
        let result = fetch_with(
            RELEASES,
            &["Accept: application/vnd.github+json", "User-Agent: Winc-Windows-x86-Updater"],
            20,
            Some(MAX_METADATA),
        )
        .and_then(|body| parse_releases(&body));
        work(|w| {
            w.busy = false;
            w.item = result.as_ref().ok().and_then(Clone::clone);
        });
        match result {
            Err(error) => report(UpdateState::Failed(Some(error))),
            Ok(None) => {
                if let Some(hooks) = HOOKS.get() { (hooks.found)(None); }
                report(UpdateState::Latest);
            }
            Ok(Some(item)) => {
                if let Some(hooks) = HOOKS.get() { (hooks.found)(Some(item.version.clone())); }
                report(UpdateState::Found(item.version));
            }
        }
    });
}

pub(super) fn install() {
    let Some(item) = work(|w| {
        if w.busy || w.ready.is_some() { return None; }
        let item = w.item.clone()?;
        w.busy = true;
        Some(item)
    }) else {
        return;
    };
    report(UpdateState::Downloading(item.version.clone(), 0));
    std::thread::spawn(move || {
        let dir = std::env::temp_dir().join("winc-update-portable");
        let zip = dir.join("winc-x86-verified.zip");
        let progress = |percent: u8| report(UpdateState::Downloading(item.version.clone(), percent));
        let result = (|| -> Result<(), String> {
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let _ = std::fs::remove_file(&zip);
            download(&item.url, &zip, item.length, &progress)?;
            let data = std::fs::read(&zip).map_err(|e| e.to_string())?;
            if data.len() as u64 != item.length {
                return Err("Update size differs from GitHub Release metadata".to_owned());
            }
            let digest = Sha256::digest(&data);
            let actual: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            if actual != item.sha256 {
                return Err("Update SHA-256 differs from GitHub Release digest".to_owned());
            }
            Ok(())
        })();
        work(|w| {
            w.busy = false;
            if result.is_ok() { w.ready = Some((zip.clone(), item.sha256.clone())); }
        });
        match result {
            Ok(()) => report(UpdateState::Ready(item.version)),
            Err(error) => {
                let _ = std::fs::remove_file(zip);
                report(UpdateState::InstallFailed(error));
            }
        }
    });
}

pub(super) fn restart() {
    RELAUNCH.store(true, Ordering::Relaxed);
}

pub(super) fn cancel_restart() {
    RELAUNCH.store(false, Ordering::Relaxed);
}

pub(super) fn after_exit() -> bool {
    if !RELAUNCH.load(Ordering::Relaxed) {
        return false;
    }
    let Some((package, digest)) = work(|w| w.ready.take()) else { return false; };
    let Ok(target) = std::env::current_exe() else { return false; };
    spawn_install_helper(&target, &package, &digest).is_ok()
}

fn spawn_install_helper(target: &Path, package: &Path, digest: &str) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    Command::new(super::system_powershell())
        .args(["-NoProfile", "-NonInteractive", "-Command", include_str!("portable/update.ps1")])
        .env("WINC_PORTABLE_PARENT", std::process::id().to_string())
        .env("WINC_PORTABLE_TARGET", target)
        .env("WINC_PORTABLE_PACKAGE", package)
        .env("WINC_PORTABLE_SHA256", digest)
        .env_remove("PSModulePath")
        .creation_flags(0x0800_0000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
}

#[cfg(test)]
mod date_version_tests {
    use super::release_newer;

    #[test]
    fn date_revisions_follow_the_base_and_each_other() {
        assert!(release_newer("0.4.3-2026.12.29.01", "0.4.3"));
        assert!(release_newer("0.4.3-2026.12.29.02", "0.4.3-2026.12.29.01"));
        assert!(release_newer("0.4.3-2026.12.30.01", "0.4.3-2026.12.29.99"));
        assert!(!release_newer("0.4.3", "0.4.3-2026.12.29.01"));
        assert!(!release_newer("0.4.3.1", "0.4.3-2026.12.29.01"));
    }
}
