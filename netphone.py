"""A phone reached over Wi-Fi through the PhoneGallery app on it (see android/).

NetPhone has the same reading methods as wpd.Device, so the rest of the program does not care
how the phone is connected. Its "pnp id" is "wifi:<id of the app on that phone>".
"""
import http.client
import json
import socket
import threading
import time
import urllib.parse

PREFIX = "wifi:"
PORT = 8767
ASK = b"PHONEGALLERY?"
FRESH = 12  # a phone that has not answered for this many seconds is considered gone


def is_net(pnp):
    return pnp.startswith(PREFIX)


class PhoneError(Exception):
    pass


class Unpaired(PhoneError):
    """The phone no longer accepts our key."""


def _request(host, port, method, path, query=None, key=None, headers=None, timeout=15):
    """Open response of the phone; the caller must close resp.conn."""
    url = path + ("?" + urllib.parse.urlencode(query) if query else "")
    h = dict(headers or {})
    if key:
        h["Authorization"] = "Bearer " + key
    conn = http.client.HTTPConnection(host, port, timeout=timeout)
    try:
        conn.request(method, url, headers=h)
        resp = conn.getresponse()
        if resp.status >= 400 and resp.status != 416:  # 416: a range past the end, for the browser to know
            try:
                msg = json.loads(resp.read()).get("error")
            except Exception:
                msg = None
            if resp.status == 401:
                raise Unpaired("Телефон отвязал этот компьютер. Подключитесь снова: кнопка «Wi-Fi» и код с телефона.")
            raise PhoneError(msg or f"телефон ответил ошибкой {resp.status}")
    except PhoneError:
        conn.close()
        raise
    except (OSError, http.client.HTTPException) as e:
        conn.close()
        raise PhoneError("нет связи с телефоном по Wi-Fi") from e
    resp.conn = conn
    return resp


def _json(host, port, method, path, query=None, key=None, timeout=15):
    r = _request(host, port, method, path, query, key, timeout=timeout)
    try:
        return json.loads(r.read())
    finally:
        r.conn.close()


# ---------------------------------------------------------------- who is on the network
class Finder:
    """Phones that answered lately: {id: {"id", "name", "host", "port", "seen"}}."""

    def __init__(self):
        self.lock = threading.Lock()
        self.phones = {}

    def add(self, host, info):
        if info.get("app") != "PhoneGallery" or not info.get("id"):
            return None
        p = {"id": str(info["id"]), "name": str(info.get("name") or "Телефон"), "host": host,
             "port": int(info.get("port") or PORT), "seen": time.time()}
        with self.lock:
            self.phones[p["id"]] = p
        return p

    def ask(self, known_hosts=(), wait=1.0):
        """Broadcast from every address of this PC (Windows sends 255.255.255.255 to one network only) and
        also ask the last known addresses directly: some routers do not pass broadcasts between Wi-Fi clients."""
        try:
            own = {a[4][0] for a in socket.getaddrinfo(socket.gethostname(), None, socket.AF_INET)}
        except OSError:
            own = set()
        socks = []
        for ip in own | {""}:
            s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            try:
                s.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
                s.bind((ip, 0))
                s.setblocking(False)
                for host in ["255.255.255.255", *(known_hosts if not ip else ())]:
                    try:
                        s.sendto(ASK, (host, PORT))
                    except OSError:
                        pass
                socks.append(s)
            except OSError:
                s.close()
        end = time.time() + wait
        while time.time() < end:
            for s in socks:
                try:
                    data, addr = s.recvfrom(2048)
                    self.add(addr[0], json.loads(data))
                except (OSError, ValueError, AttributeError, TypeError):
                    pass  # nothing yet, or somebody else's packet
            time.sleep(0.05)
        for s in socks:
            s.close()

    def ask_host(self, host):
        """A phone whose address was typed in by hand."""
        host = host.strip()
        try:
            info = _json(host, PORT, "GET", "/hello", timeout=5)
            p = self.add(host, info) if isinstance(info, dict) else None
        except (PhoneError, ValueError):
            p = None
        if not p:
            raise PhoneError("По этому адресу телефон не отвечает. Проверьте, что доступ в приложении включён.")
        return p

    def fresh(self):
        with self.lock:
            return [dict(p) for p in self.phones.values() if time.time() - p["seen"] < FRESH]

    def get(self, pid):
        with self.lock:
            p = self.phones.get(pid)
            return dict(p) if p else None


def pair(phone, code, pc):
    """Exchange the code on the phone's screen for a permanent key."""
    return _json(phone["host"], phone["port"], "POST", "/pair", {"code": code, "pc": pc})["key"]


# ---------------------------------------------------------------- a connected phone
class NetPhone:
    def __init__(self, finder, pid, key):
        self.finder = finder
        self.pid = pid
        self.key = key
        self.pnp_id = PREFIX + pid
        self.closed = False
        self._call("GET", "/check").conn.close()  # is the phone there and the key still good?

    def close(self):
        self.closed = True

    def _call(self, method, path, query=None, headers=None):
        p = self.finder.get(self.pid)  # the address may change while connected
        if not p or self.closed:
            raise PhoneError("нет связи с телефоном по Wi-Fi")
        return _request(p["host"], p["port"], method, path, query, self.key, headers)

    def files(self):
        """("dir", path) while the phone walks its folders, ("file", id, size, mtime in ms) for each photo and video,
        the ones in the Android trash too."""
        r = self._call("GET", "/list", {"trashed": 1})
        try:
            for line in r:
                d = json.loads(line)
                if d.get("end"):
                    return
                if "dir" in d:
                    yield "dir", d["dir"]
                else:
                    yield "file", d["id"], d["s"], d["m"]
        except (OSError, http.client.HTTPException, ValueError) as e:
            raise PhoneError("связь с телефоном прервалась") from e
        finally:
            r.conn.close()
        raise PhoneError("связь с телефоном прервалась")  # no {"end"}

    def open_range(self, oid, rng=None):
        """The phone's HTTP response with the file or a part of it; close resp.conn afterwards."""
        return self._call("GET", "/file", {"id": oid}, {"Range": rng} if rng else None)

    def change(self, oid, size, mode):
        """mode: trash, restore or forever. Returns the new id, None when the file is gone for good."""
        r = self._call("POST", "/change", {"id": oid, "size": size, "mode": mode})
        try:
            return json.loads(r.read())["id"]
        except (OSError, http.client.HTTPException, ValueError, KeyError) as e:
            raise PhoneError("связь с телефоном прервалась, обновите список") from e
        finally:
            r.conn.close()

    def read_chunks(self, obj_id, thumb=False, chunk=None):
        r = self._call("GET", "/thumb" if thumb else "/file", {"id": obj_id})
        try:
            while True:
                b = r.read(chunk or 1 << 20)
                if not b:
                    if r.length:  # http.client does not complain about a cut-off body here
                        raise PhoneError("связь с телефоном прервалась")
                    return
                yield b
        except (OSError, http.client.HTTPException) as e:
            raise PhoneError("связь с телефоном прервалась") from e
        finally:
            r.conn.close()

    def read_all(self, obj_id, thumb=False):
        return b"".join(self.read_chunks(obj_id, thumb))
