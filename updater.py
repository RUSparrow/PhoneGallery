"""Quiet updates, like in Vorobix: a badge in the window when a newer version is out. Nothing is forced.

The program looks at the latest GitHub release a few seconds after start and then every few hours. "Update" downloads
the new exe next to the running one, checks its size and SHA-256, swaps the files and starts the new version.
A running exe can't be overwritten on Windows, but it can be renamed: it becomes "<name>.old" and the new version
deletes it. The Rust build does the same in rust/src/update.rs.

PHONEGALLERY_UPDATE_URL=<url of a JSON like GitHub's releases/latest> overrides the source (for testing).
"""
import hashlib
import json
import os
import re
import subprocess
import sys
import threading
import time
import urllib.parse
import urllib.request

REPO = "RUSparrow/PhoneGallery"
ASSET = "PhoneGallery.exe"
FIRST_CHECK = 8
RECHECK = 6 * 3600
MAX_SIZE = 200 << 20


NO_ACCESS = "В папку с программой нельзя записать. Перенесите exe в другую папку, например на рабочий стол."


class Cancelled(Exception):
    pass


class Updater:
    def __init__(self, version, enabled, busy, log):
        self.version, self.enabled, self.busy, self.log = version, enabled, busy, log
        self.api = os.environ.get("PHONEGALLERY_UPDATE_URL") or f"https://api.github.com/repos/{REPO}/releases/latest"
        self.lock = threading.Lock()
        self.cancelled = False
        self.asset = None
        # state: idle | available | downloading | restarting
        self.st = {"state": "idle", "version": "", "notes": "", "page": "", "done": 0, "total": 0, "error": None}

    def public(self):
        return {**self.st, "local": self.version, "can_install": bool(getattr(sys, "frozen", False) and self.asset)}

    def start(self):
        threading.Thread(target=self._loop, daemon=True).start()

    def _loop(self):
        remove_old()
        time.sleep(FIRST_CHECK)
        while True:
            if self.enabled():
                self.check()
            time.sleep(RECHECK)

    def check(self):
        if self.st["state"] in ("downloading", "restarting"):
            return
        try:
            with _open(self.api, self.version) as r:
                rel = json.loads(r.read(4 << 20))
            info = newer_release(rel, self.version)
        except Exception as e:  # offline or rate-limited: quietly try again later
            self.log("update check:", e)
            return
        with self.lock:
            if info and self.st["state"] in ("idle", "available"):
                self.asset = info.pop("asset")
                self.st.update(info, state="available", error=None)

    def install(self):
        with self.lock:
            if self.st["state"] != "available" or not self.public()["can_install"]:
                raise RuntimeError("Обновление сейчас недоступно")
            self._check_busy()
            self.cancelled = False
            self.st.update(state="downloading", done=0, total=self.asset["size"], error=None)
        threading.Thread(target=self._install, daemon=True).start()

    def cancel(self):
        self.cancelled = True

    def _check_busy(self):
        if self.busy():
            raise RuntimeError("Идёт перенос или удаление. Обновите, когда они закончатся.")

    def _install(self):
        exe = sys.executable
        new = exe + ".new"
        try:
            self._download(new)
            self._check_busy()
            self.st["state"] = "restarting"
            swap_and_start(exe, new)
        except Exception as e:
            try:
                os.remove(new)
            except OSError:
                pass
            if not isinstance(e, Cancelled):
                self.log("update failed:", e)
            text = NO_ACCESS if isinstance(e, PermissionError) else str(e)
            self.st.update(state="available", error=None if isinstance(e, Cancelled) else text)
            return
        time.sleep(1)  # let the window read the "restarting" state
        self.log("updated, restarting")
        os._exit(0)

    def _download(self, path):
        sha = hashlib.sha256()
        with _open(self.asset["url"], self.version) as r, open(path, "wb") as f:
            while chunk := r.read(1 << 16):
                if self.cancelled:
                    raise Cancelled()
                f.write(chunk)
                sha.update(chunk)
                self.st["done"] += len(chunk)
                if self.st["done"] > self.asset["size"]:
                    break
        if self.st["done"] != self.asset["size"]:
            raise RuntimeError("Файл скачался не полностью")
        if sha.hexdigest() != self.asset["sha256"]:
            raise RuntimeError("Контрольная сумма файла не совпала")


def _allowed(url):
    u = urllib.parse.urlparse(url)
    return u.scheme == "https" or (u.scheme == "http" and u.hostname == "127.0.0.1")


def _open(url, version):
    if not _allowed(url):
        raise RuntimeError("Небезопасный адрес обновления")
    r = urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": f"PhoneGallery/{version}"}), timeout=30)
    if not _allowed(r.geturl()):
        r.close()
        raise RuntimeError("Небезопасный адрес обновления")
    return r


def parse_version(text):
    """'v1.4.0' -> [1, 4, 0], [] when it is not a version."""
    m = re.match(r"v?(\d{1,6}(?:\.\d{1,6})*)$", (text or "").strip())
    return [int(x) for x in m.group(1).split(".")] if m else []


def is_newer(remote, local):
    r, l = parse_version(remote), parse_version(local)
    n = max(len(r), len(l))
    return bool(r) and r + [0] * (n - len(r)) > l + [0] * (n - len(l))


def short_notes(body, limit=5):
    """The first lines of the release notes as plain text."""
    out = []
    for line in (body or "").splitlines():
        s = line.strip()
        if not s or s.startswith(("#", "---", "|", "```")):
            continue
        s = re.sub(r"\[([^\]]+)\]\([^)]*\)", r"\1", s)
        out.append(re.sub(r"[*_`]", "", s).lstrip("-• ").strip())
    return "\n".join(out[:limit])


def newer_release(rel, local):
    tag = rel.get("tag_name") or ""
    if rel.get("draft") or rel.get("prerelease") or not is_newer(tag, local):
        return None
    asset = None
    for a in rel.get("assets") or []:
        digest = a.get("digest") or ""
        # without a checksum the file is not installed, only the page is offered
        if a.get("name") == ASSET and digest.startswith("sha256:") and 0 < a.get("size", 0) <= MAX_SIZE:
            asset = {"url": a["browser_download_url"], "size": a["size"], "sha256": digest[7:].lower()}
    return {"version": tag.lstrip("v"), "notes": short_notes(rel.get("body")), "page": rel.get("html_url") or "", "asset": asset}


def swap_and_start(exe, new):
    old = exe + ".old"
    if os.path.exists(old):
        os.remove(old)
    os.rename(exe, old)
    try:
        os.rename(new, exe)
        # PyInstaller: without this the new exe would take itself for a child of the old one
        env = {k: v for k, v in os.environ.items() if not k.startswith("_PYI") and k != "_MEIPASS2"}
        env["PYINSTALLER_RESET_ENVIRONMENT"] = "1"
        args = [a for a in sys.argv[1:] if a != "--updated"]
        subprocess.Popen([exe, *args, "--updated"], env=env, cwd=os.path.dirname(exe), close_fds=True)
    except OSError:
        if os.path.exists(exe):
            os.replace(exe, new)
        os.rename(old, exe)
        raise


def remove_old():
    """Delete the previous version left by an update. It may still be closing."""
    if not getattr(sys, "frozen", False):
        return
    old = sys.executable + ".old"
    for _ in range(15):
        try:
            os.remove(old)
            return
        except FileNotFoundError:
            return
        except OSError:
            time.sleep(2)
