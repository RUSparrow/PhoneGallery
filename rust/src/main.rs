//! PhoneGallery (Rust build) — browse a phone's photos/videos like a gallery and copy them to a disk.
//! Same HTTP API and UI (../static) as the Python version.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod media;
mod net;
mod sys;
mod update;
mod wpd;

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{Local, NaiveDateTime, TimeZone};
use serde_json::{json, Map, Value};
use tiny_http::{Header, Request, Response, Server, StatusCode};

const INDEX_HTML: &str = include_str!("../../static/index.html");
const APP_JS: &str = include_str!("../../static/app.js");
const TRASH_JS: &str = include_str!("../../static/trash.js");
const UPDATE_JS: &str = include_str!("../../static/update.js");
const HEIC_JS: &str = include_str!("../../static/heic.js");
const LIBHEIF_JS: &str = include_str!("../../static/libheif/libheif.js");
const LIBHEIF_WASM: &[u8] = include_bytes!("../../static/libheif/libheif.wasm");
const VIEWER_JS: &str = include_str!("../../static/viewer.js");
const STYLE_CSS: &str = include_str!("../../static/style.css");
const PHONE_APK: &[u8] = include_bytes!("../../static/PhoneGallery.apk");
const WIFI_HTML: &str = include_str!("../../static/wifi.html");

// ---------------------------------------------------------------- basics
fn now_f() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn log(msg: &str) {
    let _ = writeln!(std::io::stderr(), "{} {}", Local::now().format("%H:%M:%S"), msg);
}

struct Paths {
    data: PathBuf,
    thumbs: PathBuf,
    vcache: PathBuf,
}

fn paths() -> &'static Paths {
    static P: OnceLock<Paths> = OnceLock::new();
    P.get_or_init(|| {
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        let data = base.join("PhoneGallery");
        let p = Paths { thumbs: data.join("thumbs"), vcache: data.join("videocache"), data };
        for d in [&p.data, &p.thumbs, &p.vcache] {
            let _ = fs::create_dir_all(d);
        }
        p
    })
}

fn port() -> u16 {
    std::env::var("PHONEGALLERY_PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(8765)
}

fn ffmpeg() -> Option<&'static PathBuf> {
    static F: OnceLock<Option<PathBuf>> = OnceLock::new();
    F.get_or_init(sys::find_ffmpeg).as_ref()
}

// ---------------------------------------------------------------- persistence
struct JsonFile {
    path: PathBuf,
    data: Mutex<Map<String, Value>>,
}

/// Parse settings.json / ledger.json. Notepad and PowerShell write UTF-8 with a BOM, which serde_json rejects.
fn parse_json_object(txt: &str) -> Option<Map<String, Value>> {
    serde_json::from_str::<Value>(txt.trim_start_matches('\u{feff}')).ok()?.as_object().cloned()
}

impl JsonFile {
    fn load(path: PathBuf) -> JsonFile {
        let data = match fs::read(&path) {
            Err(_) => Map::new(), // no file yet
            Ok(bytes) => match String::from_utf8(bytes).ok().as_deref().and_then(parse_json_object) {
                Some(m) => m,
                None => {
                    // Keep a copy: the next save() would otherwise overwrite the user's data with an empty object.
                    let bad = path.with_extension("json.bad");
                    let _ = fs::copy(&path, &bad);
                    log(&format!("cannot read {}, saved a copy as {}", path.display(), bad.display()));
                    Map::new()
                }
            },
        };
        JsonFile { path, data: Mutex::new(data) }
    }
    fn save(&self) {
        let txt = serde_json::to_string_pretty(&*self.data.lock().unwrap()).unwrap_or_default();
        let tmp = self.path.with_extension("json.tmp");
        if fs::write(&tmp, txt).is_ok() {
            let _ = fs::rename(&tmp, &self.path);
        }
    }
}

fn settings() -> &'static JsonFile {
    static S: OnceLock<JsonFile> = OnceLock::new();
    S.get_or_init(|| {
        let f = JsonFile::load(paths().data.join("settings.json"));
        {
            let mut d = f.data.lock().unwrap();
            d.entry("dest").or_insert(json!(""));
            d.entry("layout").or_insert(json!("month"));
        }
        f
    })
}

fn ledger() -> &'static JsonFile {
    static L: OnceLock<JsonFile> = OnceLock::new();
    L.get_or_init(|| JsonFile::load(paths().data.join("ledger.json")))
}

/// Phones paired over Wi-Fi: {phone id: {"name", "key", "fp", "host"}}
fn phones() -> &'static JsonFile {
    static P: OnceLock<JsonFile> = OnceLock::new();
    P.get_or_init(|| JsonFile::load(paths().data.join("phones.json")))
}

fn setting(k: &str) -> String {
    settings().data.lock().unwrap().get(k).and_then(|v| v.as_str()).unwrap_or("").to_string()
}

fn layout() -> String {
    let l = setting("layout");
    if l.is_empty() {
        "month".into()
    } else {
        l
    }
}

// ---------------------------------------------------------------- device state
/// A phone on the cable or on Wi-Fi.
enum Device {
    Usb(wpd::Device),
    Net(net::Phone),
}

enum DevStream<'a> {
    Usb(wpd::Stream<'a>),
    Net(net::Body),
}

impl DevStream<'_> {
    /// Next chunk; empty slice at the end.
    fn next_chunk(&mut self) -> Result<&[u8], String> {
        match self {
            DevStream::Usb(s) => s.next_chunk(),
            DevStream::Net(b) => b.next_chunk(),
        }
    }
}

impl Device {
    fn pnp_id(&self) -> &str {
        match self {
            Device::Usb(d) => &d.pnp_id,
            Device::Net(p) => &p.pnp_id,
        }
    }
    fn close(&self) {
        match self {
            Device::Usb(d) => d.close(),
            Device::Net(p) => p.close(),
        }
    }
    fn open_stream(&self, oid: &str, thumb: bool) -> Result<DevStream<'_>, String> {
        Ok(match self {
            Device::Usb(d) => DevStream::Usb(d.open_stream(oid, thumb)?),
            Device::Net(p) => DevStream::Net(p.open_stream(oid, thumb)?),
        })
    }
    fn read_all(&self, oid: &str, thumb: bool) -> Result<Vec<u8>, String> {
        let mut s = self.open_stream(oid, thumb)?;
        let mut out = Vec::new();
        loop {
            let ch = s.next_chunk()?;
            if ch.is_empty() {
                return Ok(out);
            }
            out.extend_from_slice(ch);
        }
    }
}

#[derive(Clone)]
struct Item {
    i: usize,
    oid: String,
    /// Set when the item comes from a folder on this PC and not from a phone.
    file: Option<PathBuf>,
    name: String,
    size: u64,
    path: String,
    kind: &'static str,
    source: String,
    date: NaiveDateTime,
    dsrc: &'static str,
    copied: bool,
    /// Name the file has on the phone now: in the trash it differs from `name`.
    file_name: String,
    /// In the phone's trash.
    trashed: bool,
    deleted: bool,
}

impl Item {
    fn key(&self) -> String {
        format!("{}|{}", self.name, self.size)
    }
    fn public(&self) -> Value {
        let mut v = json!({"i": self.i, "name": self.name, "size": self.size, "path": self.path, "kind": self.kind,
               "source": self.source, "date": self.date.format("%Y-%m-%dT%H:%M:%S").to_string(),
               "dsrc": self.dsrc, "copied": self.copied});
        if self.trashed {
            v["trashed"] = json!(true);
        }
        if self.deleted {
            v["deleted"] = json!(true);
        }
        v
    }
    fn rel(&self, layout: &str) -> PathBuf {
        media::dest_rel_path(&self.name, &self.path, &self.date, layout)
    }
}

struct St {
    device: Option<Arc<Device>>,
    device_name: String,
    serial: String,
    /// Folder on this PC shown instead of a phone.
    local: Option<PathBuf>,
    /// The folder was opened by itself at start: a phone may replace it.
    local_auto: bool,
    items: Vec<Item>,
    scan: Value,
    gen: u64,
}

fn state() -> &'static Mutex<St> {
    static S: OnceLock<Mutex<St>> = OnceLock::new();
    S.get_or_init(|| {
        Mutex::new(St {
            device: None,
            device_name: String::new(),
            serial: String::new(),
            local: None,
            local_auto: false,
            items: vec![],
            scan: json!({"state": "idle", "folders": 0, "current": "", "error": null, "started": 0}),
            gen: 0,
        })
    })
}

fn device() -> Option<Arc<Device>> {
    state().lock().unwrap().device.clone()
}

fn serial_from_pnp(pnp: &str) -> String {
    if net::is_net(pnp) {
        return pnp.to_string();
    }
    pnp.split('#').nth(2).unwrap_or(pnp).to_string()
}

/// What is needed to talk to a phone, None if it is not paired. A phone paired before 0.6 has no "fp":
/// its key was sent in the open to whoever answered, so it is not used any more.
fn paired(id: &str) -> Option<net::Access> {
    let p = phones().data.lock().unwrap();
    let s = |k: &str| p.get(id)?[k].as_str().filter(|v| !v.is_empty()).map(String::from);
    Some(net::Access { key: s("key")?, fp: s("fp")? })
}

fn open_net_phone(id: &str) -> Result<net::Phone, String> {
    let known = |k: &str| phones().data.lock().unwrap().get(id).and_then(|p| p[k].as_str()).map(String::from);
    let access = paired(id).ok_or("Этот телефон ещё не подключён по Wi-Fi")?;
    let dev = net::Phone::open(id, access).inspect_err(|e| {
        if e == net::UNPAIRED {
            phones().data.lock().unwrap().remove(id);
            phones().save();
        }
    })?;
    if let Some(host) = net::get(id).map(|f| f.addr.ip().to_string()).filter(|h| known("host").as_ref() != Some(h)) {
        if let Some(p) = phones().data.lock().unwrap().get_mut(id) {
            p["host"] = json!(host);
        }
        phones().save();
    }
    Ok(dev)
}

/// Paired phones that are on the network now, in the form of wpd::list_devices().
fn net_devices() -> Vec<(String, String)> {
    net::fresh().into_iter().filter(|f| paired(&f.id).is_some()).map(|f| (format!("{}{}", net::PREFIX, f.id), net_name(&f))).collect()
}

fn net_name(f: &net::Found) -> String {
    format!("📶 {}", f.name)
}

fn connect(pnp: &str, name: &str) -> Result<(), String> {
    let dev = Arc::new(match pnp.strip_prefix(net::PREFIX) {
        Some(id) => Device::Net(open_net_phone(id)?),
        None => Device::Usb(wpd::Device::open(pnp)?),
    });
    {
        let mut s = state().lock().unwrap();
        if let Some(old) = s.device.take() {
            old.close();
        }
        s.device = Some(dev);
        s.device_name = name.to_string();
        s.serial = serial_from_pnp(pnp);
        s.local = None;
        s.items.clear();
        s.gen += 1;
    }
    start_scan();
    Ok(())
}

fn folder_name(p: &str) -> String {
    Path::new(p).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.to_string())
}

/// Folders offered for offline viewing: the last opened one and the transfer destination.
fn known_folders() -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for p in [setting("folder"), setting("dest")] {
        if !p.is_empty() && Path::new(&p).is_dir() && !out.iter().any(|x| x.to_lowercase() == p.to_lowercase()) {
            out.push(p);
        }
    }
    out
}

/// Show a folder of this PC as the gallery, no phone needed.
fn open_folder(path: &str, auto: bool) -> Result<(), String> {
    {
        let t = transfer().lock().unwrap();
        if t["state"] == "running" || deleting() {
            return Err("Дождитесь конца переноса или удаления, потом откройте папку".into());
        }
        let mut s = state().lock().unwrap();
        if let Some(old) = s.device.take() {
            old.close();
        }
        s.device_name = folder_name(path);
        s.serial.clear();
        s.local = Some(PathBuf::from(path));
        s.local_auto = auto;
        s.items.clear();
        s.gen += 1;
    }
    if !auto {
        settings().data.lock().unwrap().insert("folder".into(), json!(path));
        settings().save();
    }
    start_scan();
    Ok(())
}

const SKIP_DIRS: &[&str] = &["android/data", "android/obb", "lost.dir"];
const PRIORITY: &[&str] = &["dcim", "pictures", "movies", "download", "documents", "telegram", "whatsapp"];

fn start_scan() {
    let (gen, dev, local) = {
        let mut s = state().lock().unwrap();
        let (dev, local) = (s.device.clone(), s.local.clone());
        if dev.is_none() && local.is_none() {
            // Nothing to scan: never leave the UI showing "scanning" forever.
            s.scan = json!({"state": "idle", "folders": 0, "current": "", "error": null, "started": 0});
            return;
        }
        s.scan = json!({"state": "scanning", "folders": 0, "current": "", "error": null, "started": now_f()});
        (s.gen, dev, local)
    };
    std::thread::spawn(move || {
        wpd::com_init();
        let t0 = Instant::now();
        let r = match (&local, dev.as_deref()) {
            (Some(root), _) => scan_local(root, gen),
            (None, Some(Device::Usb(dev))) => scan(dev, gen),
            (None, Some(Device::Net(p))) => scan_net(p, gen),
            (None, None) => Ok(()),
        };
        let mut s = state().lock().unwrap();
        if s.gen != gen {
            return;
        }
        match r {
            Ok(()) => {
                s.scan["state"] = json!("done");
                s.scan["current"] = json!("");
                log(&format!("scan done: {} items in {:.1}s", s.items.len(), t0.elapsed().as_secs_f64()));
            }
            Err(e) => {
                s.scan["state"] = json!("error");
                s.scan["error"] = json!(e);
            }
        }
    });
}

fn scan_local(root: &Path, gen: u64) -> Result<(), String> {
    if !root.is_dir() {
        return Err("папка не найдена".into());
    }
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((folder, rel)) = stack.pop() {
        {
            let mut s = state().lock().unwrap();
            if s.gen != gen {
                return Ok(());
            }
            let f = s.scan["folders"].as_u64().unwrap_or(0) + 1;
            s.scan["folders"] = json!(f);
            s.scan["current"] = json!(rel);
        }
        let Ok(entries) = fs::read_dir(&folder) else { continue }; // no access
        let mut found = vec![];
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Ok(ft) = e.file_type() else { continue };
            // is_symlink is also true for junctions
            if name.starts_with(['.', '$']) || ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                let sub = if rel.is_empty() { name } else { format!("{rel}/{name}") };
                if !SKIP_DIRS.contains(&sub.to_lowercase().as_str()) {
                    stack.push((e.path(), sub));
                }
                continue;
            }
            let Some(kind) = media::kind_of(&name, false, false) else { continue };
            let Ok(meta) = e.metadata() else { continue };
            if meta.len() == 0 {
                continue;
            }
            let (date, dsrc) = match media::date_from_name(&name) {
                Some(d) => (d, "name"),
                None => (meta.modified().map(|t| chrono::DateTime::<Local>::from(t).naive_local()).unwrap_or_default(), "mtime"),
            };
            found.push(Item {
                i: 0,
                oid: String::new(),
                file: Some(e.path()),
                size: meta.len(),
                path: rel.clone(),
                kind,
                source: media::local_source_of(&rel, &name),
                name,
                date,
                dsrc,
                copied: true,
                file_name: String::new(),
                trashed: false,
                deleted: false,
            });
        }
        let mut s = state().lock().unwrap();
        if s.gen != gen {
            return Ok(());
        }
        for mut it in found {
            it.i = s.items.len();
            s.items.push(it);
        }
    }
    Ok(())
}

fn scan(dev: &wpd::Device, gen: u64) -> Result<(), String> {
    for st in dev.children("DEVICE")? {
        let mut tops: Vec<(String, wpd::Info)> =
            dev.children(&st)?.into_iter().filter_map(|c| dev.info(&c).ok().map(|i| (c, i))).collect();
        let order = |n: &str| PRIORITY.iter().position(|p| *p == n.to_lowercase()).unwrap_or(99);
        tops.sort_by_key(|(_, i)| order(&i.name));
        for (oid, info) in tops {
            if state().lock().unwrap().gen != gen {
                return Ok(());
            }
            visit(dev, &oid, &info, "", gen);
        }
    }
    Ok(())
}

fn scan_net(phone: &net::Phone, gen: u64) -> Result<(), String> {
    phone.files(|e| match e {
        net::Entry::Dir(d) => {
            let mut s = state().lock().unwrap();
            if s.gen != gen {
                return false;
            }
            let f = s.scan["folders"].as_u64().unwrap_or(0) + 1;
            s.scan["folders"] = json!(f);
            s.scan["current"] = json!(d);
            true
        }
        net::Entry::File { id, size, mtime_ms } => {
            let full = id.split_once(':').map_or("", |x| x.1);
            let (path, name) = full.rsplit_once('/').unwrap_or(("", full));
            let Some(kind) = media::kind_of(media::untrashed_name(name).unwrap_or(name), false, false) else { return true };
            let modified = Local.timestamp_millis_opt(mtime_ms.max(0)).single().map(|d| d.naive_local());
            add_item(gen, &id, name, size, path, kind, modified)
        }
    })
}

fn visit(dev: &wpd::Device, oid: &str, info: &wpd::Info, path: &str, gen: u64) {
    let name = &info.name;
    if info.ctype == Some(wpd::CT_FOLDER) || info.ctype == Some(wpd::CT_FUNC) {
        let sub = if path.is_empty() { name.clone() } else { format!("{path}/{name}") };
        if name.starts_with('.') || SKIP_DIRS.contains(&sub.to_lowercase().as_str()) {
            return;
        }
        {
            let mut s = state().lock().unwrap();
            if s.gen != gen {
                return;
            }
            let f = s.scan["folders"].as_u64().unwrap_or(0) + 1;
            s.scan["folders"] = json!(f);
            s.scan["current"] = json!(sub);
        }
        let Ok(kids) = dev.children(oid) else { return };
        for c in kids {
            if state().lock().unwrap().gen != gen {
                return;
            }
            if let Ok(ci) = dev.info(&c) {
                visit(dev, &c, &ci, &sub, gen);
            }
        }
        return;
    }
    let name = media::untrashed_name(name).unwrap_or(name);
    if name.starts_with('.') || info.size == 0 {
        return;
    }
    let Some(kind) = media::kind_of(name, info.ctype == Some(wpd::CT_IMAGE), info.ctype == Some(wpd::CT_VIDEO))
    else {
        return;
    };
    add_item(gen, oid, &info.name, info.size, path, kind, info.modified);
}

/// false when the list is no longer needed: another device or a rescan.
fn add_item(gen: u64, oid: &str, file_name: &str, size: u64, path: &str, kind: &'static str, modified: Option<NaiveDateTime>) -> bool {
    let trashed = media::untrashed_name(file_name);
    let name = trashed.unwrap_or(file_name); // in the phone's trash: listed there under its own name
    let (date, dsrc) = match media::date_from_name(name) {
        Some(d) => (d, "name"),
        None => (modified.unwrap_or_default(), "mtime"),
    };
    let mut it = Item {
        i: 0,
        oid: oid.to_string(),
        file: None,
        name: name.to_string(),
        size,
        path: path.to_string(),
        kind,
        source: media::source_of(path, name),
        date,
        dsrc,
        copied: false,
        file_name: file_name.to_string(),
        trashed: trashed.is_some(),
        deleted: false,
    };
    let mut s = state().lock().unwrap();
    if s.gen != gen {
        return false;
    }
    it.i = s.items.len();
    it.copied = copied_path(&s.serial, &it).is_some();
    s.items.push(it);
    true
}

fn file_size(p: &Path) -> Option<u64> {
    fs::metadata(p).ok().filter(|m| m.is_file()).map(|m| m.len())
}

/// Where this item already lives on the PC (ledger or expected destination).
fn copied_path(serial: &str, it: &Item) -> Option<PathBuf> {
    if let Some(f) = &it.file {
        return f.exists().then(|| f.clone()); // shown from a folder on this PC
    }
    // The same phone has another serial over USB than over Wi-Fi, so for Wi-Fi look at everything copied so far.
    let led: Vec<PathBuf> = {
        let (l, key) = (ledger().data.lock().unwrap(), it.key());
        l.iter()
            .filter(|(s, _)| *s == serial || net::is_net(serial))
            .filter_map(|(_, m)| m.get(&key).and_then(|v| v.as_str()).map(PathBuf::from))
            .collect()
    };
    if let Some(p) = led.into_iter().find(|p| p.exists()) {
        return Some(p);
    }
    let dest = setting("dest");
    if !dest.is_empty() {
        let cand = Path::new(&dest).join(it.rel(&layout()));
        if file_size(&cand) == Some(it.size) {
            return Some(cand);
        }
    }
    None
}

fn serial() -> String {
    state().lock().unwrap().serial.clone()
}

fn refresh_copied() {
    let mut s = state().lock().unwrap();
    let serial = s.serial.clone();
    for it in s.items.iter_mut() {
        it.copied = copied_path(&serial, it).is_some();
    }
}

fn get_item(i: i64) -> Option<Item> {
    let s = state().lock().unwrap();
    if i >= 0 {
        s.items.get(i as usize).cloned()
    } else {
        None
    }
}

// ---------------------------------------------------------------- thumbnails / preview
fn safe_name(n: &str) -> String {
    n.chars().map(|c| if c.is_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect()
}

fn thumb_cache_path(it: &Item) -> PathBuf {
    let turned = if media::is_heic(&it.name) { "_t" } else { "" }; // up to 0.6.0 these were kept lying on their side
    paths().thumbs.join(format!("{}_{}{turned}.jpg", safe_name(&it.name), it.size))
}

fn vcache_path(it: &Item) -> PathBuf {
    paths().vcache.join(format!("{}_{}", it.size, safe_name(&it.name)))
}

fn vcache_ready(it: &Item) -> Option<PathBuf> {
    let p = vcache_path(it);
    (file_size(&p) == Some(it.size)).then_some(p)
}

/// Upper bound for one ffmpeg run, same as the Python build (`timeout=60`).
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(60);

/// Thumbnail of a file on this PC: from Windows itself, else from ffmpeg.
fn local_thumb(it: &Item, src: &Path, out: &Path) -> bool {
    // never let a half-written file into the cache
    let tmp = out.with_extension(format!("{:x}.jpg", sys::rand_u64()));
    let ok = (sys::shell_thumb(src, &tmp, 400) || video_thumb_from_file(src, &tmp, it.kind == "video"))
        && fs::rename(&tmp, out).is_ok();
    if !ok {
        let _ = fs::remove_file(&tmp);
    }
    ok
}

fn video_thumb_from_file(src: &Path, out: &Path, seek: bool) -> bool {
    static FF: Mutex<()> = Mutex::new(());
    let Some(ff) = ffmpeg() else { return false };
    let _g = FF.lock().unwrap_or_else(|e| e.into_inner());
    let run = |seek: bool| {
        use std::ffi::OsStr;
        let o = OsStr::new;
        let mut args: Vec<&OsStr> = vec![o("-y"), o("-loglevel"), o("error")];
        if seek {
            args.extend([o("-ss"), o("1")]);
        }
        args.extend([o("-i"), src.as_os_str(), o("-frames:v"), o("1"), o("-vf"), o("scale=320:-2"), out.as_os_str()]);
        sys::run_hidden(ff, &args, FFMPEG_TIMEOUT)
    };
    let mut res = run(seek);
    if seek && res.is_ok() && file_size(out).unwrap_or(0) == 0 {
        res = run(false);
    }
    if let Err(e) = res {
        // A killed ffmpeg may leave a truncated JPEG behind; never let it into the cache.
        let _ = fs::remove_file(out);
        log(&format!("ffmpeg thumbnail for {}: {e}", src.display()));
        return false;
    }
    file_size(out).unwrap_or(0) > 0
}

fn get_thumb(it: &Item) -> Option<Vec<u8>> {
    let cp = thumb_cache_path(it);
    if let Ok(d) = fs::read(&cp) {
        return Some(d);
    }
    if let Some(f) = &it.file {
        return if local_thumb(it, f, &cp) { fs::read(&cp).ok() } else { None };
    }
    if it.kind == "image" || net::is_net(&serial()) {
        // the app on the phone makes video thumbnails too
        let dev = device()?;
        if let Some(mut data) = dev.read_all(&it.oid, true).ok().filter(|d| !d.is_empty()) {
            if media::is_heic(&it.name) && matches!(&*dev, Device::Usb(_)) {
                // only the beginning of the photo, the turn is written there
                let turn = dev.open_stream(&it.oid, false).and_then(|mut s| s.next_chunk().map(media::heic_turn));
                match turn {
                    Ok(t) => data = media::turn_thumb(data, t),
                    Err(_) => return None,
                }
            }
            let _ = fs::write(&cp, &data);
            return Some(data);
        }
        if it.kind == "image" {
            return None;
        }
    }
    let local = copied_path(&serial(), it).or_else(|| vcache_ready(it))?;
    if video_thumb_from_file(&local, &cp, true) {
        return fs::read(&cp).ok();
    }
    None
}

fn vprep() -> &'static Mutex<HashMap<usize, Value>> {
    static V: OnceLock<Mutex<HashMap<usize, Value>>> = OnceLock::new();
    V.get_or_init(Default::default)
}

/// Make a local copy of a video so the browser can play/seek it (MTP streams can't seek).
fn prepare_video(it: Item) -> Value {
    let i = it.i;
    {
        let mut vp = vprep().lock().unwrap();
        // over Wi-Fi seeking works as is
        if copied_path(&serial(), &it).is_some() || vcache_ready(&it).is_some() || net::is_net(&serial()) {
            let v = json!({"done": it.size, "total": it.size, "state": "ready"});
            vp.insert(i, v.clone());
            return v;
        }
        if let Some(v) = vp.get(&i) {
            if v["state"] == "loading" {
                return v.clone();
            }
        }
        vp.insert(i, json!({"done": 0, "total": it.size, "state": "loading"}));
    }
    std::thread::spawn(move || {
        wpd::com_init();
        let r = (|| -> Result<(), String> {
            // keep the cache under 3 GB
            let mut files: Vec<(SystemTime, u64, PathBuf)> = fs::read_dir(&paths().vcache)
                .map_err(|e| e.to_string())?
                .filter_map(|e| e.ok())
                .filter_map(|e| e.metadata().ok().map(|m| (m.modified().unwrap_or(UNIX_EPOCH), m.len(), e.path())))
                .collect();
            files.sort();
            let mut total: u64 = files.iter().map(|f| f.1).sum();
            for (_, len, p) in files {
                if total + it.size <= 3 << 30 {
                    break;
                }
                let _ = fs::remove_file(p);
                total -= len;
            }
            let dev = device().ok_or("нет устройства")?;
            let p = vcache_path(&it);
            let part = p.with_extension("part");
            let mut f = File::create(&part).map_err(|e| e.to_string())?;
            let mut s = dev.open_stream(&it.oid, false)?;
            let mut done = 0u64;
            loop {
                let ch = s.next_chunk()?;
                if ch.is_empty() {
                    break;
                }
                f.write_all(ch).map_err(|e| e.to_string())?;
                done += ch.len() as u64;
                if let Some(v) = vprep().lock().unwrap().get_mut(&i) {
                    v["done"] = json!(done);
                }
            }
            drop(f);
            fs::rename(&part, &p).map_err(|e| e.to_string())?;
            Ok(())
        })();
        if let Some(v) = vprep().lock().unwrap().get_mut(&i) {
            v["state"] = json!(match &r {
                Ok(()) => "ready".to_string(),
                Err(e) => format!("error: {e}"),
            });
        }
        if r.is_ok() {
            get_thumb(&it);
        }
    });
    vprep().lock().unwrap().get(&i).cloned().unwrap_or(Value::Null)
}

// ---------------------------------------------------------------- transfer
fn transfer() -> &'static Mutex<Value> {
    static T: OnceLock<Mutex<Value>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(json!({"state": "idle"})))
}
static CANCEL: AtomicBool = AtomicBool::new(false);

fn unique_target(t: PathBuf) -> PathBuf {
    if !t.exists() {
        return t;
    }
    let stem = t.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = t.extension().map(|s| format!(".{}", s.to_string_lossy())).unwrap_or_default();
    let dir = t.parent().map(Path::to_path_buf).unwrap_or_default();
    (1..).map(|n| dir.join(format!("{stem} ({n}){ext}"))).find(|p| !p.exists()).unwrap()
}

fn set_mtime(p: &Path, dt: &NaiveDateTime) {
    if let Some(t) = Local.from_local_datetime(dt).earliest() {
        if t.timestamp() > 0 {
            if let Ok(f) = File::options().write(true).open(p) {
                let _ = f.set_modified(UNIX_EPOCH + Duration::from_secs(t.timestamp() as u64));
            }
        }
    }
}

fn start_transfer(ids: Vec<i64>, dest: String, layout: String) -> Result<(), String> {
    let mut st = transfer().lock().unwrap();
    if st["state"] == "running" {
        return Err("Перенос уже идёт".into());
    }
    if deleting() {
        return Err("Дождитесь конца удаления".into());
    }
    let (items, serial, gen) = {
        let s = state().lock().unwrap();
        let items: Vec<Item> =
            ids.iter().filter_map(|&i| if i >= 0 { s.items.get(i as usize).cloned() } else { None }).collect();
        (items, s.serial.clone(), s.gen)
    };
    let need: u64 = items.iter().filter(|it| copied_path(&serial, it).is_none()).map(|it| it.size).sum();
    fs::create_dir_all(&dest).map_err(|e| format!("Не удалось создать папку: {e}"))?;
    let free = sys::free_space(&dest);
    if need > free {
        let gb = |b: u64| format!("{:.2}", b as f64 / 1e9).replace('.', ",");
        return Err(format!("Не хватает места: нужно {} ГБ, свободно {} ГБ", gb(need), gb(free)));
    }
    CANCEL.store(false, Ordering::SeqCst);
    *st = json!({"state": "running", "total_files": items.len(), "done_files": 0, "copied": 0, "skipped": 0,
                 "total_bytes": items.iter().map(|i| i.size).sum::<u64>(), "done_bytes": 0, "current": "",
                 "cur_done": 0, "cur_total": 0, "errors": [], "started": now_f(), "dest": dest, "speed": 0});
    drop(st);
    std::thread::spawn(move || {
        wpd::com_init();
        run_transfer(items, PathBuf::from(dest), layout, serial, gen)
    });
    Ok(())
}

fn tset(f: impl FnOnce(&mut Value)) {
    f(&mut transfer().lock().unwrap());
}

fn incr(v: &mut Value, k: &str, by: u64) {
    v[k] = json!(v[k].as_u64().unwrap_or(0) + by);
}

fn mark_copied(serial: &str, gen: u64, it: &Item, path: &Path) {
    {
        let mut l = ledger().data.lock().unwrap();
        let m = l.entry(serial.to_string()).or_insert(json!({}));
        if let Some(m) = m.as_object_mut() {
            m.insert(it.key(), json!(path.to_string_lossy()));
        }
    }
    let mut s = state().lock().unwrap();
    if s.gen == gen {
        if let Some(x) = s.items.get_mut(it.i) {
            x.copied = true;
        }
    }
}

fn copy_one(it: &Item, part: &Path, speed: &mut VecDeque<(Instant, usize)>) -> Result<u64, String> {
    let dev = device().ok_or("телефон отключён")?;
    let mut f = File::create(part).map_err(|e| e.to_string())?;
    let mut s = dev.open_stream(&it.oid, false)?;
    let mut got = 0u64;
    loop {
        let ch = s.next_chunk()?;
        if ch.is_empty() {
            break;
        }
        f.write_all(ch).map_err(|e| e.to_string())?;
        got += ch.len() as u64;
        let now = Instant::now();
        speed.push_back((now, ch.len()));
        while speed.front().is_some_and(|(t, _)| now.duration_since(*t).as_secs_f64() > 4.0) {
            speed.pop_front();
        }
        let span = now.duration_since(speed.front().unwrap().0).as_secs_f64().max(0.5);
        let sp = speed.iter().map(|x| x.1).sum::<usize>() as f64 / span;
        tset(|v| {
            v["cur_done"] = json!(got);
            v["speed"] = json!(sp);
        });
        if CANCEL.load(Ordering::SeqCst) {
            return Err("cancel".into());
        }
    }
    f.sync_all().map_err(|e| e.to_string())?;
    Ok(got)
}

fn run_transfer(items: Vec<Item>, dest: PathBuf, layout: String, serial: String, gen: u64) {
    let mut speed = VecDeque::new();
    let mut last_save = Instant::now();
    let (mut ncopied, mut nskipped, mut nerr) = (0, 0, 0);
    for it in &items {
        if CANCEL.load(Ordering::SeqCst) {
            break;
        }
        tset(|v| {
            v["current"] = json!(it.name);
            v["cur_done"] = json!(0);
            v["cur_total"] = json!(it.size);
        });
        let mut target = dest.join(it.rel(&layout));
        let existing = copied_path(&serial, it);
        if existing.is_some() || file_size(&target) == Some(it.size) {
            mark_copied(&serial, gen, it, existing.as_deref().unwrap_or(&target));
            nskipped += 1;
            tset(|v| {
                incr(v, "skipped", 1);
                incr(v, "done_files", 1);
                incr(v, "done_bytes", it.size);
            });
            continue;
        }
        if let Some(dir) = target.parent() {
            let _ = fs::create_dir_all(dir);
        }
        target = unique_target(target);
        let part = PathBuf::from(format!("{}.part", target.display()));
        let mut ok = false;
        for attempt in 0..3 {
            if CANCEL.load(Ordering::SeqCst) {
                break;
            }
            let r = copy_one(it, &part, &mut speed).and_then(|got| {
                if got != it.size {
                    return Err(format!("размер не совпал: {got} из {}", it.size));
                }
                fs::rename(&part, &target).map_err(|e| e.to_string())
            });
            match r {
                Ok(()) => {
                    set_mtime(&target, &it.date);
                    ok = true;
                    break;
                }
                Err(e) => {
                    let _ = fs::remove_file(&part);
                    if CANCEL.load(Ordering::SeqCst) {
                        break;
                    }
                    if attempt == 2 {
                        nerr += 1;
                        log(&format!("transfer error {}: {e}", it.name));
                        tset(|v| {
                            if let Some(a) = v["errors"].as_array_mut() {
                                a.push(json!({"name": it.name, "error": e}));
                            }
                        });
                    } else {
                        std::thread::sleep(Duration::from_millis(1500));
                    }
                }
            }
        }
        if CANCEL.load(Ordering::SeqCst) {
            let _ = fs::remove_file(&part);
            break;
        }
        tset(|v| {
            incr(v, "done_files", 1);
            incr(v, "done_bytes", it.size);
            if ok {
                incr(v, "copied", 1);
            }
        });
        if ok {
            ncopied += 1;
            mark_copied(&serial, gen, it, &target);
            if it.kind == "video" && !thumb_cache_path(it).exists() {
                let it = it.clone();
                std::thread::spawn(move || {
                    get_thumb(&it);
                });
            }
        }
        if last_save.elapsed().as_secs() > 5 {
            ledger().save();
            last_save = Instant::now();
        }
    }
    ledger().save();
    let cancelled = CANCEL.load(Ordering::SeqCst);
    tset(|v| {
        v["state"] = json!(if cancelled { "cancelled" } else { "done" });
        v["current"] = json!("");
        v["finished"] = json!(now_f());
    });
    log(&format!("transfer finished: {ncopied} copied, {nskipped} skipped, {nerr} errors"));
}

// ---------------------------------------------------------------- deleting
fn deletion() -> &'static Mutex<Value> {
    static D: OnceLock<Mutex<Value>> = OnceLock::new();
    D.get_or_init(|| Mutex::new(json!({"state": "idle"})))
}
static DELETE_CANCEL: AtomicBool = AtomicBool::new(false);

fn deleting() -> bool {
    deletion().lock().unwrap()["state"] == "running"
}

#[derive(Clone, Copy, PartialEq)]
enum DelMode {
    /// Phone's trash or Windows Recycle Bin.
    Trash,
    Forever,
    /// Back from the phone's trash.
    Restore,
}

impl DelMode {
    fn parse(s: &str) -> Option<DelMode> {
        match s {
            "trash" => Some(DelMode::Trash),
            "forever" => Some(DelMode::Forever),
            "restore" => Some(DelMode::Restore),
            _ => None,
        }
    }
    fn name(self) -> &'static str {
        match self {
            DelMode::Trash => "trash",
            DelMode::Forever => "forever",
            DelMode::Restore => "restore",
        }
    }
    fn allows(self, it: &Item) -> bool {
        !it.deleted
            && match self {
                DelMode::Trash => !it.trashed,
                DelMode::Forever => true,
                DelMode::Restore => it.trashed,
            }
    }
}

fn start_delete(ids: &[usize], gen: Option<u64>, mode: DelMode, mode_name: &str) -> Result<(), String> {
    let t = transfer().lock().unwrap(); // held until the job is marked as running, so a transfer cannot start in between
    if t["state"] == "running" || deleting() {
        return Err("Дождитесь конца переноса или удаления".into());
    }
    let (items, dev, gen) = {
        let s = state().lock().unwrap();
        // numbers from an old list would point at other files
        if gen != Some(s.gen) || s.scan["state"] == "scanning" {
            return Err("Список файлов обновляется. Дождитесь конца сканирования и выберите заново.".into());
        }
        if mode == DelMode::Restore && s.local.is_some() {
            return Err("Файлы с ПК восстанавливаются из корзины Windows".into());
        }
        let items: Vec<Item> = ids.iter().filter_map(|&i| s.items.get(i).cloned()).collect();
        (items, s.device.clone(), s.gen)
    };
    if !items.iter().all(|it| mode.allows(it)) {
        return Err("Часть файлов уже удалена. Обновите список (⟳) и выберите заново.".into());
    }
    DELETE_CANCEL.store(false, Ordering::SeqCst);
    *deletion().lock().unwrap() = json!({"state": "running", "mode": mode_name, "gen": gen, "total": items.len(), "done": 0,
                                         "ids": [], "current": "", "errors": [], "started": now_f()});
    drop(t);
    std::thread::spawn(move || {
        wpd::com_init();
        run_delete(items, dev, gen, mode)
    });
    Ok(())
}

fn run_delete(items: Vec<Item>, dev: Option<Arc<Device>>, gen: u64, mode: DelMode) {
    let push = |k: &str, v: Value| {
        let mut d = deletion().lock().unwrap();
        if let Some(a) = d[k].as_array_mut() {
            a.push(v);
        }
        incr(&mut d, "done", 1);
    };
    for it in &items {
        if DELETE_CANCEL.load(Ordering::SeqCst) || state().lock().unwrap().gen != gen {
            break;
        }
        deletion().lock().unwrap()["current"] = json!(it.name);
        let r = match (&it.file, &dev) {
            (Some(f), _) => delete_local(f, it.size, mode).map(|_| None),
            (None, Some(d)) => delete_on_phone(d, it, mode),
            (None, None) => Err("телефон отключён".into()),
        };
        match r {
            Ok(moved) => {
                let mut s = state().lock().unwrap();
                if s.gen == gen {
                    if let Some(x) = s.items.get_mut(it.i) {
                        match moved {
                            Some(m) => {
                                x.oid = m.oid;
                                x.name = m.name;
                                x.file_name = m.file_name;
                                x.trashed = mode == DelMode::Trash;
                            }
                            None => x.deleted = true,
                        }
                    }
                }
                drop(s);
                push("ids", json!(it.i));
            }
            Err(e) => {
                log(&format!("delete error {}: {e}", it.name));
                push("errors", json!({"name": it.name, "error": e}));
            }
        }
    }
    let mut d = deletion().lock().unwrap();
    d["state"] = json!(if d["done"] == d["total"] { "done" } else { "cancelled" });
    d["current"] = json!("");
    d["finished"] = json!(now_f());
}

/// A complete copy is on the PC right now (the `copied` marks are as old as the scan).
fn has_full_copy(it: &Item) -> bool {
    copied_path(&serial(), it).and_then(|p| file_size(&p)) == Some(it.size)
}

fn delete_local(f: &Path, size: u64, mode: DelMode) -> Result<(), String> {
    // the file may have been replaced since the scan: only delete the one the user saw
    match file_size(f) {
        None => return Err("файла уже нет в папке".into()),
        Some(n) if n != size => return Err("файл изменился после сканирования, обновите список".into()),
        _ => {}
    }
    if mode == DelMode::Forever {
        fs::remove_file(f).map_err(|e| e.to_string())
    } else {
        sys::recycle(f)
    }
}

/// Where a file is on the phone after going to the trash or back.
struct Moved {
    oid: String,
    name: String,
    file_name: String,
}

/// Returns None when the file is gone for good.
fn delete_on_phone(dev: &Device, it: &Item, mode: DelMode) -> Result<Option<Moved>, String> {
    let dev = match dev {
        Device::Usb(d) => d,
        Device::Net(p) => {
            // the app compares the name and the size itself
            let oid = p.change(&it.oid, it.size, mode.name())?;
            return Ok(oid.map(|oid| {
                let file_name = oid.rsplit(['/', ':']).next().unwrap_or_default().to_string();
                // another file may have taken the old name while this one was in the trash
                let name = if mode == DelMode::Restore { file_name.clone() } else { it.name.clone() };
                Moved { oid, name, file_name }
            }));
        }
    };
    let info = dev.info(&it.oid).map_err(|_| "файл не найден на телефоне, обновите список")?;
    if info.name != it.file_name || info.size != it.size {
        return Err("файл изменился после сканирования, обновите список".into());
    }
    let name = match mode {
        DelMode::Forever => return dev.delete(&it.oid).map(|_| None),
        DelMode::Trash => media::trashed_name(&it.name, now_f() as i64),
        DelMode::Restore => it.name.clone(),
    };
    dev.rename(&it.oid, &name)?;
    Ok(Some(Moved { oid: it.oid.clone(), name: it.name.clone(), file_name: name }))
}

// ---------------------------------------------------------------- Wi-Fi receive
struct WifiSrv {
    server: Arc<Server>,
    token: String,
}

struct Wifi {
    srv: Option<WifiSrv>,
    received: Vec<Value>,
    active: HashMap<u64, Value>,
    /// When a phone last used the link.
    last_use: Instant,
}

/// Room left on the disk after a received file.
const WIFI_SPARE: u64 = 200 << 20;

/// Receiving is turned off by itself after this time without use.
fn wifi_idle() -> Duration {
    Duration::from_secs(std::env::var("PHONEGALLERY_WIFI_IDLE").ok().and_then(|s| s.parse().ok()).unwrap_or(30 * 60))
}

fn wifi_timer(server: Arc<Server>) {
    loop {
        std::thread::sleep(wifi_idle().min(Duration::from_secs(10)));
        {
            let w = wifi().lock().unwrap();
            if !w.srv.as_ref().is_some_and(|s| Arc::ptr_eq(&s.server, &server)) {
                return; // turned off by hand
            }
            if !w.active.is_empty() || w.last_use.elapsed() < wifi_idle() {
                continue;
            }
        }
        log("Wi-Fi receiving is off: nobody used it");
        wifi_stop();
        return;
    }
}

/// Free space for a folder that may not exist yet (it is created when the first file comes).
fn free_near(dest: &str) -> u64 {
    Path::new(dest).ancestors().find(|p| p.is_dir()).map_or(0, |p| sys::free_space(&p.to_string_lossy()))
}

/// Why a file cannot be received.
fn wifi_refuse(name: &str, size: u64, dest: &str) -> Option<&'static str> {
    if !media::receivable(name) {
        Some("можно отправлять только фото и видео")
    } else if free_near(dest) < size.saturating_add(WIFI_SPARE) {
        Some("на диске компьютера не хватает места")
    } else {
        None
    }
}

fn wifi() -> &'static Mutex<Wifi> {
    static W: OnceLock<Mutex<Wifi>> = OnceLock::new();
    W.get_or_init(|| Mutex::new(Wifi { srv: None, received: vec![], active: HashMap::new(), last_use: Instant::now() }))
}

fn wifi_start() -> Result<Value, String> {
    let wport = port() + 1;
    let token = {
        let mut w = wifi().lock().unwrap();
        if w.srv.is_none() {
            let token = sys::token()?;
            let server = Arc::new(Server::http(("0.0.0.0", wport)).map_err(|e| e.to_string())?);
            let s2 = server.clone();
            std::thread::spawn(move || {
                for req in s2.incoming_requests() {
                    std::thread::spawn(move || wifi_handle(req));
                }
            });
            let s3 = server.clone();
            std::thread::spawn(move || wifi_timer(s3));
            w.srv = Some(WifiSrv { server, token });
        }
        w.last_use = Instant::now();
        w.srv.as_ref().unwrap().token.clone()
    };
    let url = format!("http://{}:{wport}/w/{token}", sys::lan_ip());
    let qr = qrcode::QrCode::with_error_correction_level(url.as_bytes(), qrcode::EcLevel::M)
        .map(|c| {
            let svg = c
                .render::<qrcode::render::svg::Color>()
                .module_dimensions(6, 6)
                .dark_color(qrcode::render::svg::Color("#111"))
                .light_color(qrcode::render::svg::Color("#fff"))
                .build();
            svg.find("<svg").map(|i| svg[i..].to_string()).unwrap_or(svg)
        })
        .unwrap_or_default();
    Ok(json!({"on": true, "url": url, "qr": qr}))
}

fn wifi_stop() -> Value {
    if let Some(s) = wifi().lock().unwrap().srv.take() {
        s.server.unblock();
        drop(s);
        // tiny_http's accept thread only notices `unblock` on the next connection: poke it so the port is freed
        let _ = std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port() + 1)),
            Duration::from_millis(500),
        );
    }
    json!({"on": false})
}

/// Date of a file sent over Wi-Fi: from its name, else the phone's lastModified (ms), else now.
/// A missing or zero `lm` must not put the file into 1970\1970-01.
fn wifi_date(name: &str, lm: &str) -> NaiveDateTime {
    media::date_from_name(name)
        .or_else(|| {
            lm.trim()
                .parse::<i64>()
                .ok()
                .filter(|&ms| ms > 0)
                .and_then(|ms| Local.timestamp_millis_opt(ms).single())
                .map(|d| d.naive_local())
        })
        .unwrap_or_else(|| Local::now().naive_local())
}

fn wifi_item(name: &str, size: u64, lm: &str) -> Item {
    Item {
        i: 0,
        oid: String::new(),
        file: None,
        name: name.into(),
        size,
        path: "WiFi".into(),
        kind: media::kind_of(name, false, false).unwrap_or("image"),
        source: String::new(),
        date: wifi_date(name, lm),
        dsrc: "name",
        copied: false,
        file_name: String::new(),
        trashed: false,
        deleted: false,
    }
}

fn wifi_handle(mut req: Request) {
    let (path, q) = split_url(req.url());
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let token = wifi().lock().unwrap().srv.as_ref().map(|s| s.token.clone());
    let ok = parts.len() >= 2 && parts[0] == "w" && token.is_some_and(|t| sys::ct_eq(parts[1], &t));
    if !ok {
        return respond(req, Response::from_string("Not found").with_status_code(404));
    }
    wifi().lock().unwrap().last_use = Instant::now();
    let base = |n: &str| Path::new(n).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let dest = setting("dest");
    if req.method() == &tiny_http::Method::Get {
        if parts.len() == 3 && parts[2] == "PhoneGallery.apk" {
            return respond(req, bytes_resp(PHONE_APK.to_vec(), "application/vnd.android.package-archive", false));
        }
        if parts.len() == 2 {
            return respond(req, bytes_resp(WIFI_HTML.as_bytes().to_vec(), "text/html; charset=utf-8", false));
        }
        if parts[2] == "check" && dest.is_empty() {
            return respond(req, json_resp(&json!({"error": "Сначала выберите на компьютере, куда сохранять"}), 400));
        }
        if parts[2] == "check" {
            let name = base(q.get("name").map(String::as_str).unwrap_or(""));
            let size: u64 = q.get("size").and_then(|s| s.parse().ok()).unwrap_or(0);
            if let Some(e) = wifi_refuse(&name, size, &dest) {
                return respond(req, json_resp(&json!({"error": e}), 400));
            }
            let it = wifi_item(&name, size, q.get("lm").map(String::as_str).unwrap_or(""));
            let target = Path::new(&dest).join(it.rel(&layout()));
            return respond(req, json_resp(&json!({"exists": file_size(&target) == Some(size)}), 200));
        }
        return respond(req, Response::from_string("Not found").with_status_code(404));
    }
    if parts.len() < 3 || parts[2] != "upload" || dest.is_empty() {
        return respond(req, Response::from_string("Not found").with_status_code(404));
    }
    let mut name: String = base(q.get("name").map(String::as_str).unwrap_or("file")).trim().to_string();
    name.retain(|c| !"<>:\"/\\|?*".contains(c));
    if name.is_empty() {
        name = "file".into();
    }
    let size = req.body_length().unwrap_or(0) as u64;
    if let Some(e) = wifi_refuse(&name, size, &dest) {
        return respond(req, json_resp(&json!({"ok": false, "error": e}), 400));
    }
    let it = wifi_item(&name, size, q.get("lm").map(String::as_str).unwrap_or(""));
    let target = Path::new(&dest).join(it.rel(&layout()));
    if let Some(d) = target.parent() {
        let _ = fs::create_dir_all(d);
    }
    if file_size(&target) == Some(size) {
        let _ = std::io::copy(req.as_reader(), &mut std::io::sink());
        return respond(req, json_resp(&json!({"ok": true, "skipped": true}), 200));
    }
    let target = unique_target(target);
    let key = sys::rand_u64();
    wifi().lock().unwrap().active.insert(key, json!({"name": name, "size": size, "done": 0}));
    let part = PathBuf::from(format!("{}.part", target.display()));
    let r = (|| -> Result<(), String> {
        let mut f = File::create(&part).map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 1 << 20];
        let mut got = 0u64;
        let rd = req.as_reader();
        loop {
            let n = rd.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            f.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            got += n as u64;
            if let Some(a) = wifi().lock().unwrap().active.get_mut(&key) {
                a["done"] = json!(got);
            }
        }
        if got != size {
            return Err("соединение прервалось".into());
        }
        drop(f);
        fs::rename(&part, &target).map_err(|e| e.to_string())?;
        set_mtime(&target, &it.date);
        Ok(())
    })();
    let mut w = wifi().lock().unwrap();
    w.active.remove(&key);
    w.last_use = Instant::now();
    match r {
        Ok(()) => {
            w.received.push(json!({"name": name, "size": size, "kind": it.kind, "path": target.to_string_lossy(), "t": now_f()}));
            drop(w);
            respond(req, json_resp(&json!({"ok": true}), 200))
        }
        Err(e) => {
            drop(w);
            let _ = fs::remove_file(&part);
            respond(req, json_resp(&json!({"ok": false, "error": e}), 500))
        }
    }
}

// ---------------------------------------------------------------- HTTP helpers
type Resp = Response<Box<dyn Read + Send>>;

fn hdr(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap()
}

fn boxed<R: Read + Send + 'static>(r: Response<R>) -> Resp {
    r.boxed()
}

/// The page runs only its own scripts, whatever gets into it. The same in app.py.
const CSP: &str = "default-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

fn respond<R: Read>(req: Request, r: Response<R>) {
    let _ = req.respond(r.with_header(hdr("X-Content-Type-Options", "nosniff")));
}

fn json_resp(v: &Value, code: u16) -> Resp {
    boxed(
        Response::from_data(serde_json::to_vec(v).unwrap_or_default())
            .with_status_code(code)
            .with_header(hdr("Content-Type", "application/json; charset=utf-8"))
            .with_header(hdr("Cache-Control", "no-store")),
    )
}

fn bytes_resp(data: Vec<u8>, ctype: &str, cache: bool) -> Resp {
    let mut r = Response::from_data(data).with_header(hdr("Content-Type", ctype));
    if cache {
        r = r.with_header(hdr("Cache-Control", "max-age=3600"));
    } else {
        r = r.with_header(hdr("Cache-Control", "no-cache"));
    }
    boxed(r)
}

fn err_resp(code: u16, msg: &str) -> Resp {
    boxed(Response::from_string(msg).with_status_code(code))
}

fn file_resp(path: &Path, ctype: &str, range: Option<&str>) -> Resp {
    let Ok(mut f) = File::open(path) else { return err_resp(404, "not found") };
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut start = 0u64;
    let mut end = size.saturating_sub(1);
    let mut partial = false;
    if let Some(r) = range.and_then(|r| r.strip_prefix("bytes=")) {
        let r = r.split(',').next().unwrap_or("");
        if let Some((a, b)) = r.split_once('-') {
            if a.is_empty() {
                start = size.saturating_sub(b.parse().unwrap_or(0));
            } else {
                start = a.parse().unwrap_or(0);
                if !b.is_empty() {
                    end = b.parse().unwrap_or(end);
                }
            }
            end = end.min(size.saturating_sub(1));
            partial = true;
        }
    }
    let len = if size == 0 || start > end { 0 } else { end - start + 1 };
    let _ = f.seek(SeekFrom::Start(start));
    let mut headers = vec![hdr("Content-Type", ctype), hdr("Accept-Ranges", "bytes")];
    if partial {
        headers.push(hdr("Content-Range", &format!("bytes {start}-{end}/{size}")));
    }
    let rd: Box<dyn Read + Send> = Box::new(f.take(len));
    Response::new(StatusCode(if partial { 206 } else { 200 }), headers, rd, Some(len as usize), None)
}

/// Pass a file of a Wi-Fi phone through, a part of it if the browser asked for one (seeking in a video).
fn phone_resp(p: &net::Phone, it: &Item, range: Option<&str>) -> Result<Resp, String> {
    let a = p.open_range(&it.oid, range)?;
    let len = a.headers.get("content-length").and_then(|v| v.parse().ok());
    let mut headers = vec![hdr("Content-Type", mime_of(&it.name)), hdr("Accept-Ranges", "bytes")];
    if let Some(r) = a.headers.get("content-range").and_then(|r| Header::from_bytes("Content-Range", r.as_bytes()).ok()) {
        headers.push(r);
    }
    Ok(Response::new(StatusCode(a.code), headers, Box::new(a.body) as Box<dyn Read + Send>, len, None))
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                let hex = |c: u8| (c as char).to_digit(16);
                match (hex(b[i + 1]), hex(b[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 2;
                    }
                    _ => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn split_url(url: &str) -> (String, HashMap<String, String>) {
    let (p, q) = url.split_once('?').unwrap_or((url, ""));
    let mut m = HashMap::new();
    for kv in q.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        m.entry(url_decode(k)).or_insert_with(|| url_decode(v));
    }
    (url_decode(p), m)
}

fn mime_of(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|x| x.1.to_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "3gp" => "video/3gpp",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------- API
static LAST_UI: AtomicU64 = AtomicU64::new(0);

fn now_s() -> u64 {
    now_f() as u64
}

/// Requests are only taken from this program's window. Otherwise any site opened in a browser on this PC could post
/// to 127.0.0.1 and delete files, or point its own name at 127.0.0.1 and read the photos.
/// `site` is Sec-Fetch-Site: browsers send it themselves, a page cannot change it.
fn own_page(host: Option<&str>, origin: Option<&str>, site: Option<&str>, port: u16) -> bool {
    let hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    host.is_some_and(|h| hosts.iter().any(|x| x == h))
        && origin.map_or(true, |o| hosts.iter().any(|x| o.strip_prefix("http://") == Some(x)))
        && site.map_or(true, |s| s == "same-origin" || s == "none")
}

fn handle(mut req: Request) {
    wpd::com_init();
    let (path, q) = split_url(req.url());
    let is_get = req.method() == &tiny_http::Method::Get;
    let own = {
        let h = |k: &'static str| req.headers().iter().find(|h| h.field.equiv(k)).map(|h| h.value.as_str());
        // the window itself may be opened by a link, there is nothing of the user's in it
        let site = h("Sec-Fetch-Site").filter(|_| path != "/");
        own_page(h("Host"), h("Origin"), site, port())
    };
    let resp = if !own {
        Ok(err_resp(403, "forbidden"))
    } else if is_get {
        LAST_UI.store(now_s(), Ordering::Relaxed);
        let range = req.headers().iter().find(|h| h.field.equiv("Range")).map(|h| h.value.as_str().to_string());
        handle_get(&path, &q, range.as_deref())
    } else {
        let mut body = String::new();
        let _ = req.as_reader().read_to_string(&mut body);
        let body: Value = serde_json::from_str(&body).unwrap_or(json!({}));
        handle_post(&path, &body)
    };
    let r = resp.unwrap_or_else(|e| json_resp(&json!({"error": e}), 500));
    respond(req, r);
}

fn qi(q: &HashMap<String, String>, k: &str, d: i64) -> i64 {
    q.get(k).and_then(|s| s.parse().ok()).unwrap_or(d)
}

fn handle_get(path: &str, q: &HashMap<String, String>, range: Option<&str>) -> Result<Resp, String> {
    Ok(match path {
        "/" | "/static/index.html" => {
            boxed(bytes_resp(INDEX_HTML.into(), "text/html; charset=utf-8", false).with_header(hdr("Content-Security-Policy", CSP)))
        }
        "/static/app.js" => bytes_resp(APP_JS.into(), "application/javascript; charset=utf-8", false),
        "/static/trash.js" => bytes_resp(TRASH_JS.into(), "application/javascript; charset=utf-8", false),
        "/static/update.js" => bytes_resp(UPDATE_JS.into(), "application/javascript; charset=utf-8", false),
        "/api/update" => json_resp(&update::public(), 200),
        "/static/viewer.js" => bytes_resp(VIEWER_JS.into(), "application/javascript; charset=utf-8", false),
        "/static/heic.js" => bytes_resp(HEIC_JS.into(), "application/javascript; charset=utf-8", false),
        "/static/libheif/libheif.js" => bytes_resp(LIBHEIF_JS.into(), "application/javascript; charset=utf-8", false),
        "/static/libheif/libheif.wasm" => bytes_resp(LIBHEIF_WASM.into(), "application/wasm", false),
        "/static/style.css" => bytes_resp(STYLE_CSS.into(), "text/css; charset=utf-8", false),
        "/static/wifi.html" => bytes_resp(WIFI_HTML.into(), "text/html; charset=utf-8", false),
        "/api/devices" => {
            let devs: Vec<Value> =
                // an error means no phone support on this PC: folders and Wi-Fi still work
                wpd::list_devices().unwrap_or_default().into_iter().chain(net_devices()).map(|(p, n)| json!({"pnp": p, "name": n})).collect();
            let folders: Vec<Value> =
                known_folders().into_iter().map(|p| json!({"name": folder_name(&p), "path": p})).collect();
            let s = state().lock().unwrap();
            json_resp(&json!({"devices": devs, "connected": s.device.as_ref().map(|d| d.pnp_id()),
                              "name": s.device_name, "local": s.local, "folders": folders}), 200)
        }
        "/api/state" => {
            let since = qi(q, "since", 0).max(0) as usize;
            let v = {
                let s = state().lock().unwrap();
                let items: Vec<Value> = s.items.iter().skip(since).map(Item::public).collect();
                json!({"scan": s.scan, "since": since, "total": s.items.len(), "items": items, "gen": s.gen,
                       "device": s.device_name, "local": s.local})
            };
            let mut v = v;
            v["settings"] = Value::Object(settings().data.lock().unwrap().clone());
            v["ffmpeg"] = json!(ffmpeg().is_some());
            json_resp(&v, 200)
        }
        "/api/phones" => {
            let v: Vec<Value> = net::fresh()
                .iter()
                .map(|f| json!({"id": f.id, "pnp": format!("{}{}", net::PREFIX, f.id), "name": f.name, "paired": paired(&f.id).is_some()}))
                .collect();
            json_resp(&json!({"phones": v}), 200)
        }
        "/api/copied" => {
            let s = state().lock().unwrap();
            let c: Vec<usize> = s.items.iter().filter(|i| i.copied).map(|i| i.i).collect();
            json_resp(&json!({"copied": c}), 200)
        }
        "/api/thumb" => match get_item(qi(q, "i", -1)).and_then(|it| get_thumb(&it)) {
            Some(d) => bytes_resp(d, "image/jpeg", true),
            None => boxed(Response::empty(204)),
        },
        "/api/view" => {
            let Some(it) = get_item(qi(q, "i", -1)) else { return Ok(err_resp(404, "not found")) };
            let local = copied_path(&serial(), &it).or_else(|| if it.kind == "video" { vcache_ready(&it) } else { None });
            if let Some(p) = local {
                file_resp(&p, mime_of(&it.name), range)
            } else if it.file.is_some() {
                err_resp(404, "not found") // deleted or moved since the scan
            } else if let Some(Device::Net(p)) = device().as_deref() {
                phone_resp(p, &it, range)?
            } else if it.kind == "video" {
                err_resp(409, "prepare first")
            } else {
                let data = device().ok_or("нет устройства")?.read_all(&it.oid, false)?;
                bytes_resp(data, mime_of(&it.name), true)
            }
        }
        "/api/video_prep" => {
            let Some(it) = get_item(qi(q, "i", -1)) else { return Ok(err_resp(404, "not found")) };
            json_resp(&prepare_video(it), 200)
        }
        "/api/transfer" => json_resp(&transfer().lock().unwrap(), 200),
        "/api/delete" => json_resp(&deletion().lock().unwrap(), 200),
        "/api/drives" => json_resp(&json!({"drives": sys::list_drives()}), 200),
        "/api/wifi" => {
            let w = wifi().lock().unwrap();
            let n = w.received.len();
            json_resp(&json!({"on": w.srv.is_some(), "received": &w.received[n.saturating_sub(200)..],
                              "active": w.active.values().collect::<Vec<_>>()}), 200)
        }
        _ => err_resp(404, "not found"),
    })
}

/// Refuse a transfer whose ids are not (all) in the current list instead of silently copying nothing.
fn bad_ids_error(requested: usize, valid: usize) -> Option<String> {
    if requested == 0 {
        Some("Ничего не выбрано".into())
    } else if valid < requested {
        Some(format!(
            "Не найдено файлов: {} из {requested}. Список на телефоне изменился, обновите его (⟳) и выберите заново.",
            requested - valid
        ))
    } else {
        None
    }
}

fn handle_post(path: &str, body: &Value) -> Result<Resp, String> {
    let s = |k: &str| body.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    Ok(match path {
        "/api/connect" => {
            let pnp = s("pnp");
            let devs = if net::is_net(&pnp) { net_devices() } else { wpd::list_devices()? };
            let name = devs.into_iter().find(|d| d.0 == pnp).map(|d| d.1).unwrap_or_default();
            connect(&pnp, &name)?;
            json_resp(&json!({"ok": true}), 200)
        }
        "/api/phones/pair" => {
            let f = match s("id") {
                id if id.is_empty() => net::ask_host(&s("host"))?,
                id => net::get(&id).ok_or("Телефон больше не отвечает")?,
            };
            let code: String = s("code").chars().filter(char::is_ascii_digit).collect();
            let access = net::pair(&f, &code, &sys::pc_name())?;
            phones().data.lock().unwrap().insert(f.id.clone(), json!({"name": f.name, "key": access.key, "fp": access.fp, "host": f.addr.ip().to_string()}));
            phones().save();
            if transfer().lock().unwrap()["state"] == "running" {
                return Ok(json_resp(&json!({"ok": true, "later": true}), 200)); // do not break the copying
            }
            connect(&format!("{}{}", net::PREFIX, f.id), &net_name(&f))?;
            json_resp(&json!({"ok": true}), 200)
        }
        "/api/folder" => {
            let mut p = s("path");
            if p.is_empty() {
                let initial = known_folders().into_iter().next().unwrap_or_default();
                match sys::pick_folder(&initial, "Папка с фото и видео") {
                    Some(x) => p = x,
                    None => return Ok(json_resp(&json!({"ok": false}), 200)), // dialog cancelled
                }
            }
            if !Path::new(&p).is_dir() {
                return Ok(json_resp(&json!({"error": format!("Папка не найдена: {p}")}), 400));
            }
            open_folder(&p, false)?;
            json_resp(&json!({"ok": true, "path": p}), 200)
        }
        "/api/rescan" => {
            let empty = {
                let st = state().lock().unwrap();
                st.device.is_none() && st.local.is_none()
            };
            if empty {
                return Ok(json_resp(&json!({"error": "Телефон не подключён"}), 400));
            }
            if deleting() {
                return Ok(json_resp(&json!({"error": "Дождитесь конца удаления"}), 400));
            }
            {
                let mut st = state().lock().unwrap();
                st.items.clear();
                st.gen += 1;
            }
            start_scan();
            json_resp(&json!({"ok": true}), 200)
        }
        "/api/settings" => {
            {
                let mut d = settings().data.lock().unwrap();
                for k in ["dest", "layout", "thumb", "theme", "check_updates"] {
                    if let Some(v) = body.get(k) {
                        d.insert(k.into(), v.clone());
                    }
                }
            }
            settings().save();
            refresh_copied();
            json_resp(&Value::Object(settings().data.lock().unwrap().clone()), 200)
        }
        "/api/pickfolder" => {
            if let Some(p) = sys::pick_folder(&setting("dest"), "Куда сохранять фото и видео") {
                settings().data.lock().unwrap().insert("dest".into(), json!(p));
                settings().save();
                refresh_copied();
            }
            json_resp(&json!({"dest": setting("dest")}), 200)
        }
        "/api/transfer" => {
            if state().lock().unwrap().local.is_some() {
                return Ok(json_resp(&json!({"error": "Эти файлы уже на ПК. Для переноса выберите телефон."}), 400));
            }
            let mut dest = s("dest");
            if dest.is_empty() {
                dest = setting("dest");
            }
            if dest.is_empty() {
                return Ok(json_resp(&json!({"error": "Сначала выберите папку назначения"}), 400));
            }
            let mut lay = s("layout");
            if lay.is_empty() {
                lay = layout();
            }
            let raw = body["ids"].as_array().cloned().unwrap_or_default();
            let ids: Vec<i64> = {
                let st = state().lock().unwrap();
                let live = |i: &i64| *i >= 0 && st.items.get(*i as usize).is_some_and(|it| !it.trashed && !it.deleted);
                raw.iter().filter_map(Value::as_i64).filter(live).collect()
            };
            if let Some(msg) = bad_ids_error(raw.len(), ids.len()) {
                return Ok(json_resp(&json!({"error": msg}), 400));
            }
            match start_transfer(ids, dest, lay) {
                Ok(()) => json_resp(&json!({"ok": true}), 200),
                Err(e) => json_resp(&json!({"error": e}), 500),
            }
        }
        "/api/delete" | "/api/delete/check" => {
            let raw = body["ids"].as_array().cloned().unwrap_or_default();
            let total = state().lock().unwrap().items.len();
            let mut ids: Vec<usize> = raw.iter().filter_map(Value::as_u64).map(|i| i as usize).filter(|i| *i < total).collect();
            ids.sort_unstable();
            ids.dedup();
            if path == "/api/delete/check" {
                let its: Vec<Item> = {
                    let st = state().lock().unwrap();
                    ids.iter().filter_map(|&i| st.items.get(i).cloned()).collect()
                };
                let n = its.iter().filter(|it| !has_full_copy(it)).count();
                return Ok(json_resp(&json!({"not_on_pc": n}), 200));
            }
            if let Some(msg) = bad_ids_error(raw.len(), ids.len()) {
                return Ok(json_resp(&json!({"error": msg}), 400));
            }
            let m = s("mode");
            let Some(mode) = DelMode::parse(&m) else {
                return Ok(json_resp(&json!({"error": "Неизвестное действие"}), 400));
            };
            match start_delete(&ids, body["gen"].as_u64(), mode, &m) {
                Ok(()) => json_resp(&json!({"ok": true}), 200),
                Err(e) => json_resp(&json!({"error": e}), 409),
            }
        }
        "/api/delete/cancel" => {
            DELETE_CANCEL.store(true, Ordering::SeqCst);
            json_resp(&json!({"ok": true}), 200)
        }
        "/api/update/install" => match update::install(update_busy) {
            Ok(()) => json_resp(&json!({"ok": true}), 200),
            Err(e) => json_resp(&json!({"error": e}), 400),
        },
        "/api/update/cancel" => {
            update::cancel();
            json_resp(&json!({"ok": true}), 200)
        }
        "/api/transfer/cancel" => {
            CANCEL.store(true, Ordering::SeqCst);
            json_resp(&json!({"ok": true}), 200)
        }
        "/api/open" if body["recycle_bin"] == true => {
            sys::open_recycle_bin();
            json_resp(&json!({"ok": true}), 200)
        }
        "/api/open" => {
            if let Some(i) = body.get("i").and_then(|v| v.as_i64()) {
                if let Some(cp) = get_item(i).and_then(|it| copied_path(&serial(), &it)) {
                    sys::explorer_select(&cp);
                    return Ok(json_resp(&json!({"ok": true}), 200));
                }
            }
            let mut t = s("path");
            if t.is_empty() {
                t = setting("dest");
            }
            if !t.is_empty() && Path::new(&t).is_dir() {
                sys::explorer_open(Path::new(&t));
            }
            json_resp(&json!({"ok": true}), 200)
        }
        "/api/wifi/start" => json_resp(&wifi_start()?, 200),
        "/api/wifi/stop" => json_resp(&wifi_stop(), 200),
        _ => err_resp(404, "not found"),
    })
}

// ---------------------------------------------------------------- main
/// A phone on the cable. Memory sticks and card reader slots are listed by WPD too, as
/// `\\?\swd#wpdbusenum#_??_usbstor#...`, even when the slot is empty.
/// A paired phone on Wi-Fi counts too.
fn is_phone(pnp: &str) -> bool {
    pnp.to_lowercase().starts_with(r"\\?\usb#") || net::is_net(pnp)
}

/// What the device watcher should connect to, given the devices Windows sees now.
/// `cur` is the connected device's PnP id, `gone` whether it has been missing since the last connect.
fn watch_pick(devs: &[(String, String)], cur: Option<&str>, gone: &mut bool) -> Option<(String, String)> {
    let usb = || devs.iter().find(|(p, _)| is_phone(p)).cloned();
    match cur {
        None => usb(),
        Some(c) => match devs.iter().find(|(p, _)| p == c) {
            // unplugged and plugged back in: the old WPD handle is dead, open it again
            Some(d) if *gone => Some(d.clone()),
            Some(_) => None,
            None => {
                *gone = true;
                usb() // another phone plugged in instead
            }
        },
    }
}

/// The cable goes first: it is faster. None when Windows did not answer about the connected phone.
fn all_devices() -> Option<Vec<(String, String)>> {
    let usb = match wpd::list_devices() {
        Ok(d) => d,
        // no phone support on this PC: Wi-Fi still works
        Err(_) if !matches!(device().as_deref(), Some(Device::Usb(_))) => vec![],
        Err(_) => return None,
    };
    Some(usb.into_iter().chain(net_devices()).collect())
}

fn phone_finder() {
    let pc = sys::pc_name();
    loop {
        let known: Vec<String> =
            phones().data.lock().unwrap().values().filter_map(|p| p["host"].as_str().map(String::from)).collect();
        net::ask(&pc, &known, Duration::from_secs(1));
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Connects a phone plugged in after start (not only at start) and reopens one that was replugged.
fn device_watch() {
    wpd::com_init();
    let mut gone = false;
    let mut failed: Option<(String, Instant)> = None;
    let mut first = true;
    loop {
        let in_folder = {
            let s = state().lock().unwrap();
            s.local.is_some() && !s.local_auto
        };
        if in_folder {
            gone = false; // the user is looking at a folder: don't switch away from it
        } else if let Some(devs) = all_devices() {
            let cur = state().lock().unwrap().device.as_ref().map(|d| d.pnp_id().to_string());
            let busy = transfer().lock().unwrap()["state"] == "running" || deleting();
            let pick = if busy { None } else { watch_pick(&devs, cur.as_deref(), &mut gone) };
            // a phone that refused to open (locked, still asking about USB mode) is retried every 15 s, not every tick
            let retry_later = |p: &str| failed.as_ref().is_some_and(|(f, t)| f == p && t.elapsed() < Duration::from_secs(15));
            if let Some((pnp, name)) = pick.filter(|(p, _)| !retry_later(p)) {
                match connect(&pnp, &name) {
                    Ok(()) => {
                        log(&format!("connected {name}"));
                        gone = false;
                        failed = None;
                    }
                    Err(e) => {
                        log(&format!("connect failed {name}: {e}"));
                        failed = Some((pnp, Instant::now()));
                    }
                }
            }
        }
        if std::mem::take(&mut first) {
            // started without a phone: show the photos that are already on the PC
            let empty = {
                let s = state().lock().unwrap();
                s.device.is_none() && s.local.is_none()
            };
            if let Some(p) = known_folders().first().filter(|_| empty) {
                if let Err(e) = open_folder(p, true) {
                    log(&format!("cannot open folder {p}: {e}"));
                }
            }
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// Something that a restart would break off.
fn update_busy() -> bool {
    transfer().lock().unwrap()["state"] == "running" || deleting() || !wifi().lock().unwrap().active.is_empty()
}

fn updates_enabled() -> bool {
    settings().data.lock().unwrap().get("check_updates") != Some(&json!(false))
}

/// Started by an update: the previous version is still closing and holds the port.
fn wait_for_port() {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port()));
    for _ in 0..100 {
        if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_err() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn watchdog() {
    loop {
        std::thread::sleep(Duration::from_secs(10));
        let busy = transfer().lock().unwrap()["state"] == "running" || deleting() || wifi().lock().unwrap().srv.is_some();
        if busy {
            LAST_UI.store(now_s(), Ordering::Relaxed);
        } else if now_s().saturating_sub(LAST_UI.load(Ordering::Relaxed)) > 60 {
            log("UI closed, exiting");
            std::process::exit(0);
        }
    }
}

fn main() {
    wpd::com_init();
    let url = format!("http://127.0.0.1:{}/", port());
    let has_arg = |x: &str| std::env::args().any(|a| a == x);
    if has_arg("--updated") {
        wait_for_port();
    }
    let server = match Server::http(("127.0.0.1", port())) {
        Ok(s) => s,
        Err(_) => {
            sys::open_ui(&url, &paths().data); // already running: just show the window
            return;
        }
    };
    log(&format!("PhoneGallery (Rust) on {url}, ffmpeg: {:?}", ffmpeg()));
    LAST_UI.store(now_s(), Ordering::Relaxed);
    std::thread::spawn(phone_finder);
    std::thread::spawn(device_watch);
    update::start(updates_enabled);
    if !has_arg("--no-browser") {
        if !has_arg("--updated") {
            sys::open_ui(&url, &paths().data); // after an update the window is open already and reloads itself
        }
        std::thread::spawn(watchdog);
    }
    for req in server.incoming_requests() {
        std::thread::spawn(move || handle(req));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_with_bom() {
        let m = parse_json_object("\u{feff}{\"dest\": \"D:\\\\Фото\", \"layout\": \"day\"}").unwrap();
        assert_eq!(m["dest"], "D:\\Фото");
        assert_eq!(m["layout"], "day");
        assert!(parse_json_object("{}").unwrap().is_empty());
        assert!(parse_json_object("[1]").is_none());
        assert!(parse_json_object("").is_none());
    }

    #[test]
    fn wifi_dates() {
        let now = Local::now().naive_local();
        for lm in ["", "0", "-5", "abc"] {
            let d = wifi_date("a.jpg", lm);
            assert!((d - now).num_seconds().abs() < 5, "lm={lm:?} gave {d}");
        }
        let d = wifi_date("a.jpg", "1700000000000");
        assert_eq!(d, Local.timestamp_millis_opt(1_700_000_000_000).unwrap().naive_local());
        assert_eq!(wifi_date("IMG_20231005_123456.jpg", "0").format("%Y-%m-%d %H:%M:%S").to_string(), "2023-10-05 12:34:56");
        assert_eq!(wifi_item("VID_20231005_123456.mp4", 1, "").kind, "video");
        assert_eq!(wifi_item("a.jpg", 1, "").kind, "image");
        assert_eq!(wifi_item("a.bin", 1, "").kind, "image");
    }

    #[test]
    fn delete_rules() {
        let mut it = wifi_item("a.jpg", 1, "");
        assert!(DelMode::Trash.allows(&it) && DelMode::Forever.allows(&it) && !DelMode::Restore.allows(&it));
        it.trashed = true;
        assert!(!DelMode::Trash.allows(&it) && DelMode::Forever.allows(&it) && DelMode::Restore.allows(&it));
        it.deleted = true;
        assert!(!DelMode::Forever.allows(&it) && !DelMode::Restore.allows(&it));
        assert!(DelMode::parse("").is_none());
    }

    #[test]
    fn requests_from_other_sites() {
        let ok = |h, o| own_page(h, o, None, 8765);
        assert!(ok(Some("127.0.0.1:8765"), Some("http://127.0.0.1:8765")));
        assert!(ok(Some("localhost:8765"), None));
        assert!(!ok(Some("127.0.0.1:8765"), Some("https://evil.example")));
        assert!(!ok(Some("127.0.0.1:8765"), Some("null")));
        assert!(!ok(Some("evil.example:8765"), Some("http://evil.example:8765")));
        assert!(!ok(None, None));
        let from = |s| own_page(Some("127.0.0.1:8765"), None, Some(s), 8765);
        assert!(from("same-origin") && from("none"));
        assert!(!from("cross-site") && !from("same-site"));
    }

    #[test]
    fn delete_only_the_scanned_file() {
        let dir = std::env::temp_dir().join(format!("pg-del-{:x}", sys::rand_u64()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("тест фото.jpg");
        fs::write(&f, b"12345").unwrap();
        assert!(delete_local(&f, 4, DelMode::Forever).is_err());
        assert!(delete_local(&f, 4, DelMode::Trash).is_err());
        assert!(f.exists());
        delete_local(&f, 5, DelMode::Forever).unwrap();
        assert!(!f.exists());
        assert!(delete_local(&f, 5, DelMode::Forever).is_err());
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn transfer_ids() {
        assert!(bad_ids_error(0, 0).is_some());
        assert!(bad_ids_error(3, 2).unwrap().contains("1 из 3"));
        assert!(bad_ids_error(3, 3).is_none());
    }

    #[test]
    fn watcher() {
        let usb = ("\\\\?\\usb#vid_2a70&pid_f003#abc#{6ac27878}".to_string(), "OnePlus 8T".to_string());
        let other = ("\\\\?\\swd#wpdbusenum#e".to_string(), "Photos".to_string());
        let reader = (r"\\?\swd#wpdbusenum#_??_usbstor#disk&ven_generic#1#{6ac27878}".to_string(), "F:\\".to_string());
        let wifi = ("wifi:abc".to_string(), "📶 OnePlus 8T".to_string());
        let mut gone = false;
        // the cable is preferred to Wi-Fi, but an open Wi-Fi phone is not swapped for it
        assert_eq!(watch_pick(&[usb.clone(), wifi.clone()], None, &mut gone), Some(usb.clone()));
        assert_eq!(watch_pick(&[wifi.clone()], None, &mut gone), Some(wifi.clone()));
        assert_eq!(watch_pick(&[usb.clone(), wifi.clone()], Some(&wifi.0), &mut gone), None);
        // an empty card reader slot is not a phone, even when listed first
        assert_eq!(watch_pick(&[reader.clone()], None, &mut gone), None);
        assert_eq!(watch_pick(&[reader.clone(), usb.clone()], None, &mut gone), Some(usb.clone()));
        // nothing connected, phone plugged in later
        assert_eq!(watch_pick(&[other.clone()], None, &mut gone), None);
        assert_eq!(watch_pick(&[other.clone(), usb.clone()], None, &mut gone), Some(usb.clone()));
        // connected and present: leave it alone (also a device the user picked by hand)
        assert_eq!(watch_pick(&[other.clone(), usb.clone()], Some(&other.0), &mut gone), None);
        assert!(!gone);
        // unplugged, then plugged back in: reopen
        assert_eq!(watch_pick(&[other.clone()], Some(&usb.0), &mut gone), None);
        assert!(gone);
        assert_eq!(watch_pick(&[other.clone(), usb.clone()], Some(&usb.0), &mut gone), Some(usb.clone()));
    }
}
