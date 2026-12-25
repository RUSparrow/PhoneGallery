//! Quiet updates, the same as in ../updater.py: the window shows a badge when a newer version is out, "Update"
//! downloads the new exe next to the running one, checks its size and SHA-256, swaps the files and starts it.
//! A running exe can't be overwritten on Windows, but it can be renamed: it becomes "<name>.old" and the new
//! version deletes it.
//!
//! PHONEGALLERY_UPDATE_URL=<url of a JSON like GitHub's releases/latest> overrides the source (for testing).

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};

use crate::{log, sys};

const REPO: &str = "RUSparrow/PhoneGallery";
const ASSET: &str = "PhoneGallery-Rust.exe";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const FIRST_CHECK: Duration = Duration::from_secs(8);
const RECHECK: Duration = Duration::from_secs(6 * 3600);
const MAX_SIZE: u64 = 200 << 20;

#[derive(Clone, Debug, PartialEq)]
struct Asset {
    url: String,
    size: u64,
    sha256: String,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Idle,
    Available,
    Downloading,
    Restarting,
}

struct Upd {
    phase: Phase,
    version: String,
    notes: String,
    page: String,
    asset: Option<Asset>,
    done: u64,
    error: Option<String>,
}

static CANCEL: AtomicBool = AtomicBool::new(false);

fn upd() -> &'static Mutex<Upd> {
    static U: OnceLock<Mutex<Upd>> = OnceLock::new();
    U.get_or_init(|| {
        Mutex::new(Upd {
            phase: Phase::Idle,
            version: String::new(),
            notes: String::new(),
            page: String::new(),
            asset: None,
            done: 0,
            error: None,
        })
    })
}

pub fn public() -> Value {
    let u = upd().lock().unwrap();
    let state = match u.phase {
        Phase::Idle => "idle",
        Phase::Available => "available",
        Phase::Downloading => "downloading",
        Phase::Restarting => "restarting",
    };
    json!({"state": state, "version": u.version, "notes": u.notes, "page": u.page, "done": u.done,
           "total": u.asset.as_ref().map_or(0, |a| a.size), "error": u.error, "local": VERSION,
           "can_install": u.asset.is_some()})
}

pub fn start(enabled: fn() -> bool) {
    std::thread::spawn(move || {
        remove_old();
        std::thread::sleep(FIRST_CHECK);
        loop {
            if enabled() {
                if let Err(e) = check() {
                    log(&format!("update check: {e}")); // offline or rate-limited: quietly try again later
                }
            }
            std::thread::sleep(RECHECK);
        }
    });
}

pub fn check() -> Result<(), String> {
    if matches!(upd().lock().unwrap().phase, Phase::Downloading | Phase::Restarting) {
        return Ok(());
    }
    let api = std::env::var("PHONEGALLERY_UPDATE_URL")
        .unwrap_or_else(|_| format!("https://api.github.com/repos/{REPO}/releases/latest"));
    let mut body = vec![];
    get(&api, &mut |ch| {
        body.extend_from_slice(ch);
        if body.len() > 4 << 20 { Err("слишком длинный ответ".into()) } else { Ok(()) }
    })?;
    let rel: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    let Some((version, notes, page, asset)) = newer_release(&rel, VERSION) else { return Ok(()) };
    let mut u = upd().lock().unwrap();
    if matches!(u.phase, Phase::Idle | Phase::Available) {
        (u.version, u.notes, u.page, u.asset, u.error) = (version, notes, page, asset, None);
        u.phase = Phase::Available;
    }
    Ok(())
}

const BUSY: &str = "Идёт перенос или удаление. Обновите, когда они закончатся.";

pub fn install(busy: fn() -> bool) -> Result<(), String> {
    let asset = {
        let mut u = upd().lock().unwrap();
        let Some(asset) = u.asset.clone().filter(|_| u.phase == Phase::Available) else {
            return Err("Обновление сейчас недоступно".into());
        };
        if busy() {
            return Err(BUSY.into());
        }
        CANCEL.store(false, Ordering::SeqCst);
        (u.phase, u.done, u.error) = (Phase::Downloading, 0, None);
        asset
    };
    std::thread::spawn(move || {
        let r = std::env::current_exe().map_err(|e| e.to_string()).and_then(|exe| {
            let new = with_suffix(&exe, ".new");
            let r = download(&asset, &new).and_then(|()| {
                if busy() {
                    return Err(BUSY.into());
                }
                upd().lock().unwrap().phase = Phase::Restarting;
                swap_and_start(&exe, &new)
            });
            if r.is_err() {
                let _ = fs::remove_file(&new);
            }
            r
        });
        if let Err(e) = r {
            let cancelled = CANCEL.load(Ordering::SeqCst);
            if !cancelled {
                log(&format!("update failed: {e}"));
            }
            let mut u = upd().lock().unwrap();
            u.phase = Phase::Available;
            u.error = (!cancelled).then_some(e);
            return;
        }
        std::thread::sleep(Duration::from_secs(1)); // let the window read the "restarting" state
        log("updated, restarting");
        std::process::exit(0);
    });
    Ok(())
}

pub fn cancel() {
    CANCEL.store(true, Ordering::SeqCst);
}

const NO_ACCESS: &str = "В папку с программой нельзя записать. Перенесите exe в другую папку, например на рабочий стол.";

fn io_err(e: std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::PermissionDenied { NO_ACCESS.into() } else { e.to_string() }
}

fn download(asset: &Asset, path: &Path) -> Result<(), String> {
    let mut f = File::create(path).map_err(io_err)?;
    let mut sha = sys::Sha256::new()?;
    let mut done = 0u64;
    get(&asset.url, &mut |ch| {
        if CANCEL.load(Ordering::SeqCst) {
            return Err("отменено".into());
        }
        done += ch.len() as u64;
        if done > asset.size {
            return Err("Файл больше, чем должен быть".into());
        }
        f.write_all(ch).map_err(|e| e.to_string())?;
        sha.update(ch)?;
        upd().lock().unwrap().done = done;
        Ok(())
    })?;
    f.sync_all().map_err(|e| e.to_string())?;
    if done != asset.size {
        return Err("Файл скачался не полностью".into());
    }
    if sha.finish()? != asset.sha256 {
        return Err("Контрольная сумма файла не совпала".into());
    }
    Ok(())
}

fn get(url: &str, on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), String>) -> Result<(), String> {
    if !(url.starts_with("https://") || url.starts_with("http://127.0.0.1:")) {
        return Err("Небезопасный адрес обновления".into());
    }
    sys::http_get(url, &format!("PhoneGallery/{VERSION}"), on_chunk)
}

/// "v1.4.0" -> [1, 4, 0], empty when it is not a version.
fn parse_version(s: &str) -> Vec<u32> {
    let s = s.trim();
    s.strip_prefix('v').unwrap_or(s).split('.').map(|p| p.parse().ok()).collect::<Option<_>>().unwrap_or_default()
}

fn is_newer(remote: &str, local: &str) -> bool {
    let (mut r, mut l) = (parse_version(remote), parse_version(local));
    let n = r.len().max(l.len());
    let ok = !r.is_empty();
    r.resize(n, 0);
    l.resize(n, 0);
    ok && r > l
}

/// The first lines of the release notes as plain text.
fn short_notes(body: &str) -> String {
    let link = regex::Regex::new(r"\[([^\]]+)\]\([^)]*\)").unwrap();
    body.lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !["#", "---", "|", "```"].iter().any(|p| s.starts_with(p)))
        .take(5)
        .map(|s| {
            let s = link.replace_all(s, "$1").replace(['*', '_', '`'], "");
            s.trim_start_matches(['-', '•', ' ']).trim().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn newer_release(rel: &Value, local: &str) -> Option<(String, String, String, Option<Asset>)> {
    let tag = rel["tag_name"].as_str()?;
    if rel["draft"] == true || rel["prerelease"] == true || !is_newer(tag, local) {
        return None;
    }
    let asset = rel["assets"].as_array().into_iter().flatten().find(|a| a["name"] == ASSET).and_then(|a| {
        Some(Asset {
            url: a["browser_download_url"].as_str()?.to_string(),
            size: a["size"].as_u64().filter(|s| (1..=MAX_SIZE).contains(s))?,
            // without a checksum the file is not installed, only the page is offered
            sha256: a["digest"].as_str()?.strip_prefix("sha256:")?.to_lowercase(),
        })
    });
    let s = |k: &str| rel[k].as_str().unwrap_or("").to_string();
    Some((tag.trim_start_matches('v').to_string(), short_notes(&s("body")), s("html_url"), asset))
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    s.into()
}

fn swap_and_start(exe: &Path, new: &Path) -> Result<(), String> {
    let old = with_suffix(exe, ".old");
    if old.exists() {
        fs::remove_file(&old).map_err(io_err)?;
    }
    fs::rename(exe, &old).map_err(io_err)?;
    let r = fs::rename(new, exe).and_then(|()| {
        Command::new(exe)
            .args(std::env::args_os().skip(1).filter(|a| a != "--updated"))
            .arg("--updated")
            .current_dir(exe.parent().unwrap_or(Path::new(".")))
            .spawn()
    });
    if let Err(e) = r {
        let _ = fs::rename(exe, new);
        let _ = fs::rename(&old, exe);
        return Err(io_err(e));
    }
    Ok(())
}

/// Delete the previous version left by an update. It may still be closing.
fn remove_old() {
    let Ok(exe) = std::env::current_exe() else { return };
    let old = with_suffix(&exe, ".old");
    for _ in 0..15 {
        if !old.exists() || fs::remove_file(&old).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(is_newer("v0.5.0", "0.4.0"));
        assert!(is_newer("v0.10", "0.9.9"));
        assert!(is_newer("1.0.1", "1.0"));
        for t in ["v0.4.0", "v0.4", "0.3.9", "", "latest", "v0.5.0-beta"] {
            assert!(!is_newer(t, "0.4.0"), "{t}");
        }
    }

    #[test]
    fn releases() {
        let mut rel = json!({"tag_name": "v9.0.0", "html_url": "https://x", "body": "## Новое\n- **Раз** [два](https://y)\n",
            "assets": [{"name": "PhoneGallery.exe", "size": 5, "browser_download_url": "https://a", "digest": "sha256:AA"},
                       {"name": ASSET, "size": 7, "browser_download_url": "https://b", "digest": "sha256:BB"}]});
        let (v, notes, _, a) = newer_release(&rel, "0.4.0").unwrap();
        assert_eq!((v.as_str(), notes.as_str()), ("9.0.0", "Раз два"));
        assert_eq!(a, Some(Asset { url: "https://b".into(), size: 7, sha256: "bb".into() }));
        rel["assets"][1]["digest"] = json!(null);
        assert_eq!(newer_release(&rel, "0.4.0").unwrap().3, None);
        rel["prerelease"] = json!(true);
        assert!(newer_release(&rel, "0.4.0").is_none());
    }

    #[test]
    fn sha256() {
        let mut h = sys::Sha256::new().unwrap();
        h.update(b"ab").unwrap();
        h.update(b"c").unwrap();
        assert_eq!(h.finish().unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
