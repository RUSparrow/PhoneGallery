"""PhoneGallery — browse a phone's photos/videos like a gallery and copy them to a disk.

Run:  python app.py        (opens the UI in an app window)
"""
import sys

sys.coinit_flags = 0  # COINIT_MULTITHREADED: WPD objects are shared between server threads

import datetime
import glob
import json
import os
import secrets
import shutil
import socket
import string
import subprocess
import threading
import time
import traceback
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import comtypes

import media
import netphone
import recycle
import shellthumb
import updater
import wpd

APP_DIR = os.path.dirname(os.path.abspath(__file__))
STATIC = os.path.join(APP_DIR, "static")
DATA_DIR = os.path.join(os.environ.get("LOCALAPPDATA", os.path.expanduser("~")), "PhoneGallery")
THUMB_DIR = os.path.join(DATA_DIR, "thumbs")
VCACHE_DIR = os.path.join(DATA_DIR, "videocache")
for _d in (DATA_DIR, THUMB_DIR, VCACHE_DIR):
    os.makedirs(_d, exist_ok=True)
SETTINGS_FILE = os.path.join(DATA_DIR, "settings.json")
LEDGER_FILE = os.path.join(DATA_DIR, "ledger.json")

VERSION = "0.7.0"  # the same as in rust/Cargo.toml
PORT = int(os.environ.get("PHONEGALLERY_PORT", "8765"))
WIFI_PORT = PORT + 1

_tls = threading.local()


def com_init():
    if not getattr(_tls, "com", False):
        try:
            comtypes.CoInitializeEx(0)
        except OSError:
            pass
        _tls.com = True


def log(*a):
    try:
        print(datetime.datetime.now().strftime("%H:%M:%S"), *a, flush=True)
    except Exception:
        pass  # no console (pythonw / frozen exe)


LAST_UI = [time.time()]


def find_ffmpeg():
    p = shutil.which("ffmpeg")
    if p:
        return p
    pats = [os.path.join(os.environ.get("LOCALAPPDATA", ""), "Microsoft", "WinGet", "Packages", "*FFmpeg*", "*", "bin", "ffmpeg.exe"),
            r"C:\ffmpeg\bin\ffmpeg.exe", r"C:\Program Files\ffmpeg\bin\ffmpeg.exe"]
    for pat in pats:
        hits = glob.glob(pat)
        if hits:
            return hits[0]
    return None


FFMPEG = find_ffmpeg()


# ---------------------------------------------------------------- persistence
class JsonFile:
    def __init__(self, path, default):
        self.path = path
        self.lock = threading.Lock()
        try:
            # utf-8-sig: Notepad and PowerShell write UTF-8 with a BOM
            with open(path, encoding="utf-8-sig") as f:
                self.data = json.load(f)
            if not isinstance(self.data, dict):
                raise ValueError("not a JSON object")
        except FileNotFoundError:
            self.data = default
        except Exception as e:
            # Keep a copy: the next save() would otherwise overwrite the user's data with an empty object.
            try:
                shutil.copyfile(path, path + ".bad")
            except OSError:
                pass
            log(f"cannot read {path} ({e}), saved a copy as {path}.bad")
            self.data = default

    def save(self):
        with self.lock:
            tmp = self.path + ".tmp"
            with open(tmp, "w", encoding="utf-8") as f:
                json.dump(self.data, f, ensure_ascii=False, indent=1)
            os.replace(tmp, self.path)


settings = JsonFile(SETTINGS_FILE, {})
settings.data.setdefault("dest", "")
settings.data.setdefault("layout", "month")
ledger = JsonFile(LEDGER_FILE, {})  # {device_serial: {"name|size": "C:\\path"}}


phones = JsonFile(os.path.join(DATA_DIR, "phones.json"), {})  # {phone id: {"name", "key", "fp", "host"}}, paired over Wi-Fi
finder = netphone.Finder()


def item_key(it):
    return f"{it['name']}|{it['size']}"


# ---------------------------------------------------------------- device state
class State:
    def __init__(self):
        self.lock = threading.RLock()
        self.device = None
        self.device_name = ""
        self.serial = ""
        self.local = None  # folder on this PC shown instead of a phone
        self.local_auto = False  # opened by itself at start: a phone may replace it
        self.items = []
        self.scan = {"state": "idle", "folders": 0, "current": "", "error": None, "started": 0}
        self.scan_gen = 0


S = State()


def serial_from_pnp(pnp):
    if netphone.is_net(pnp):
        return pnp
    parts = pnp.split("#")
    return parts[2] if len(parts) > 2 else pnp


def paired(pid):
    """What is needed to talk to a phone, None if it is not paired. A phone paired before 0.6 has no "fp":
    its key was sent in the open to whoever answered, so it is not used any more."""
    p = phones.data.get(pid)
    return p if p and p.get("key") and p.get("fp") else None


def open_net_phone(pnp):
    pid = pnp[len(netphone.PREFIX):]
    known = paired(pid)
    if not known:
        raise netphone.PhoneError("Этот телефон ещё не подключён по Wi-Fi")
    try:
        dev = netphone.NetPhone(finder, pid, known)
    except netphone.Unpaired:
        phones.data.pop(pid, None)
        phones.save()
        raise
    host = finder.get(pid)["host"]
    if known.get("host") != host:
        known["host"] = host
        phones.save()
    return dev


def net_devices():
    """Paired phones that are on the network now, in the form of wpd.list_devices()."""
    return [(netphone.PREFIX + p["id"], "📶 " + p["name"]) for p in finder.fresh() if paired(p["id"])]


def all_devices():
    return wpd.list_devices() + net_devices()


def connect(pnp, name):
    net = open_net_phone(pnp) if netphone.is_net(pnp) else None  # may take seconds: not under the lock
    with S.lock:
        if S.device:
            S.device.close()
        S.device = net or wpd.Device(pnp, name)
        S.device_name = name
        S.serial = serial_from_pnp(pnp)
        S.local = None
        S.items = []
        S.scan_gen += 1
    start_scan()


def folder_name(path):
    return os.path.basename(path.rstrip("\\/")) or path


def known_folders():
    """Folders offered for offline viewing: the last opened one and the transfer destination."""
    out = []
    for p in (settings.data.get("folder"), settings.data.get("dest")):
        if p and os.path.isdir(p) and os.path.normcase(p) not in [os.path.normcase(x) for x in out]:
            out.append(p)
    return out


def open_folder(path, auto=False):
    """Show a folder of this PC as the gallery, no phone needed."""
    with T.lock:
        if busy():
            raise RuntimeError("Дождитесь конца переноса или удаления, потом откройте папку")
        with S.lock:
            if S.device:
                S.device.close()
            S.device = None
            S.device_name = folder_name(path)
            S.serial = ""
            S.local = path
            S.local_auto = auto
            S.items = []
            S.scan_gen += 1
    if not auto:
        settings.data["folder"] = path
        settings.save()
    start_scan()


SKIP_DIRS = {"android/data", "android/obb", "lost.dir"}
PRIORITY = ["DCIM", "Pictures", "Movies", "Download", "Documents", "Telegram", "WhatsApp"]


def start_scan():
    gen = S.scan_gen
    if S.device is None and S.local is None:
        # Nothing to scan: never leave the UI showing "scanning" forever.
        S.scan.update(state="idle", folders=0, current="", error=None, started=0)
        return
    S.scan.update(state="scanning", folders=0, current="", error=None, started=time.time())
    scan = _scan_local if S.local else _scan_net if netphone.is_net(S.device.pnp_id) else _scan
    threading.Thread(target=scan, args=(gen,), daemon=True).start()


def _scan_local(gen):
    root = S.local
    try:
        if not root or not os.path.isdir(root):
            raise FileNotFoundError("папка не найдена")
        stack = [(root, "")]
        while stack:
            folder, rel = stack.pop()
            if S.scan_gen != gen:
                return
            S.scan["folders"] += 1
            S.scan["current"] = rel
            try:
                entries = list(os.scandir(folder))
            except OSError:
                continue  # no access
            for e in entries:
                if e.name.startswith((".", "$")):
                    continue
                try:
                    if e.is_symlink() or getattr(e, "is_junction", bool)():  # Python 3.12+
                        continue
                    if e.is_dir():
                        sub = f"{rel}/{e.name}" if rel else e.name
                        if sub.lower() not in SKIP_DIRS:
                            stack.append((e.path, sub))
                        continue
                    kind = media.kind_of(e.name)
                    if not kind:
                        continue
                    info = e.stat()
                    mtime = datetime.datetime.fromtimestamp(max(info.st_mtime, 0))
                except (OSError, OverflowError, ValueError):
                    continue
                if not info.st_size:
                    continue
                dt = media.date_from_name(e.name)
                it = {"oid": "", "file": e.path, "name": e.name, "size": info.st_size, "path": rel, "kind": kind,
                      "source": media.local_source_of(rel, e.name),
                      "date": (dt or mtime).replace(microsecond=0).isoformat(),
                      "dsrc": "name" if dt else "mtime", "copied": True}
                with S.lock:
                    if S.scan_gen != gen:
                        return
                    it["i"] = len(S.items)
                    S.items.append(it)
        if S.scan_gen == gen:
            S.scan.update(state="done", current="")
            log(f"folder scan done: {len(S.items)} items in {time.time() - S.scan['started']:.1f}s")
    except Exception as e:
        if S.scan_gen == gen:
            S.scan.update(state="error", error=str(e))


def _scan(gen):
    com_init()
    dev = S.device
    try:
        storages = dev.children("DEVICE")
        for st in storages:
            sinfo = dev.info(st)
            tops = [(c, dev.info(c)) for c in dev.children(st)]
            order = {n.lower(): i for i, n in enumerate(PRIORITY)}
            tops.sort(key=lambda t: order.get((t[1]["name"] or "").lower(), 99))
            for oid, info in tops:
                if S.scan_gen != gen:
                    return
                _visit(dev, oid, info, "", gen, multi=len(storages) > 1 and sinfo["name"])
        if S.scan_gen == gen:
            S.scan.update(state="done", current="")
            log(f"scan done: {len(S.items)} items in {time.time() - S.scan['started']:.1f}s")
    except Exception as e:
        traceback.print_exc()
        if S.scan_gen == gen:
            S.scan.update(state="error", error=str(e))


def _scan_net(gen):
    try:
        for kind, *v in S.device.files():
            if S.scan_gen != gen:
                return
            if kind == "dir":
                S.scan["folders"] += 1
                S.scan["current"] = v[0]
                continue
            oid, size, ms = v
            path, _, name = oid.partition(":")[2].rpartition("/")
            k = media.kind_of(media.untrashed_name(name) or name)
            if k:
                _add(gen, oid, name, size, path, k, datetime.datetime.fromtimestamp(max(ms, 0) / 1000))
        if S.scan_gen == gen:
            S.scan.update(state="done", current="")
            log(f"Wi-Fi scan done: {len(S.items)} items in {time.time() - S.scan['started']:.1f}s")
    except Exception as e:
        if S.scan_gen == gen:
            S.scan.update(state="error", error=str(e))


def _visit(dev, oid, info, path, gen, multi=None):
    name = info["name"] or ""
    if info["ctype"] == wpd.CT_FOLDER or info["ctype"] == wpd.CT_FUNC:
        sub = f"{path}/{name}" if path else name
        low = sub.lower()
        if name.startswith(".") or low in SKIP_DIRS:
            return
        S.scan["folders"] += 1
        S.scan["current"] = sub
        for c in dev.children(oid):
            if S.scan_gen != gen:
                return
            try:
                ci = dev.info(c)
            except Exception:
                continue
            _visit(dev, c, ci, sub, gen)
        return
    file_name = name
    name = media.untrashed_name(name) or name
    if name.startswith(".") or not info["size"]:
        return  # .pending-*, hidden, empty
    kind = media.kind_of(name, info["ctype"] == wpd.CT_IMAGE, info["ctype"] == wpd.CT_VIDEO)
    if kind:
        _add(gen, oid, file_name, info["size"], path, kind, info["modified"])


def _add(gen, oid, file_name, size, path, kind, modified):
    trashed = media.untrashed_name(file_name)
    name = trashed or file_name  # in the phone's trash: listed there under its own name
    dt = media.date_from_name(name)
    dsrc = "name"
    if not dt:
        dt = modified or datetime.datetime(1970, 1, 1)
        dsrc = "mtime"
    it = {
        "oid": oid, "name": name, "size": size, "path": path, "kind": kind,
        "source": media.source_of(path, name), "date": dt.replace(microsecond=0).isoformat(), "dsrc": dsrc,
        "file_name": file_name, "trashed": bool(trashed),
    }
    with S.lock:
        if S.scan_gen != gen:
            return
        it["i"] = len(S.items)
        it["copied"] = copied_path(it) is not None
        S.items.append(it)


def copied_path(it):
    """Where this item already lives on the PC (ledger or expected destination), else None."""
    if it.get("file"):  # shown from a folder on this PC
        return it["file"] if os.path.exists(it["file"]) else None
    # The same phone has another serial over USB than over Wi-Fi, so for Wi-Fi look at everything copied so far.
    serials = list(ledger.data) if netphone.is_net(S.serial) else [S.serial]
    for s in serials:
        p = ledger.data.get(s, {}).get(item_key(it))
        if p and os.path.exists(p):
            return p
    dest = settings.data.get("dest")
    if dest:
        cand = os.path.join(dest, media.dest_rel_path(it, settings.data.get("layout", "month")))
        try:
            if os.path.getsize(cand) == it["size"]:
                return cand
        except OSError:
            pass
    return None


def public_item(it):
    out = {k: it[k] for k in ("i", "name", "size", "path", "kind", "source", "date", "dsrc", "copied")}
    out.update({k: True for k in ("trashed", "deleted") if it.get(k)})
    return out


def hidden(it):
    """Not in the gallery any more: in the phone's trash or deleted."""
    return it.get("trashed") or it.get("deleted")


# ---------------------------------------------------------------- thumbnails / preview
def thumb_cache_path(it):
    safe = "".join(ch if ch.isalnum() or ch in "._-" else "_" for ch in it["name"])
    turned = "_t" if media.is_heic(it["name"]) else ""  # up to 0.6.0 these were kept lying on their side
    return os.path.join(THUMB_DIR, f"{safe}_{it['size']}{turned}.jpg")


_ff_lock = threading.Semaphore(2)


def local_thumb(it, out):
    """Thumbnail of a file on this PC: from Windows itself, else from ffmpeg."""
    tmp = f"{out}.{secrets.token_hex(4)}.jpg"  # never let a half-written file into the cache
    try:
        if shellthumb.make_thumb(it["file"], tmp) or video_thumb_from_file(it["file"], tmp, it["kind"] == "video"):
            os.replace(tmp, out)
            return True
    except OSError as e:
        log("thumbnail error", it["name"], e)
    finally:
        if os.path.exists(tmp):
            os.remove(tmp)
    return False


def video_thumb_from_file(src, out, seek=True):
    if not FFMPEG:
        return False
    with _ff_lock:
        try:
            if seek:
                subprocess.run([FFMPEG, "-y", "-loglevel", "error", "-ss", "1", "-i", src, "-frames:v", "1",
                                "-vf", "scale=320:-2", out], timeout=60, creationflags=0x08000000)
            if not os.path.exists(out) or os.path.getsize(out) == 0:
                subprocess.run([FFMPEG, "-y", "-loglevel", "error", "-i", src, "-frames:v", "1",
                                "-vf", "scale=320:-2", out], timeout=60, creationflags=0x08000000)
        except Exception:
            return False
    return os.path.exists(out) and os.path.getsize(out) > 0


def get_thumb(it):
    cp = thumb_cache_path(it)
    if os.path.exists(cp):
        with open(cp, "rb") as f:
            return f.read()
    if it.get("file"):
        if not local_thumb(it, cp):
            return None
        with open(cp, "rb") as f:
            return f.read()
    if it["kind"] == "image" or netphone.is_net(S.serial):  # the app on the phone makes video thumbnails too
        try:
            data = S.device.read_all(it["oid"], thumb=True)
            if data and media.is_heic(it["name"]) and not netphone.is_net(S.serial):
                chunks = S.device.read_chunks(it["oid"])  # only the beginning, the turn is written there
                data = media.turn_thumb(data, media.heic_turn(next(chunks, b"")))
                chunks.close()
            if data:
                with open(cp, "wb") as f:
                    f.write(data)
                return data
        except Exception:
            pass
        if it["kind"] == "image":
            return None
    # video: only possible from a local copy (phones don't expose video thumbnails over MTP)
    local = copied_path(it) or vcache_ready(it)
    if local and video_thumb_from_file(local, cp):
        with open(cp, "rb") as f:
            return f.read()
    return None


def vcache_path(it):
    safe = "".join(ch if ch.isalnum() or ch in "._-" else "_" for ch in it["name"])
    return os.path.join(VCACHE_DIR, f"{it['size']}_{safe}")


def vcache_ready(it):
    p = vcache_path(it)
    return p if os.path.exists(p) and os.path.getsize(p) == it["size"] else None


VPREP = {}  # i -> {"done": bytes, "total": bytes, "state": "..."}


def prepare_video(it):
    """Make a local copy of a video so the browser can play/seek it (MTP streams can't seek)."""
    i = it["i"]
    if copied_path(it) or vcache_ready(it) or netphone.is_net(S.serial):  # over Wi-Fi seeking works as is
        VPREP[i] = {"done": it["size"], "total": it["size"], "state": "ready"}
        return
    if VPREP.get(i, {}).get("state") == "loading":
        return
    VPREP[i] = {"done": 0, "total": it["size"], "state": "loading"}

    def run():
        com_init()
        p = vcache_path(it)
        try:
            # keep cache small: drop old files when above 3 GB
            files = sorted(glob.glob(os.path.join(VCACHE_DIR, "*")), key=os.path.getmtime)
            total = sum(os.path.getsize(f) for f in files)
            while files and total + it["size"] > 3 * 1024 ** 3:
                f = files.pop(0)
                total -= os.path.getsize(f)
                os.remove(f)
            with open(p + ".part", "wb") as f:
                for ch in S.device.read_chunks(it["oid"]):
                    f.write(ch)
                    VPREP[i]["done"] += len(ch)
            os.replace(p + ".part", p)
            VPREP[i]["state"] = "ready"
            get_thumb(it)
        except Exception as e:
            VPREP[i]["state"] = "error: " + str(e)

    threading.Thread(target=run, daemon=True).start()


# ---------------------------------------------------------------- transfer
class Transfer:
    def __init__(self):
        self.lock = threading.Lock()
        self.st = {"state": "idle"}
        self.cancel = False


T = Transfer()
D = Transfer()  # the same kind of background job: deleting files. Started under T.lock.


def busy():
    return "running" in (T.st["state"], D.st["state"])


def unique_target(target):
    base, ext = os.path.splitext(target)
    n = 1
    while os.path.exists(target):
        target = f"{base} ({n}){ext}"
        n += 1
    return target


def start_transfer(ids, dest, layout):
    with T.lock:
        if busy():
            raise RuntimeError("Дождитесь конца удаления" if D.st["state"] == "running" else "Перенос уже идёт")
        items = [S.items[i] for i in ids if 0 <= i < len(S.items)]
        need = sum(it["size"] for it in items if not copied_path(it))
        os.makedirs(dest, exist_ok=True)
        free = shutil.disk_usage(dest).free
        if need > free:
            gb = lambda b: f"{b / 1e9:.2f}".replace(".", ",")
            raise RuntimeError(f"Не хватает места: нужно {gb(need)} ГБ, свободно {gb(free)} ГБ")
        T.cancel = False
        T.st = {"state": "running", "total_files": len(items), "done_files": 0, "copied": 0, "skipped": 0,
                "total_bytes": sum(it["size"] for it in items), "done_bytes": 0, "current": "",
                "cur_done": 0, "cur_total": 0, "errors": [], "started": time.time(), "dest": dest, "speed": 0}
    threading.Thread(target=_transfer, args=(items, dest, layout), daemon=True).start()


def _transfer(items, dest, layout):
    com_init()
    st = T.st
    led = ledger.data.setdefault(S.serial, {})
    speed_win = []
    last_save = time.time()
    for it in items:
        if T.cancel:
            break
        st["current"] = it["name"]
        st["cur_done"] = 0
        st["cur_total"] = it["size"]
        target = os.path.join(dest, media.dest_rel_path(it, layout))
        existing = copied_path(it)
        if existing or (os.path.exists(target) and os.path.getsize(target) == it["size"]):
            led[item_key(it)] = existing or target
            it["copied"] = True
            st["skipped"] += 1
            st["done_files"] += 1
            st["done_bytes"] += it["size"]
            continue
        os.makedirs(os.path.dirname(target), exist_ok=True)
        target = unique_target(target)
        ok = False
        for attempt in range(3):
            if T.cancel:
                break
            part = target + ".part"
            got = 0
            try:
                with open(part, "wb", buffering=0) as f:
                    for ch in S.device.read_chunks(it["oid"]):
                        f.write(ch)
                        got += len(ch)
                        st["cur_done"] = got
                        now = time.time()
                        speed_win.append((now, len(ch)))
                        while speed_win and now - speed_win[0][0] > 4:
                            speed_win.pop(0)
                        span = max(now - speed_win[0][0], 0.5)
                        st["speed"] = sum(b for _, b in speed_win) / span
                        if T.cancel:
                            raise InterruptedError()
                if got != it["size"]:
                    raise IOError(f"размер не совпал: {got} из {it['size']}")
                os.replace(part, target)
                ts = datetime.datetime.fromisoformat(it["date"]).timestamp()
                if ts > 0:
                    os.utime(target, (ts, ts))
                ok = True
                break
            except InterruptedError:
                break
            except Exception as e:
                try:
                    os.remove(part)
                except OSError:
                    pass
                if attempt == 2:
                    st["errors"].append({"name": it["name"], "error": str(e)})
                    log("transfer error", it["name"], e)
                else:
                    time.sleep(1.5)
        if T.cancel:
            try:
                os.remove(target + ".part")
            except OSError:
                pass
            break
        st["done_files"] += 1
        st["done_bytes"] += it["size"]
        if ok:
            st["copied"] += 1
            led[item_key(it)] = target
            it["copied"] = True
            if it["kind"] == "video" and not os.path.exists(thumb_cache_path(it)):
                threading.Thread(target=get_thumb, args=(it,), daemon=True).start()
        if time.time() - last_save > 5:
            ledger.save()
            last_save = time.time()
    ledger.save()
    st["state"] = "cancelled" if T.cancel else "done"
    st["current"] = ""
    st["finished"] = time.time()
    log("transfer", st["state"], st["copied"], "copied", st["skipped"], "skipped", len(st["errors"]), "errors")


# ---------------------------------------------------------------- deleting
def start_delete(ids, gen, mode):
    """mode: "trash" (phone's trash or Windows Recycle Bin), "forever", "restore" (from the phone's trash)."""
    with T.lock:
        if busy():
            raise RuntimeError("Дождитесь конца переноса или удаления")
        with S.lock:
            # numbers from an old list would point at other files
            if gen != S.scan_gen or S.scan["state"] == "scanning":
                raise RuntimeError("Список файлов обновляется. Дождитесь конца сканирования и выберите заново.")
            items = [S.items[i] for i in ids]
            dev, local = S.device, S.local
        if mode == "restore" and local:
            raise RuntimeError("Файлы с ПК восстанавливаются из корзины Windows")
        if any(it.get("deleted") or bool(it.get("trashed")) != (mode == "restore")
               and not (mode == "forever" and it.get("trashed")) for it in items):
            raise RuntimeError("Часть файлов уже удалена. Обновите список (⟳) и выберите заново.")
        D.cancel = False
        D.st = {"state": "running", "mode": mode, "gen": gen, "total": len(items), "done": 0, "ids": [],
                "current": "", "errors": [], "started": time.time()}
    threading.Thread(target=_delete, args=(items, dev, gen, mode), daemon=True).start()


def _delete(items, dev, gen, mode):
    com_init()
    st = D.st
    for it in items:
        if D.cancel or S.scan_gen != gen:
            break
        st["current"] = it["name"]
        try:
            if it.get("file"):
                delete_local(it, mode)
            else:
                delete_on_phone(dev, it, mode)
            with S.lock:
                if mode == "forever" or it.get("file"):
                    it["deleted"] = True
                else:
                    it["trashed"] = mode == "trash"
            st["ids"].append(it["i"])
        except Exception as e:
            st["errors"].append({"name": it["name"], "error": str(e)})
            log("delete error", mode, it["name"], e)
        st["done"] += 1
    st.update(current="", finished=time.time(), state="done" if st["done"] == st["total"] else "cancelled")
    log("delete", mode, st["state"], len(st["ids"]), "done", len(st["errors"]), "errors")


def has_full_copy(it):
    p = copied_path(it)
    try:
        return bool(p) and os.path.getsize(p) == it["size"]
    except OSError:
        return False


def delete_local(it, mode):
    # the file may have been replaced since the scan: only delete the one the user saw
    if not os.path.isfile(it["file"]):
        raise OSError("файла уже нет в папке")
    if os.path.getsize(it["file"]) != it["size"]:
        raise OSError("файл изменился после сканирования, обновите список")
    if mode == "forever":
        os.remove(it["file"])
    else:
        recycle.recycle(it["file"])


def delete_on_phone(dev, it, mode):
    if netphone.is_net(dev.pnp_id):  # the app compares the name and the size itself
        oid = dev.change(it["oid"], it["size"], mode)
        if oid:
            it["oid"], it["file_name"] = oid, oid.partition(":")[2].rpartition("/")[2]
            if mode == "restore":
                it["name"] = it["file_name"]  # another file may have taken the old name
        return
    try:
        info = dev.info(it["oid"])
    except Exception:
        raise OSError("файл не найден на телефоне, обновите список")
    if info["name"] != it["file_name"] or info["size"] != it["size"]:
        raise OSError("файл изменился после сканирования, обновите список")
    if mode == "forever":
        dev.delete(it["oid"])
        return
    name = media.trashed_name(it["name"], time.time()) if mode == "trash" else it["name"]
    dev.rename(it["oid"], name)
    it["file_name"] = name


# ---------------------------------------------------------------- Wi-Fi receive
class Wifi:
    def __init__(self):
        self.server = None
        self.token = None
        self.received = []
        self.active = {}
        self.last_use = 0.0  # when a phone last used the link


W = Wifi()


WIFI_SPARE = 200 << 20  # room left on the disk after a received file
# receiving is turned off by itself after this many seconds without use
WIFI_IDLE = int(os.environ.get("PHONEGALLERY_WIFI_IDLE") or 30 * 60)


def wifi_timer(srv):
    while W.server is srv:
        time.sleep(min(WIFI_IDLE, 10))
        if W.server is srv and not W.active and time.time() - W.last_use >= WIFI_IDLE:
            log("Wi-Fi receiving is off: nobody used it")
            wifi_stop()


def wifi_refuse(name, size, dest):
    """Why a file cannot be received, or None."""
    if not media.receivable(name):
        return "можно отправлять только фото и видео"
    d = os.path.abspath(dest)
    while not os.path.isdir(d) and os.path.dirname(d) != d:
        d = os.path.dirname(d)  # the folder is created when the first file comes
    try:
        free = shutil.disk_usage(d).free
    except OSError:
        free = 0
    return "на диске компьютера не хватает места" if free < size + WIFI_SPARE else None


def lan_ip():
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        s.connect(("10.255.255.255", 1))  # no packet is sent; picks the outward interface
        return s.getsockname()[0]
    except OSError:
        return "127.0.0.1"
    finally:
        s.close()


def wifi_start():
    if not W.server:
        W.token = secrets.token_urlsafe(6)
        W.server = ThreadingHTTPServer(("0.0.0.0", WIFI_PORT), WifiHandler)
        W.server.daemon_threads = True
        W.last_use = time.time()
        threading.Thread(target=W.server.serve_forever, daemon=True).start()
        threading.Thread(target=wifi_timer, args=(W.server,), daemon=True).start()
    W.last_use = time.time()
    url = f"http://{lan_ip()}:{WIFI_PORT}/w/{W.token}"
    try:
        import segno
        qr = segno.make(url, error="m").svg_inline(scale=6, dark="#111", light="#fff")
    except Exception:
        qr = ""
    return {"on": True, "url": url, "qr": qr}


def wifi_stop():
    if W.server:
        srv = W.server
        W.server = None
        W.token = None  # a phone that is still connected must not go on

        def close():
            srv.shutdown()
            srv.server_close()  # free the port: receiving may be turned on again

        threading.Thread(target=close, daemon=True).start()
    return {"on": False}


# ---------------------------------------------------------------- misc helpers
def list_drives():
    out = []
    for letter in string.ascii_uppercase:
        root = f"{letter}:\\"
        if os.path.exists(root):
            try:
                du = shutil.disk_usage(root)
            except OSError:
                continue
            label = ""
            try:
                buf = __import__("ctypes").create_unicode_buffer(261)
                __import__("ctypes").windll.kernel32.GetVolumeInformationW(root, buf, 261, None, None, None, None, 0)
                label = buf.value
            except Exception:
                pass
            dtype = __import__("ctypes").windll.kernel32.GetDriveTypeW(root)
            out.append({"root": root, "label": label, "free": du.free, "total": du.total,
                        "removable": dtype == 2 or (dtype == 3 and letter not in "C")})
    return out


def pick_folder(initial, title="Куда сохранять фото и видео"):
    res = {}

    def run():
        import tkinter
        from tkinter import filedialog
        r = tkinter.Tk()
        r.withdraw()
        r.attributes("-topmost", True)
        res["path"] = filedialog.askdirectory(initialdir=initial or None, title=title)
        r.destroy()

    t = threading.Thread(target=run)
    t.start()
    t.join()
    p = res.get("path") or ""
    return os.path.normpath(p) if p else ""


# ---------------------------------------------------------------- HTTP
class Base(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def end_headers(self):
        self.send_header("X-Content-Type-Options", "nosniff")
        super().end_headers()

    def log_message(self, fmt, *args):
        pass

    def send_json(self, obj, code=200):
        body = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def send_bytes(self, data, ctype, cache=True, csp=None):
        self.send_response(200)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        if cache:
            self.send_header("Cache-Control", "max-age=3600")
        if csp:
            self.send_header("Content-Security-Policy", csp)
        self.end_headers()
        self.wfile.write(data)

    def send_file(self, path, ctype):
        size = os.path.getsize(path)
        rng = self.headers.get("Range")
        start, end = 0, size - 1
        if rng and rng.startswith("bytes="):
            a, _, b = rng[6:].split(",")[0].partition("-")
            if a:
                start = int(a)
                end = int(b) if b else size - 1
            else:
                start = size - int(b)
            end = min(end, size - 1)
            self.send_response(206)
            self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
        else:
            self.send_response(200)
        self.send_header("Content-Type", ctype)
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Content-Length", str(end - start + 1))
        self.end_headers()
        with open(path, "rb") as f:
            f.seek(start)
            left = end - start + 1
            while left > 0:
                ch = f.read(min(1 << 20, left))
                if not ch:
                    break
                try:
                    self.wfile.write(ch)
                except (ConnectionError, OSError):
                    return
                left -= len(ch)

    def send_from_phone(self, it):
        """Pass a file of a Wi-Fi phone through, a part of it if the browser asked for one (seeking in a video)."""
        r = S.device.open_range(it["oid"], self.headers.get("Range"))
        try:
            self.send_response(r.status)
            for h in ("Content-Length", "Content-Range"):
                if r.getheader(h):
                    self.send_header(h, r.getheader(h))
            self.send_header("Content-Type", mime_of(it["name"]))
            self.send_header("Accept-Ranges", "bytes")
            self.end_headers()
            shutil.copyfileobj(r, self.wfile, 1 << 18)
            if r.length:
                self.close_connection = True  # the phone vanished half-way: the browser must not wait for the rest
        except OSError:
            self.close_connection = True
        finally:
            r.conn.close()

    def read_json(self):
        n = int(self.headers.get("Content-Length") or 0)
        return json.loads(self.rfile.read(n) or b"{}") if n else {}


MIME = {".html": "text/html; charset=utf-8", ".js": "application/javascript; charset=utf-8",
        ".css": "text/css; charset=utf-8", ".svg": "image/svg+xml", ".png": "image/png", ".ico": "image/x-icon",
        ".wasm": "application/wasm"}


def bad_ids_error(requested, valid):
    """Refuse a transfer whose ids are not (all) in the current list instead of silently copying nothing."""
    if requested == 0:
        return "Ничего не выбрано"
    if valid < requested:
        return (f"Не найдено файлов: {requested - valid} из {requested}. "
                "Список на телефоне изменился, обновите его (⟳) и выберите заново.")
    return None


def mime_of(name):
    ext = os.path.splitext(name)[1].lower()
    return {".jpg": "image/jpeg", ".jpeg": "image/jpeg", ".png": "image/png", ".gif": "image/gif",
            ".webp": "image/webp", ".heic": "image/heic", ".heif": "image/heif", ".avif": "image/avif", ".bmp": "image/bmp",
            ".mp4": "video/mp4", ".m4v": "video/mp4", ".mov": "video/quicktime", ".3gp": "video/3gpp",
            ".webm": "video/webm", ".mkv": "video/x-matroska", ".avi": "video/x-msvideo"}.get(ext, "application/octet-stream")


# The page runs only its own scripts, whatever gets into it. The same in rust/src/main.rs.
CSP = ("default-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; style-src 'self' 'unsafe-inline'; "
       "object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'")


class Handler(Base):
    def _own_page(self):
        """Requests are only taken from this program's window. Otherwise any site opened in a browser on this PC could
        post to 127.0.0.1 and delete files, or point its own name at 127.0.0.1 and read the photos.
        Browsers send Sec-Fetch-Site themselves, a page cannot change it."""
        # the window itself may be opened by a link, there is nothing of the user's in it
        if self.path.partition("?")[0] != "/" and self.headers.get("Sec-Fetch-Site") not in (None, "same-origin", "none"):
            return False
        hosts = (f"127.0.0.1:{PORT}", f"localhost:{PORT}")
        origin = self.headers.get("Origin")
        return self.headers.get("Host") in hosts and (origin is None or origin in [f"http://{h}" for h in hosts])

    def _item(self, q):
        i = int(q.get("i", ["-1"])[0])
        if 0 <= i < len(S.items):
            return S.items[i]
        return None

    def do_GET(self):
        com_init()
        if not self._own_page():
            return self.send_error(403)
        LAST_UI[0] = time.time()
        u = urllib.parse.urlparse(self.path)
        q = urllib.parse.parse_qs(u.query)
        p = u.path
        try:
            if p == "/" or p.startswith("/static/"):
                name = "index.html" if p == "/" else p[len("/static/"):]
                fp = os.path.normpath(os.path.join(STATIC, name))
                if not fp.startswith(STATIC) or not os.path.isfile(fp):
                    return self.send_error(404)
                with open(fp, "rb") as f:
                    return self.send_bytes(f.read(), MIME.get(os.path.splitext(fp)[1], "application/octet-stream"),
                                           cache=False, csp=CSP if name == "index.html" else None)
            if p == "/api/update":
                return self.send_json(U.public())
            if p == "/api/devices":
                try:
                    devs = [{"pnp": a, "name": b} for a, b in wpd.list_devices()]
                except Exception:
                    devs = []  # no phone support on this PC: folders and Wi-Fi still work
                devs += [{"pnp": a, "name": b} for a, b in net_devices()]
                return self.send_json({"devices": devs, "connected": S.device.pnp_id if S.device else None,
                                       "name": S.device_name, "local": S.local,
                                       "folders": [{"path": f, "name": folder_name(f)} for f in known_folders()]})
            if p == "/api/state":
                since = int(q.get("since", ["0"])[0])
                with S.lock:
                    new = [public_item(it) for it in S.items[since:]]
                    head = {"scan": dict(S.scan), "since": since, "total": len(S.items), "items": new,
                            "gen": S.scan_gen, "device": S.device_name, "local": S.local}
                return self.send_json({**head, "settings": settings.data,
                                       "ffmpeg": bool(FFMPEG)})
            if p == "/api/phones":
                return self.send_json({"phones": [
                    {"id": f["id"], "pnp": netphone.PREFIX + f["id"], "name": f["name"], "paired": bool(paired(f["id"]))}
                    for f in sorted(finder.fresh(), key=lambda f: f["name"])]})
            if p == "/api/copied":
                return self.send_json({"copied": [it["i"] for it in S.items if it.get("copied")]})
            if p == "/api/thumb":
                it = self._item(q)
                data = get_thumb(it) if it else None
                if not data:
                    self.send_response(204)
                    self.send_header("Content-Length", "0")
                    return self.end_headers()
                return self.send_bytes(data, "image/jpeg")
            if p == "/api/view":
                it = self._item(q)
                if not it:
                    return self.send_error(404)
                local = copied_path(it) or (vcache_ready(it) if it["kind"] == "video" else None)
                if local:
                    return self.send_file(local, mime_of(it["name"]))
                if it.get("file"):
                    return self.send_error(404)  # deleted or moved since the scan
                if netphone.is_net(S.serial):
                    return self.send_from_phone(it)
                if it["kind"] == "video":
                    return self.send_error(409, "prepare first")
                data = S.device.read_all(it["oid"])
                return self.send_bytes(data, mime_of(it["name"]))
            if p == "/api/video_prep":
                it = self._item(q)
                prepare_video(it)
                return self.send_json(VPREP.get(it["i"], {}))
            if p == "/api/transfer":
                return self.send_json(T.st)
            if p == "/api/delete":
                return self.send_json(D.st)
            if p == "/api/drives":
                return self.send_json({"drives": list_drives()})
            if p == "/api/wifi":
                return self.send_json({"on": bool(W.server), "received": W.received[-200:],
                                       "active": list(W.active.values())})
            return self.send_error(404)
        except (ConnectionError, BrokenPipeError):
            pass
        except Exception as e:
            traceback.print_exc()
            try:
                self.send_json({"error": str(e)}, 500)
            except Exception:
                pass

    def do_POST(self):
        com_init()
        p = urllib.parse.urlparse(self.path).path
        if not self._own_page():
            self.close_connection = True
            return self.send_error(403)
        try:
            body = self.read_json()
            if p == "/api/connect":
                devs = dict(net_devices() if netphone.is_net(body["pnp"]) else wpd.list_devices())
                connect(body["pnp"], devs.get(body["pnp"], ""))
                return self.send_json({"ok": True})
            if p == "/api/phones/pair":
                f = finder.get(body["id"]) if body.get("id") else finder.ask_host(body.get("host") or "")
                if not f:
                    raise netphone.PhoneError("Телефон больше не отвечает")
                code = "".join(ch for ch in str(body.get("code") or "") if ch.isdigit())
                access = netphone.pair(f, code, socket.gethostname())
                phones.data[f["id"]] = {"name": f["name"], **access, "host": f["host"]}
                phones.save()
                if T.st.get("state") == "running":
                    return self.send_json({"ok": True, "later": True})  # do not break the copying
                connect(netphone.PREFIX + f["id"], "📶 " + f["name"])
                return self.send_json({"ok": True})
            if p == "/api/folder":
                path = body.get("path")
                if not path:
                    path = pick_folder((known_folders() or [""])[0], "Папка с фото и видео")
                    if not path:
                        return self.send_json({"ok": False})  # dialog cancelled
                if not os.path.isdir(path):
                    return self.send_json({"error": "Папка не найдена: " + path}, 400)
                open_folder(path)
                return self.send_json({"ok": True, "path": path})
            if p == "/api/rescan":
                if S.device is None and S.local is None:
                    return self.send_json({"error": "Телефон не подключён"}, 400)
                if D.st["state"] == "running":
                    return self.send_json({"error": "Дождитесь конца удаления"}, 400)
                with S.lock:
                    S.items = []
                    S.scan_gen += 1
                start_scan()
                return self.send_json({"ok": True})
            if p == "/api/settings":
                for k in ("dest", "layout", "thumb", "theme", "check_updates"):
                    if k in body:
                        settings.data[k] = body[k]
                settings.save()
                for it in S.items:
                    it["copied"] = copied_path(it) is not None
                return self.send_json(settings.data)
            if p == "/api/pickfolder":
                path = pick_folder(settings.data.get("dest"))
                if path:
                    settings.data["dest"] = path
                    settings.save()
                    for it in S.items:
                        it["copied"] = copied_path(it) is not None
                return self.send_json({"dest": settings.data.get("dest", "")})
            if p == "/api/transfer":
                if S.local:
                    return self.send_json({"error": "Эти файлы уже на ПК. Для переноса выберите телефон."}, 400)
                dest = body.get("dest") or settings.data.get("dest")
                if not dest:
                    return self.send_json({"error": "Сначала выберите папку назначения"}, 400)
                raw = body.get("ids") or []
                ids = [i for i in raw if type(i) is int and 0 <= i < len(S.items) and not hidden(S.items[i])]
                msg = bad_ids_error(len(raw), len(ids))
                if msg:
                    return self.send_json({"error": msg}, 400)
                start_transfer(ids, dest, body.get("layout") or settings.data.get("layout", "month"))
                return self.send_json({"ok": True})
            if p == "/api/delete":
                raw = body.get("ids") or []
                ids = sorted({i for i in raw if type(i) is int and 0 <= i < len(S.items)})
                msg = bad_ids_error(len(raw), len(ids))
                if msg or body.get("mode") not in ("trash", "forever", "restore"):
                    return self.send_json({"error": msg or "Неизвестное действие"}, 400)
                try:
                    start_delete(ids, body.get("gen"), body["mode"])
                except RuntimeError as e:
                    return self.send_json({"error": str(e)}, 409)
                return self.send_json({"ok": True})
            if p == "/api/delete/check":
                # checked on the disk right now: the "copied" marks are as old as the scan
                its = [S.items[i] for i in body.get("ids") or [] if type(i) is int and 0 <= i < len(S.items)]
                return self.send_json({"not_on_pc": sum(not has_full_copy(it) for it in its)})
            if p == "/api/delete/cancel":
                D.cancel = True
                return self.send_json({"ok": True})
            if p == "/api/update/install":
                try:
                    U.install()
                except RuntimeError as e:
                    return self.send_json({"error": str(e)}, 400)
                return self.send_json({"ok": True})
            if p == "/api/update/cancel":
                U.cancel()
                return self.send_json({"ok": True})
            if p == "/api/transfer/cancel":
                T.cancel = True
                return self.send_json({"ok": True})
            if p == "/api/open" and body.get("recycle_bin"):
                subprocess.Popen(["explorer", "shell:RecycleBinFolder"])
                return self.send_json({"ok": True})
            if p == "/api/open":
                target = body.get("path") or settings.data.get("dest")
                if body.get("i") is not None:
                    cp = copied_path(S.items[int(body["i"])])
                    if cp:
                        subprocess.Popen(["explorer", "/select,", cp])
                        return self.send_json({"ok": True})
                if target and os.path.isdir(target):
                    os.startfile(target)
                return self.send_json({"ok": True})
            if p == "/api/wifi/start":
                return self.send_json(wifi_start())
            if p == "/api/wifi/stop":
                return self.send_json(wifi_stop())
            return self.send_error(404)
        except netphone.PhoneError as e:
            self.send_json({"error": str(e)}, 502)
        except Exception as e:
            traceback.print_exc()
            self.send_json({"error": str(e)}, 500)


class WifiHandler(Base):
    """Served on the LAN. Only paths under /w/<token>/ work."""

    def _ok(self):
        parts = urllib.parse.urlparse(self.path).path.strip("/").split("/")
        token = W.token
        ok = len(parts) >= 2 and parts[0] == "w" and token and secrets.compare_digest(parts[1].encode(), token.encode())
        if ok:
            W.last_use = time.time()
        return ok, parts

    def do_GET(self):
        ok, parts = self._ok()
        if not ok:
            return self.send_error(404)
        q = urllib.parse.parse_qs(urllib.parse.urlparse(self.path).query)
        if len(parts) == 2:
            with open(os.path.join(STATIC, "wifi.html"), "rb") as f:
                return self.send_bytes(f.read(), "text/html; charset=utf-8", cache=False)
        if parts[2] == "PhoneGallery.apk":
            return self.send_file(os.path.join(STATIC, "PhoneGallery.apk"), "application/vnd.android.package-archive")
        if not settings.data.get("dest"):
            return self.send_json({"error": "Сначала выберите на компьютере, куда сохранять"}, 400)
        if parts[2] == "check":
            name = os.path.basename(q.get("name", [""])[0])
            size = int(q.get("size", ["0"])[0])
            err = wifi_refuse(name, size, settings.data["dest"])
            if err:
                return self.send_json({"error": err}, 400)
            it = self._mk_item(name, size, q.get("lm", [""])[0])
            target = os.path.join(settings.data["dest"], media.dest_rel_path(it, settings.data.get("layout", "month")))
            exists = os.path.exists(target) and os.path.getsize(target) == size
            return self.send_json({"exists": exists})
        return self.send_error(404)

    @staticmethod
    def _mk_item(name, size, lm):
        """Date from the name, else the phone's lastModified (ms), else now. A missing or zero lm must not
        put the file into 1970\\1970-01."""
        dt = media.date_from_name(name)
        if not dt:
            try:
                ms = int(lm)
                if ms <= 0:
                    raise ValueError(lm)
                dt = datetime.datetime.fromtimestamp(ms / 1000)
            except (ValueError, OSError, OverflowError):
                dt = datetime.datetime.now()
        return {"name": name, "size": size, "date": dt.replace(microsecond=0).isoformat(), "path": "WiFi",
                "kind": media.kind_of(name) or "image"}

    def do_POST(self):
        ok, parts = self._ok()
        if not ok or len(parts) < 3 or parts[2] != "upload" or not settings.data.get("dest"):
            self.close_connection = True  # the body is not read
            return self.send_error(404)
        q = urllib.parse.parse_qs(urllib.parse.urlparse(self.path).query)
        name = os.path.basename(q.get("name", ["file"])[0]).strip() or "file"
        name = "".join(ch for ch in name if ch not in '<>:"/\\|?*')
        size = int(self.headers.get("Content-Length") or 0)
        err = wifi_refuse(name, size, settings.data["dest"])
        if err:
            self.close_connection = True
            return self.send_json({"ok": False, "error": err}, 400)
        it = self._mk_item(name, size, q.get("lm", [""])[0])
        dest = settings.data["dest"]
        target = os.path.join(dest, media.dest_rel_path(it, settings.data.get("layout", "month")))
        os.makedirs(os.path.dirname(target), exist_ok=True)
        if os.path.exists(target) and os.path.getsize(target) == size:
            # drain body
            left = size
            while left > 0:
                ch = self.rfile.read(min(1 << 20, left))
                if not ch:
                    break
                left -= len(ch)
            return self.send_json({"ok": True, "skipped": True})
        target = unique_target(target)
        key = secrets.token_hex(4)
        W.active[key] = {"name": name, "size": size, "done": 0}
        part = target + ".part"
        got = 0
        try:
            with open(part, "wb") as f:
                left = size
                while left > 0:
                    ch = self.rfile.read(min(1 << 20, left))
                    if not ch:
                        break
                    f.write(ch)
                    got += len(ch)
                    left -= len(ch)
                    W.active[key]["done"] = got
            if got != size:
                raise IOError("соединение прервалось")
            os.replace(part, target)
            ts = datetime.datetime.fromisoformat(it["date"]).timestamp()
            os.utime(target, (ts, ts))
            W.received.append({"name": name, "size": size, "kind": it["kind"], "path": target, "t": time.time()})
            self.send_json({"ok": True})
        except Exception as e:
            try:
                os.remove(part)
            except OSError:
                pass
            self.send_json({"ok": False, "error": str(e)}, 500)
        finally:
            W.active.pop(key, None)
            W.last_use = time.time()

    log_message = Base.log_message


def open_ui(url):
    edge = None
    for base in (os.environ.get("ProgramFiles(x86)"), os.environ.get("ProgramFiles"), os.environ.get("LOCALAPPDATA")):
        if base:
            c = os.path.join(base, "Microsoft", "Edge", "Application", "msedge.exe")
            if os.path.exists(c):
                edge = c
                break
    if edge:
        prof = os.path.join(DATA_DIR, "edge-profile")
        subprocess.Popen([edge, f"--app={url}", f"--user-data-dir={prof}", "--window-size=1400,900",
                          "--no-first-run", "--no-default-browser-check"])
    else:
        import webbrowser
        webbrowser.open(url)


def is_phone(pnp):
    """A phone on the cable. Memory sticks and card reader slots are listed by WPD too, as
    \\\\?\\swd#wpdbusenum#_??_usbstor#..., even when the slot is empty. A paired phone on Wi-Fi counts too."""
    return pnp.lower().startswith("\\\\?\\usb#") or netphone.is_net(pnp)


def watch_pick(devs, cur, gone):
    """What the device watcher should connect to: (pnp, name) or None, and the new `gone` flag.
    `cur` is the connected device's PnP id, `gone` whether it has been missing since the last connect."""
    usb = next(((p, n) for p, n in devs if is_phone(p)), None)
    if cur is None:
        return usb, gone
    d = next(((p, n) for p, n in devs if p == cur), None)
    if d:
        # unplugged and plugged back in: the old WPD handle is dead, open it again
        return (d if gone else None), gone
    return usb, True  # another phone plugged in instead


def device_watch():
    """Connect a phone plugged in after start (not only at start) and reopen one that was replugged."""
    com_init()
    gone, failed = False, (None, 0.0)
    first = True
    while True:
        try:
            devs = all_devices()  # the cable goes first: it is faster
        except Exception:
            # no phone support on this PC: Wi-Fi still works
            devs = net_devices() if S.device is None or netphone.is_net(S.device.pnp_id) else None
        if S.local and not S.local_auto:
            devs, gone = None, False  # the user is looking at a folder: don't switch away from it
        if devs is not None:
            cur = S.device.pnp_id if S.device else None
            pick = None
            if not busy():
                pick, gone = watch_pick(devs, cur, gone)
            # a phone that refused to open (locked, still asking about USB mode) is retried every 15 s
            if pick and not (failed[0] == pick[0] and time.time() - failed[1] < 15):
                try:
                    connect(*pick)
                    log("connected", pick[1])
                    gone, failed = False, (None, 0.0)
                except Exception as e:
                    log("connect failed", pick[1], e)
                    failed = (pick[0], time.time())
        if first and S.device is None and S.local is None and known_folders():
            # started without a phone: show the photos that are already on the PC
            try:
                open_folder(known_folders()[0], auto=True)
            except RuntimeError as e:
                log("cannot open folder", e)
        first = False
        time.sleep(3)


def phone_finder():
    while True:
        try:
            finder.ask([p.get("host") for p in list(phones.data.values()) if p.get("host")])
        except Exception as e:
            log("phone search failed", e)
        time.sleep(2)


def watchdog(srv):
    """Exit when the UI window has been closed for a while and nothing is running."""
    while True:
        time.sleep(10)
        if busy() or W.server is not None:
            LAST_UI[0] = time.time()
        elif time.time() - LAST_UI[0] > 60:
            log("UI closed, exiting")
            os._exit(0)


def wait_for_port():
    """Started by an update: the previous version is still closing and holds the port."""
    for _ in range(100):
        try:
            socket.create_connection(("127.0.0.1", PORT), timeout=0.3).close()
        except OSError:
            return
        time.sleep(0.2)


# a restart would break off a transfer, a deletion or a file coming over Wi-Fi
U = updater.Updater(VERSION, lambda: settings.data.get("check_updates", True) is not False,
                    lambda: busy() or bool(W.active), log)


def main():
    com_init()
    url = f"http://127.0.0.1:{PORT}/"
    if "--updated" in sys.argv:
        wait_for_port()
    try:
        srv = ThreadingHTTPServer(("127.0.0.1", PORT), Handler)
    except OSError:
        open_ui(url)  # already running: just show the window
        return
    srv.daemon_threads = True
    log("PhoneGallery on", url, "ffmpeg:", FFMPEG or "not found")
    threading.Thread(target=phone_finder, daemon=True).start()
    threading.Thread(target=device_watch, daemon=True).start()
    U.start()
    if "--no-browser" not in sys.argv:
        if "--updated" not in sys.argv:
            open_ui(url)  # after an update the window is open already and reloads itself
        threading.Thread(target=watchdog, args=(srv,), daemon=True).start()
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
