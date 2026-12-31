"""Media helpers: date parsing from filenames, source classification, destination layout."""
import datetime
import os
import re

IMAGE_EXT = {".jpg", ".jpeg", ".png", ".heic", ".heif", ".webp", ".gif", ".dng", ".bmp", ".avif"}
VIDEO_EXT = {".mp4", ".mov", ".3gp", ".mkv", ".webm", ".avi", ".m4v"}

_PATTERNS = [
    # IMG_20231005_123456, VID_20231005_123456, PXL_20231005_123456789, Screenshot_20231005-123456
    re.compile(r"(?<!\d)(20\d{2}|19\d{2})(\d{2})(\d{2})[_\-T ]?(\d{2})(\d{2})(\d{2})"),
    # 2023-10-05-12-34-56 / 2023-10-05 12.34.56 / signal-2023-10-05-123456
    re.compile(r"(?<!\d)(20\d{2}|19\d{2})[-_.](\d{2})[-_.](\d{2})[-_. ]+(\d{2})[-_.]?(\d{2})[-_.]?(\d{2})"),
]
_DATE_ONLY = [
    re.compile(r"(?<!\d)(20\d{2})(\d{2})(\d{2})(?!\d)"),          # IMG-20231005-WA0001
    re.compile(r"(?<!\d)(20\d{2})-(\d{2})-(\d{2})(?!\d)"),
]
_EPOCH_MS = re.compile(r"(?<!\d)(1[3-9]\d{11})(?!\d)")          # 13-digit ms timestamps


def _valid(y, mo, d, h=0, mi=0, s=0):
    try:
        dt = datetime.datetime(int(y), int(mo), int(d), int(h), int(mi), int(s))
    except ValueError:
        return None
    if dt.year < 1995 or dt > datetime.datetime.now() + datetime.timedelta(days=2):
        return None
    return dt


def date_from_name(name):
    for p in _PATTERNS:
        m = p.search(name)
        if m:
            dt = _valid(*m.groups())
            if dt:
                return dt
    m = _EPOCH_MS.search(name)
    if m:
        try:
            dt = datetime.datetime.fromtimestamp(int(m.group(1)) / 1000)
            if 2005 <= dt.year <= datetime.datetime.now().year:
                return dt
        except (OverflowError, OSError, ValueError):
            pass
    for p in _DATE_ONLY:
        m = p.search(name)
        if m:
            dt = _valid(*m.groups())
            if dt:
                return dt.replace(hour=12)
    return None


# Android 11+ keeps a trashed file next to the original: .trashed-<unix time when it expires>-<original name>
_TRASHED = re.compile(r"^\.trashed-(\d+)-(.+)$", re.I)
TRASH_DAYS = 30


def untrashed_name(name):
    """Original name of a file in the Android trash, None for any other file."""
    m = _TRASHED.match(name)
    return m.group(2) if m else None


def trashed_name(name, now):
    return f".trashed-{int(now) + TRASH_DAYS * 86400}-{name}"


def kind_of(name, is_image_ct=False, is_video_ct=False):
    ext = os.path.splitext(name)[1].lower()
    if ext in VIDEO_EXT:
        return "video"
    if ext in IMAGE_EXT:
        return "image"
    if is_video_ct:
        return "video"
    if is_image_ct:
        return "image"
    return None


# Formats that the gallery does not show but a phone may send: they are taken over Wi-Fi too.
OTHER_MEDIA = {".jfif", ".tif", ".tiff", ".jxl", ".heics", ".cr2", ".cr3", ".nef", ".arw", ".raf", ".orf", ".rw2", ".3g2",
               ".mpg", ".mpeg", ".mts", ".m2ts", ".ts", ".wmv"}


def receivable(name):
    """Only photos and videos are taken from the network: a program or a script must not get into the user's folder."""
    return kind_of(name) is not None or os.path.splitext(name)[1].lower() in OTHER_MEDIA


def source_of(path, name):
    """Human label for where the file came from on the phone."""
    p = (path + "/" + name).lower()
    n = name.lower()
    if "whatsapp" in p:
        return "WhatsApp"
    if "telegram" in p:
        return "Telegram"
    if "screenshot" in p or "screenshots" in p:
        return "Скриншоты"
    if "screenrecord" in p or "screen_record" in p or "screen recordings" in p:
        return "Запись экрана"
    if "viber" in p:
        return "Viber"
    if "instagram" in p:
        return "Instagram"
    if "vk" == path.split("/")[-1].lower() or "/vk/" in p or "vkontakte" in p:
        return "VK"
    if "download" in p:
        return "Загрузки"
    if "/camera" in p or n.startswith(("img_", "vid_", "pxl_")):
        return "Камера"
    top = path.split("/")[0] if path else ""
    return top or "Другое"


_WHATSAPP_NAME = re.compile(r"^(img|vid)-\d{8}-wa\d+", re.I)
_YEAR_DIR = re.compile(r"^(19|20)\d{2}(-\d{2}){0,2}$")


def local_source_of(path, name):
    """source_of for a folder on the PC, where files usually lie in 2026/2026-11 and not in the phone's folders."""
    if _WHATSAPP_NAME.match(name):
        return "WhatsApp"
    s = source_of(path, name)
    return "Другое" if _YEAR_DIR.match(s) else s


def dest_rel_path(item, layout):
    """Relative destination path for an item. layout: 'month' | 'year' | 'day' | 'flat' | 'phone'."""
    dt = datetime.datetime.fromisoformat(item["date"])
    if layout == "flat":
        return item["name"]
    if layout == "year":
        return os.path.join(f"{dt:%Y}", item["name"])
    if layout == "day":
        return os.path.join(f"{dt:%Y}", f"{dt:%Y-%m-%d}", item["name"])
    if layout == "phone":
        return os.path.join(*item["path"].split("/"), item["name"])
    return os.path.join(f"{dt:%Y}", f"{dt:%Y-%m}", item["name"])


def is_heic(name):
    return name.lower().endswith((".heic", ".heif"))


def heic_turn(head):
    """EXIF orientation that means the same as the turn (irot) in the beginning of a HEIC file; 1 if there is none."""
    k = head.find(b"\0\0\0\x09irot")
    return {1: 8, 2: 3, 3: 6}.get(head[k + 8] & 3, 1) if 0 <= k < len(head) - 8 else 1


def turn_thumb(jpg, orientation):
    """iPhones give thumbnails of HEIC photos lying on their side. Writes the orientation into the JPEG, the browser
    turns it. The same in rust/src/media.rs."""
    if orientation == 1 or jpg[:2] != b"\xff\xd8":
        return jpg
    rest, k = b"", 2
    while k + 9 <= len(jpg) and jpg[k] == 0xFF and jpg[k + 1] != 0xDA:
        n = 2 + int.from_bytes(jpg[k + 2:k + 4], "big")
        if jpg[k + 1] in (0xC0, 0xC1, 0xC2):
            h, w = int.from_bytes(jpg[k + 5:k + 7], "big"), int.from_bytes(jpg[k + 7:k + 9], "big")
            if orientation != 3 and h > w:
                return jpg  # upright already
        if not (jpg[k + 1] == 0xE1 and jpg[k + 4:k + 8] == b"Exif"):
            rest += jpg[k:k + n]
        k += n
    exif = b"Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0" + bytes([orientation]) + b"\0\0\0\0\0\0"
    return b"\xff\xd8\xff\xe1" + (len(exif) + 2).to_bytes(2, "big") + exif + rest + jpg[k:]
