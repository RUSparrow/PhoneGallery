"""A phone reached over Wi-Fi through the PhoneGallery app on it (see android/).

NetPhone has the same reading methods as wpd.Device, so the rest of the program does not care
how the phone is connected. Its "pnp id" is "wifi:<id of the app on that phone>".

Everything goes over TLS. Anybody in the network can claim to be the phone, so a paired phone is known by the
fingerprint of its certificate: it is checked before the key or anything else is sent. How the fingerprint is
learned with the code from the phone's screen is described in android/src/app/phonegallery/phone/Server.java.
"""
import hashlib
import hmac
import http.client
import json
import secrets
import socket
import ssl
import threading
import time
import urllib.parse

PREFIX = "wifi:"
PORT = 8767
ASK = b"PHONEGALLERY?"
CODE_BITS = 20
FRESH = 12  # a phone that has not answered for this many seconds is considered gone


def is_net(pnp):
    return pnp.startswith(PREFIX)


class PhoneError(Exception):
    pass


class Unpaired(PhoneError):
    """The phone no longer accepts our key."""


OLD_APP = ("На телефоне старая версия приложения PhoneGallery. Наведите камеру телефона на QR-код в окне «Wi-Fi» "
           "и установите новую.")
NOT_THE_PHONE = "По адресу телефона отвечает другое устройство. Если вы переустановили приложение, подключите телефон заново."


def _tls():
    c = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    c.minimum_version = ssl.TLSVersion.TLSv1_3
    c.check_hostname = False
    c.verify_mode = ssl.CERT_NONE  # the certificate is self-signed: its fingerprint is compared instead
    return c


TLS = _tls()


def _fingerprint(sock):
    return hashlib.sha256(sock.getpeercert(binary_form=True)).hexdigest()


class _Connection(http.client.HTTPSConnection):
    """`fp`: fingerprint of the only certificate to talk to, None for any (nothing secret may be sent then)."""

    def __init__(self, host, port, fp, timeout):
        super().__init__(host, port, timeout=timeout, context=TLS)
        self.fp = fp

    def connect(self):
        super().connect()
        if self.fp is not None and not hmac.compare_digest(_fingerprint(self.sock), self.fp):
            self.close()
            raise PhoneError(NOT_THE_PHONE)


def _request(host, port, method, path, query=None, access=None, headers=None, timeout=15):
    """Open response of the phone; the caller must close resp.conn. `access`: {"key", "fp"} from pairing."""
    url = path + ("?" + urllib.parse.urlencode(query) if query else "")
    h = dict(headers or {})
    if access:
        h["Authorization"] = "Bearer " + access["key"]
    conn = _Connection(host, port, access["fp"] if access else None, timeout)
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


def _json(host, port, method, path, timeout=15):
    r = _request(host, port, method, path, timeout=timeout)
    try:
        return json.loads(r.read())
    finally:
        r.conn.close()


# ---------------------------------------------------------------- who is on the network
class Finder:
    """Phones that answered lately: {id: {"id", "name", "host", "port", "tls", "seen"}}."""

    def __init__(self):
        self.lock = threading.Lock()
        self.phones = {}

    def add(self, host, info):
        if info.get("app") != "PhoneGallery" or not info.get("id"):
            return None
        p = {"id": str(info["id"]), "name": str(info.get("name") or "Телефон"), "host": host,
             "port": int(info.get("port") or PORT), "tls": info.get("tls") is True, "seen": time.time()}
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


def _proof(nonce, who, i, bit, fp):
    return hmac.new(nonce.encode(), f"{who}:{i}:{bit}:{fp}".encode(), hashlib.sha256).hexdigest()


_spent = set()  # codes that must not be used again: a part of them may be known to somebody else


def pair(phone, code, pc):
    """Prove to the phone that we know the code on its screen, and let the phone prove the same.
    Returns {"key", "fp"}. The code itself is never sent."""
    if not phone["tls"]:
        raise PhoneError(OLD_APP)
    if len(code) != 6 or not (code.isascii() and code.isdigit()):
        raise PhoneError("Введите 6 цифр с экрана телефона.")
    if code in _spent:
        raise PhoneError("Этот код уже использован. Введите новый с экрана телефона. "
                         "Если он не изменился, выключите и снова включите доступ в приложении.")
    try:
        with socket.create_connection((phone["host"], phone["port"]), timeout=15) as raw, TLS.wrap_socket(raw) as s:
            return _pair(s, int(code), code, pc)
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as e:
        raise PhoneError("нет связи с телефоном по Wi-Fi") from e


def _pair(s, bits, code, pc):
    fp = _fingerprint(s)
    f = s.makefile("rb")

    def send(line):
        s.sendall((line + "\n").encode())

    def receive():
        line = f.readline(16384).decode().strip()
        if line.startswith("{"):
            d = json.loads(line)
            if d.get("error"):
                raise PhoneError(str(d["error"]))
        elif not line:
            raise ConnectionError("cut off")
        return line

    s.sendall(f"POST /pair?{urllib.parse.urlencode({'pc': pc})} HTTP/1.1\r\nConnection: close\r\n\r\n".encode())
    status = f.readline(16384).split()
    while f.readline(16384).strip():
        pass
    if status[1:2] != [b"200"]:
        receive()
        raise ConnectionError("not a phone")
    for i in range(CODE_BITS):
        bit = bits >> i & 1
        nonce = secrets.token_hex(32)
        send(_proof(nonce, "pc", i, bit, fp))
        theirs = receive()
        _spent.add(code)
        send(nonce)
        if not hmac.compare_digest(_proof(receive(), "phone", i, bit, fp).encode(), theirs.encode()):
            raise PhoneError("Отвечает не ваш телефон: он не знает код с экрана. Подключение отменено. "
                             "Проверьте, что вы в своей сети Wi-Fi, затем выключите и снова включите доступ в приложении.")
    return {"key": str(json.loads(receive())["key"]), "fp": fp}


# ---------------------------------------------------------------- a connected phone
class NetPhone:
    def __init__(self, finder, pid, access):
        self.finder = finder
        self.pid = pid
        self.access = access  # {"key", "fp"}
        self.pnp_id = PREFIX + pid
        self.closed = False
        self._call("GET", "/check").conn.close()  # is the phone there and the key still good?

    def close(self):
        self.closed = True

    def _call(self, method, path, query=None, headers=None):
        p = self.finder.get(self.pid)  # the address may change while connected
        if not p or self.closed:
            raise PhoneError("нет связи с телефоном по Wi-Fi")
        return _request(p["host"], p["port"], method, path, query, self.access, headers)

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
