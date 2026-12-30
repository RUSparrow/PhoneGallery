//! Date parsing from filenames, source classification, destination layout.

use std::path::PathBuf;
use std::sync::OnceLock;

use chrono::{Datelike, Duration, Local, NaiveDate, NaiveDateTime, TimeZone};
use regex::Regex;

const IMAGE_EXT: &[&str] = &["jpg", "jpeg", "png", "heic", "heif", "webp", "gif", "dng", "bmp", "avif"];
const VIDEO_EXT: &[&str] = &["mp4", "mov", "3gp", "mkv", "webm", "avi", "m4v"];

struct Pats {
    full: [Regex; 2],
    date_only: [Regex; 2],
    epoch: Regex,
}

fn pats() -> &'static Pats {
    static P: OnceLock<Pats> = OnceLock::new();
    P.get_or_init(|| {
        let r = |s: &str| Regex::new(s).unwrap();
        Pats {
            full: [
                // IMG_20231005_123456, VID_..., PXL_20231005_123456789, Screenshot_20231005-123456
                r(r"(?:^|[^0-9])(20[0-9]{2}|19[0-9]{2})([0-9]{2})([0-9]{2})[_\-T ]?([0-9]{2})([0-9]{2})([0-9]{2})"),
                // 2023-10-05-12-34-56 / 2023-10-05 12.34.56
                r(r"(?:^|[^0-9])(20[0-9]{2}|19[0-9]{2})[-_.]([0-9]{2})[-_.]([0-9]{2})[-_. ]+([0-9]{2})[-_.]?([0-9]{2})[-_.]?([0-9]{2})"),
            ],
            date_only: [
                r(r"(?:^|[^0-9])(20[0-9]{2})([0-9]{2})([0-9]{2})(?:[^0-9]|$)"),
                r(r"(?:^|[^0-9])(20[0-9]{2})-([0-9]{2})-([0-9]{2})(?:[^0-9]|$)"),
            ],
            epoch: r(r"(?:^|[^0-9])(1[3-9][0-9]{11})(?:[^0-9]|$)"),
        }
    })
}

fn valid(g: &[u32]) -> Option<NaiveDateTime> {
    let d = NaiveDate::from_ymd_opt(g[0] as i32, g[1], g[2])?;
    let dt = d.and_hms_opt(*g.get(3).unwrap_or(&0), *g.get(4).unwrap_or(&0), *g.get(5).unwrap_or(&0))?;
    if dt.year() < 1995 || dt > Local::now().naive_local() + Duration::days(2) {
        return None;
    }
    Some(dt)
}

fn groups(re: &Regex, s: &str) -> Option<Vec<u32>> {
    let c = re.captures(s)?;
    Some((1..c.len()).map(|i| c[i].parse().unwrap_or(0)).collect())
}

pub fn date_from_name(name: &str) -> Option<NaiveDateTime> {
    let p = pats();
    for re in &p.full {
        if let Some(dt) = groups(re, name).and_then(|g| valid(&g)) {
            return Some(dt);
        }
    }
    if let Some(c) = p.epoch.captures(name) {
        if let Ok(ms) = c[1].parse::<i64>() {
            if let Some(dt) = Local.timestamp_millis_opt(ms).single() {
                let dt = dt.naive_local();
                if dt.year() >= 2005 && dt.year() <= Local::now().year() {
                    return Some(dt);
                }
            }
        }
    }
    for re in &p.date_only {
        if let Some(dt) = groups(re, name).and_then(|g| valid(&g)) {
            return dt.date().and_hms_opt(12, 0, 0);
        }
    }
    None
}

/// Formats that the gallery does not show but a phone may send: they are taken over Wi-Fi too.
const OTHER_MEDIA: &[&str] = &[
    "jfif", "tif", "tiff", "jxl", "heics", "cr2", "cr3", "nef", "arw", "raf", "orf", "rw2", "3g2", "mpg", "mpeg", "mts", "m2ts", "ts", "wmv",
];

/// Only photos and videos are taken from the network: a program or a script must not get into the user's folder.
pub fn receivable(name: &str) -> bool {
    kind_of(name, false, false).is_some() || OTHER_MEDIA.contains(&ext(name).as_str())
}

fn ext(name: &str) -> String {
    name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default()
}

/// Android 11+ keeps a trashed file next to the original: `.trashed-<unix time when it expires>-<original name>`.
const TRASH_DAYS: i64 = 30;

/// Original name of a file in the Android trash, None for any other file.
pub fn untrashed_name(name: &str) -> Option<&str> {
    let head = name.get(..9)?;
    if !head.eq_ignore_ascii_case(".trashed-") {
        return None;
    }
    let (exp, orig) = name[9..].split_once('-')?;
    (!exp.is_empty() && exp.bytes().all(|b| b.is_ascii_digit()) && !orig.is_empty()).then_some(orig)
}

pub fn trashed_name(name: &str, now: i64) -> String {
    format!(".trashed-{}-{name}", now + TRASH_DAYS * 86400)
}

pub fn kind_of(name: &str, is_image: bool, is_video: bool) -> Option<&'static str> {
    let e = ext(name);
    if VIDEO_EXT.contains(&e.as_str()) {
        Some("video")
    } else if IMAGE_EXT.contains(&e.as_str()) {
        Some("image")
    } else if is_video {
        Some("video")
    } else if is_image {
        Some("image")
    } else {
        None
    }
}

pub fn source_of(path: &str, name: &str) -> String {
    let p = format!("{path}/{name}").to_lowercase();
    let n = name.to_lowercase();
    let has = |s: &str| p.contains(s);
    let r = if has("whatsapp") {
        "WhatsApp"
    } else if has("telegram") {
        "Telegram"
    } else if has("screenshot") {
        "Скриншоты"
    } else if has("screenrecord") || has("screen_record") || has("screen recordings") {
        "Запись экрана"
    } else if has("viber") {
        "Viber"
    } else if has("instagram") {
        "Instagram"
    } else if path.rsplit('/').next().unwrap_or("").eq_ignore_ascii_case("vk") || has("/vk/") || has("vkontakte") {
        "VK"
    } else if has("download") {
        "Загрузки"
    } else if has("/camera") || n.starts_with("img_") || n.starts_with("vid_") || n.starts_with("pxl_") {
        "Камера"
    } else {
        let top = path.split('/').next().unwrap_or("");
        return if top.is_empty() { "Другое".into() } else { top.into() };
    };
    r.into()
}

/// [`source_of`] for a folder on the PC, where files usually lie in 2026/2026-11 and not in the phone's folders.
pub fn local_source_of(path: &str, name: &str) -> String {
    static RE: OnceLock<(Regex, Regex)> = OnceLock::new();
    let (wa, year) = RE.get_or_init(|| {
        (
            Regex::new(r"^(img|vid)-[0-9]{8}-wa[0-9]+").unwrap(),
            Regex::new(r"^(19|20)[0-9]{2}(-[0-9]{2}){0,2}$").unwrap(),
        )
    });
    if wa.is_match(&name.to_lowercase()) {
        return "WhatsApp".into();
    }
    let s = source_of(path, name);
    if year.is_match(&s) {
        "Другое".into()
    } else {
        s
    }
}

/// layout: month | year | day | flat | phone
pub fn dest_rel_path(name: &str, phone_path: &str, dt: &NaiveDateTime, layout: &str) -> PathBuf {
    let mut p = PathBuf::new();
    match layout {
        "flat" => {}
        "year" => p.push(dt.format("%Y").to_string()),
        "day" => {
            p.push(dt.format("%Y").to_string());
            p.push(dt.format("%Y-%m-%d").to_string());
        }
        "phone" => {
            for part in phone_path.split('/').filter(|s| !s.is_empty()) {
                p.push(part);
            }
        }
        _ => {
            p.push(dt.format("%Y").to_string());
            p.push(dt.format("%Y-%m").to_string());
        }
    }
    p.push(name);
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn received_names() {
        for n in ["a.jpg", "IMG.HEIC", "v.mp4", "raw.DNG", "x.tiff"] {
            assert!(receivable(n), "{n}");
        }
        for n in ["a.exe", "a.jpg.exe", "a.jpg.", "a.jpg ", "a.svg", "a.html", "a.lnk", "a.bat", "jpg", ""] {
            assert!(!receivable(n), "{n}");
        }
    }

    #[test]
    fn trash_names() {
        assert_eq!(trashed_name("IMG_1.jpg", 1_000_000_000), ".trashed-1002592000-IMG_1.jpg");
        assert_eq!(untrashed_name(".trashed-1002592000-IMG-20231005-WA0001.jpg"), Some("IMG-20231005-WA0001.jpg"));
        for n in [".trashed-x-a.jpg", ".trashed--a.jpg", ".trashed-1-", ".pending-1-a.jpg", "a.jpg", "", "фото с моря.jpg"] {
            assert_eq!(untrashed_name(n), None, "{n}");
        }
    }

    #[test]
    fn dates() {
        let f = |s: &str| date_from_name(s).map(|d| d.format("%Y-%m-%dT%H:%M:%S").to_string());
        assert_eq!(f("IMG_20231005_123456.jpg").as_deref(), Some("2023-10-05T12:34:56"));
        assert_eq!(f("Screenshot_2023-10-05-12-34-56-123.png").as_deref(), Some("2023-10-05T12:34:56"));
        assert_eq!(f("IMG-20231005-WA0001.jpg").as_deref(), Some("2023-10-05T12:00:00"));
        assert_eq!(f("PXL_20231005_123456789.jpg").as_deref(), Some("2023-10-05T12:34:56"));
        assert_eq!(f("photo.jpg"), None);
        assert_eq!(source_of("Android/media/com.whatsapp/WhatsApp/Media", "x.jpg"), "WhatsApp");
        assert_eq!(source_of("DCIM/Camera", "IMG_1.jpg"), "Камера");
        assert_eq!(local_source_of("2026/2026-11", "photo.jpg"), "Другое");
        assert_eq!(local_source_of("2026-11-25", "photo.jpg"), "Другое");
        assert_eq!(local_source_of("2026/2026-11", "IMG-20261112-WA0006.jpg"), "WhatsApp");
        assert_eq!(local_source_of("2026/2026-11", "IMG_20261112_101010.jpg"), "Камера");
        assert_eq!(local_source_of("Отпуск", "photo.jpg"), "Отпуск");
    }
}
