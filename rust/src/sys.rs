//! Windows helpers: drives, folder picker, Explorer, Edge window, ffmpeg, randomness.

use std::ffi::OsStr;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use windows::core::{GUID, HSTRING};
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{DeleteObject, HPALETTE};
use windows::Win32::Graphics::GdiPlus::{
    GdipCreateBitmapFromHBITMAP, GdipDisposeImage, GdipSaveImageToFile, GdiplusStartup, GdiplusStartupInput, GpBitmap,
    Ok as GDIP_OK,
};
use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName,
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH, SIIGBF_THUMBNAILONLY,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn find_ffmpeg() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&p) {
            let c = d.join("ffmpeg.exe");
            if c.is_file() {
                return Some(c);
            }
        }
    }
    if let Some(la) = std::env::var_os("LOCALAPPDATA") {
        let pk = PathBuf::from(la).join("Microsoft").join("WinGet").join("Packages");
        for e in std::fs::read_dir(pk).into_iter().flatten().flatten() {
            if !e.file_name().to_string_lossy().to_lowercase().contains("ffmpeg") {
                continue;
            }
            for sub in std::fs::read_dir(e.path()).into_iter().flatten().flatten() {
                let c = sub.path().join("bin").join("ffmpeg.exe");
                if c.is_file() {
                    return Some(c);
                }
            }
        }
    }
    [r"C:\ffmpeg\bin\ffmpeg.exe", r"C:\Program Files\ffmpeg\bin\ffmpeg.exe"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

/// Why a [`run_hidden`] call did not finish normally.
#[derive(Debug)]
pub enum RunError {
    /// The process could not be started.
    Spawn(std::io::Error),
    /// The process ran longer than the limit and was killed.
    Timeout(Duration),
    /// Waiting on the process failed.
    Wait(std::io::Error),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Spawn(e) => write!(f, "failed to start: {e}"),
            RunError::Timeout(d) => write!(f, "timed out after {} s, process killed", d.as_secs()),
            RunError::Wait(e) => write!(f, "failed to wait for process: {e}"),
        }
    }
}

/// Run `exe` without a console window and wait at most `timeout`.
/// On timeout the process is killed (and reaped) and `RunError::Timeout` is returned.
pub fn run_hidden(exe: &Path, args: &[&OsStr], timeout: Duration) -> Result<ExitStatus, RunError> {
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(RunError::Spawn)?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Ok(st),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunError::Timeout(timeout));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunError::Wait(e));
            }
        }
    }
}

pub fn free_space(dir: &str) -> u64 {
    let mut free = 0u64;
    unsafe {
        let _ = GetDiskFreeSpaceExW(&HSTRING::from(dir), Some(&mut free), None, None);
    }
    free
}

pub fn list_drives() -> Vec<Value> {
    let mut out = vec![];
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root = format!("{letter}:\\");
        let h = HSTRING::from(root.as_str());
        let (mut free, mut total) = (0u64, 0u64);
        if unsafe { GetDiskFreeSpaceExW(&h, Some(&mut free), Some(&mut total), None) }.is_err() {
            continue;
        }
        let mut label = [0u16; 261];
        unsafe {
            let _ = GetVolumeInformationW(&h, Some(&mut label), None, None, None, None);
        }
        let label = String::from_utf16_lossy(&label[..label.iter().position(|&c| c == 0).unwrap_or(0)]);
        let dtype = unsafe { GetDriveTypeW(&h) };
        out.push(json!({"root": root, "label": label, "free": free, "total": total,
                        "removable": dtype == 2 || (dtype == 3 && letter != 'C')}));
    }
    out
}

/// Native "choose folder" dialog, shown on its own STA thread above the app window.
pub fn pick_folder(initial: &str, title: &'static str) -> Option<String> {
    let initial = initial.to_string();
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let _ = dlg.SetOptions(FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM);
        let _ = dlg.SetTitle(&HSTRING::from(title));
        if !initial.is_empty() && Path::new(&initial).is_dir() {
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(initial.as_str()), None) {
                let _ = dlg.SetFolder(&item);
            }
        }
        dlg.Show(GetForegroundWindow()).ok()?;
        let item = dlg.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    })
    .join()
    .ok()
    .flatten()
}

/// JPEG thumbnail of a file on the PC, made by the Windows shell (the same one Explorer shows): any format
/// Explorer can preview, EXIF rotation applied. False when Windows has no preview for this file.
pub fn shell_thumb(path: &Path, out: &Path, size: i32) -> bool {
    let (path, out) = (HSTRING::from(path.as_os_str()), HSTRING::from(out.as_os_str()));
    // the shell wants an STA, the server threads are MTA
    std::thread::spawn(move || unsafe {
        if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
            return false;
        }
        let ok = shell_thumb_sta(&path, &out, size);
        CoUninitialize();
        ok
    })
    .join()
    .unwrap_or(false)
}

fn gdiplus_ready() -> bool {
    static G: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *G.get_or_init(|| unsafe {
        let mut token = 0usize;
        let input = GdiplusStartupInput { GdiplusVersion: 1, ..Default::default() };
        GdiplusStartup(&mut token, &input, std::ptr::null_mut()) == GDIP_OK
    })
}

unsafe fn shell_thumb_sta(path: &HSTRING, out: &HSTRING, size: i32) -> bool {
    const JPEG: GUID = GUID::from_u128(0x557cf401_1a04_11d3_9a73_0000f81ef32e);
    let Ok(f) = SHCreateItemFromParsingName::<_, _, IShellItemImageFactory>(path, None) else { return false };
    // THUMBNAILONLY: fail instead of returning the file type's icon
    let Ok(hbm) = f.GetImage(SIZE { cx: size, cy: size }, SIIGBF_THUMBNAILONLY) else { return false };
    let mut bmp: *mut GpBitmap = std::ptr::null_mut();
    let mut ok = false;
    if gdiplus_ready() && GdipCreateBitmapFromHBITMAP(hbm, HPALETTE::default(), &mut bmp) == GDIP_OK {
        ok = GdipSaveImageToFile(bmp.cast(), out, &JPEG, std::ptr::null()) == GDIP_OK;
        GdipDisposeImage(bmp.cast());
    }
    let _ = DeleteObject(hbm);
    ok
}

pub fn explorer_select(p: &Path) {
    let _ = Command::new("explorer").raw_arg(format!("/select,\"{}\"", p.display())).spawn();
}

pub fn explorer_open(p: &Path) {
    let _ = Command::new("explorer").arg(p).spawn();
}

pub fn open_ui(url: &str, data_dir: &Path) {
    let bases = ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"];
    let edge = bases
        .iter()
        .filter_map(std::env::var_os)
        .map(|b| PathBuf::from(b).join(r"Microsoft\Edge\Application\msedge.exe"))
        .find(|p| p.is_file());
    match edge {
        Some(e) => {
            let _ = Command::new(e)
                .arg(format!("--app={url}"))
                .arg(format!("--user-data-dir={}", data_dir.join("edge-profile").display()))
                .args(["--window-size=1400,900", "--no-first-run", "--no-default-browser-check"])
                .spawn();
        }
        None => {
            let _ = Command::new("explorer").arg(url).spawn();
        }
    }
}

pub fn pc_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Компьютер".into())
}

pub fn lan_ip() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("10.255.255.255:1")?; // no packet is sent; picks the outward interface
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".into())
}

pub fn rand_u64() -> u64 {
    let mut b = [0u8; 8];
    let _ = getrandom::getrandom(&mut b);
    u64::from_le_bytes(b)
}

/// 8-char URL-safe random token (48 bits).
pub fn token() -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut b = [0u8; 8];
    let _ = getrandom::getrandom(&mut b);
    b.iter().map(|x| A[(x & 63) as usize] as char).collect()
}

pub fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
