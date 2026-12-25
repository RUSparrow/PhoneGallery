//! A phone reached over Wi-Fi through the PhoneGallery app on it (see ../../android and netphone.py).
//! Its "pnp id" is "wifi:<id of the app on that phone>".

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

pub const PREFIX: &str = "wifi:";
const PORT: u16 = 8767;
const ASK: &[u8] = b"PHONEGALLERY?";
/// A phone that has not answered for this long is considered gone.
const FRESH: Duration = Duration::from_secs(12);
const TIMEOUT: Duration = Duration::from_secs(15);

const NO_LINK: &str = "нет связи с телефоном по Wi-Fi";
const CUT: &str = "связь с телефоном прервалась";
/// The phone no longer accepts our key.
pub const UNPAIRED: &str = "Телефон отвязал этот компьютер. Подключитесь снова: кнопка «Wi-Fi» и код с телефона.";

type Res<T> = Result<T, String>;

pub fn is_net(pnp: &str) -> bool {
    pnp.starts_with(PREFIX)
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

/// Body of the phone's answer. Reading past a cut-off connection is an error, not a silent end.
pub struct Body {
    rd: BufReader<TcpStream>,
    left: Option<u64>,
    buf: Vec<u8>,
}

impl Read for Body {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() || self.left == Some(0) {
            return Ok(0);
        }
        let max = self.left.map_or(out.len(), |l| (out.len() as u64).min(l) as usize);
        let n = self.rd.read(&mut out[..max])?;
        if let Some(l) = &mut self.left {
            if n == 0 {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, CUT));
            }
            *l -= n as u64;
        }
        Ok(n)
    }
}

impl Body {
    /// Next chunk; empty slice at the end.
    pub fn next_chunk(&mut self) -> Res<&[u8]> {
        let mut buf = std::mem::take(&mut self.buf);
        buf.resize(1 << 18, 0);
        let n = self.read(&mut buf).map_err(|_| CUT.to_string())?;
        self.buf = buf;
        Ok(&self.buf[..n])
    }

    fn json(mut self) -> Res<Value> {
        let mut v = vec![];
        self.read_to_end(&mut v).map_err(|_| CUT.to_string())?;
        serde_json::from_slice(&v).map_err(|_| "телефон ответил непонятно".into())
    }
}

pub struct Answer {
    pub code: u16,
    pub headers: HashMap<String, String>,
    pub body: Body,
}

fn request(addr: SocketAddr, method: &str, path: &str, q: &[(&str, &str)], key: Option<&str>, range: Option<&str>, connect: Duration) -> Res<Answer> {
    let mut url = path.to_string();
    for (i, (k, v)) in q.iter().enumerate() {
        url += &format!("{}{k}={}", if i == 0 { '?' } else { '&' }, encode(v));
    }
    let mut req = format!("{method} {url} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: 0\r\n");
    if let Some(k) = key {
        req += &format!("Authorization: Bearer {k}\r\n");
    }
    if let Some(r) = range.filter(|r| !r.contains(['\r', '\n'])) {
        req += &format!("Range: {r}\r\n");
    }
    req += "\r\n";
    let io = || -> std::io::Result<Answer> {
        let mut s = TcpStream::connect_timeout(&addr, connect)?;
        s.set_read_timeout(Some(TIMEOUT))?;
        s.set_write_timeout(Some(TIMEOUT))?;
        s.set_nodelay(true)?;
        s.write_all(req.as_bytes())?;
        let mut rd = BufReader::with_capacity(1 << 18, s);
        let mut line = String::new();
        rd.read_line(&mut line)?;
        let bad = || std::io::Error::new(std::io::ErrorKind::InvalidData, "not HTTP");
        let code = line.split(' ').nth(1).and_then(|c| c.trim().parse().ok()).ok_or_else(bad)?;
        let mut headers = HashMap::new();
        loop {
            line.clear();
            if rd.read_line(&mut line)? == 0 {
                return Err(bad());
            }
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            if let Some((k, v)) = l.split_once(':') {
                headers.insert(k.to_lowercase(), v.trim().to_string());
            }
        }
        let left = if code == 204 { Some(0) } else { headers.get("content-length").and_then(|v| v.parse().ok()) };
        Ok(Answer { code, headers, body: Body { rd, left, buf: vec![] } })
    };
    let a = io().map_err(|_| NO_LINK.to_string())?;
    if a.code == 401 {
        return Err(UNPAIRED.into());
    }
    if a.code >= 400 && a.code != 416 { // 416: a range past the end, for the browser to know
        let code = a.code;
        let msg = a.body.json().ok().and_then(|v| v["error"].as_str().map(String::from));
        return Err(msg.unwrap_or_else(|| format!("телефон ответил ошибкой {code}")));
    }
    Ok(a)
}

// ---------------------------------------------------------------- who is on the network
#[derive(Clone)]
pub struct Found {
    pub id: String,
    pub name: String,
    pub addr: SocketAddr,
    seen: Instant,
}

fn found() -> &'static Mutex<HashMap<String, Found>> {
    static F: OnceLock<Mutex<HashMap<String, Found>>> = OnceLock::new();
    F.get_or_init(Default::default)
}

fn add(ip: IpAddr, info: &Value) -> Option<Found> {
    let id = info["id"].as_str().filter(|i| !i.is_empty() && info["app"] == "PhoneGallery")?;
    let port = info["port"].as_u64().and_then(|p| u16::try_from(p).ok()).unwrap_or(PORT);
    let name = info["name"].as_str().filter(|n| !n.is_empty()).unwrap_or("Телефон");
    let f = Found { id: id.into(), name: name.into(), addr: SocketAddr::new(ip, port), seen: Instant::now() };
    found().lock().unwrap().insert(id.into(), f.clone());
    Some(f)
}

/// Broadcast from every address of this PC (Windows sends 255.255.255.255 to one network only) and also ask
/// the last known addresses directly: some routers do not pass broadcasts between Wi-Fi clients.
pub fn ask(pc: &str, known: &[String], wait: Duration) {
    let mut own: Vec<Ipv4Addr> = vec![Ipv4Addr::UNSPECIFIED];
    for a in (pc, 0).to_socket_addrs().into_iter().flatten() {
        if let IpAddr::V4(ip) = a.ip() {
            if !own.contains(&ip) {
                own.push(ip);
            }
        }
    }
    let mut socks = vec![];
    for ip in own {
        let Ok(s) = UdpSocket::bind((ip, 0)) else { continue };
        let _ = s.set_broadcast(true);
        let _ = s.set_nonblocking(true);
        let _ = s.send_to(ASK, (Ipv4Addr::BROADCAST, PORT));
        if ip.is_unspecified() {
            for h in known.iter().filter_map(|h| h.parse::<IpAddr>().ok()) {
                let _ = s.send_to(ASK, (h, PORT));
            }
        }
        socks.push(s);
    }
    let end = Instant::now() + wait;
    let mut buf = [0u8; 2048];
    while Instant::now() < end {
        for s in &socks {
            if let Ok((n, from)) = s.recv_from(&mut buf) {
                if let Ok(v) = serde_json::from_slice(&buf[..n]) {
                    add(from.ip(), &v);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A phone whose address was typed in by hand.
pub fn ask_host(host: &str) -> Res<Found> {
    host.trim()
        .parse::<IpAddr>()
        .ok()
        .and_then(|ip| {
            let v = request(SocketAddr::new(ip, PORT), "GET", "/hello", &[], None, None, Duration::from_secs(5)).ok()?.body.json().ok()?;
            add(ip, &v)
        })
        .ok_or_else(|| "По этому адресу телефон не отвечает. Проверьте, что доступ в приложении включён.".into())
}

pub fn fresh() -> Vec<Found> {
    let mut v: Vec<Found> = found().lock().unwrap().values().filter(|f| f.seen.elapsed() < FRESH).cloned().collect();
    v.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
    v
}

pub fn get(id: &str) -> Option<Found> {
    found().lock().unwrap().get(id).cloned()
}

/// Exchange the code on the phone's screen for a permanent key.
pub fn pair(f: &Found, code: &str, pc: &str) -> Res<String> {
    let v = request(f.addr, "POST", "/pair", &[("code", code), ("pc", pc)], None, None, TIMEOUT)?.body.json()?;
    v["key"].as_str().map(String::from).ok_or_else(|| "телефон ответил непонятно".into())
}

// ---------------------------------------------------------------- a connected phone
pub enum Entry {
    Dir(String),
    File { id: String, size: u64, mtime_ms: i64 },
}

pub struct Phone {
    pub pnp_id: String,
    id: String,
    key: String,
    closed: AtomicBool,
}

impl Phone {
    /// Checks that the phone is there and the key is still good.
    pub fn open(id: &str, key: &str) -> Res<Phone> {
        let p = Phone { pnp_id: format!("{PREFIX}{id}"), id: id.into(), key: key.into(), closed: AtomicBool::new(false) };
        p.get("/check", &[], None)?;
        Ok(p)
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }

    fn get(&self, path: &str, q: &[(&str, &str)], range: Option<&str>) -> Res<Answer> {
        self.call("GET", path, q, range)
    }

    fn call(&self, method: &str, path: &str, q: &[(&str, &str)], range: Option<&str>) -> Res<Answer> {
        let f = get(&self.id).filter(|_| !self.closed.load(Ordering::Relaxed)).ok_or(NO_LINK)?; // the address may change while connected
        request(f.addr, method, path, q, Some(&self.key), range, TIMEOUT)
    }

    /// `mode`: trash, restore or forever. Returns the new id, None when the file is gone for good.
    pub fn change(&self, oid: &str, size: u64, mode: &str) -> Res<Option<String>> {
        let v = self.call("POST", "/change", &[("id", oid), ("size", &size.to_string()), ("mode", mode)], None)?.body.json()?;
        Ok(v["id"].as_str().map(String::from))
    }

    /// Folders while the phone walks them, and each photo and video, the ones in the Android trash too. `each` returns false to stop.
    pub fn files(&self, mut each: impl FnMut(Entry) -> bool) -> Res<()> {
        for line in BufReader::new(self.get("/list", &[("trashed", "1")], None)?.body).lines() {
            let v: Value = line.ok().and_then(|l| serde_json::from_str(&l).ok()).ok_or(CUT)?;
            if v["end"] == true {
                return Ok(());
            }
            let e = match (v["dir"].as_str(), v["id"].as_str()) {
                (Some(d), _) => Entry::Dir(d.into()),
                (_, Some(id)) => {
                    Entry::File { id: id.into(), size: v["s"].as_u64().unwrap_or(0), mtime_ms: v["m"].as_i64().unwrap_or(0) }
                }
                _ => continue,
            };
            if !each(e) {
                return Ok(());
            }
        }
        Err(CUT.into()) // no {"end"}
    }

    pub fn open_stream(&self, oid: &str, thumb: bool) -> Res<Body> {
        Ok(self.get(if thumb { "/thumb" } else { "/file" }, &[("id", oid)], None)?.body)
    }

    /// The file or the part of it named by a Range header.
    pub fn open_range(&self, oid: &str, range: Option<&str>) -> Res<Answer> {
        self.get("/file", &[("id", oid)], range)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_encoding() {
        assert_eq!(encode("0:DCIM/a+b 100%.jpg"), "0%3ADCIM%2Fa%2Bb%20100%25.jpg");
        assert_eq!(encode("Ф"), "%D0%A4");
    }

    #[test]
    fn foreign_answers() {
        let ip = IpAddr::from([10, 0, 0, 5]);
        assert!(add(ip, &serde_json::json!({"app": "Other", "id": "x"})).is_none());
        assert!(add(ip, &serde_json::json!([1])).is_none());
        let f = add(ip, &serde_json::json!({"app": "PhoneGallery", "id": "x", "name": "8T", "port": 9})).unwrap();
        assert_eq!((f.name.as_str(), f.addr.port()), ("8T", 9));
    }

    /// A cut-off file must not look like a complete one.
    #[test]
    fn cut_off_body() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let _ = s.read(&mut [0; 1024]);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n12345");
        });
        let mut a = request(addr, "GET", "/file", &[], None, None, TIMEOUT).unwrap();
        assert_eq!(a.body.next_chunk().unwrap(), b"12345");
        assert!(a.body.next_chunk().is_err());
    }
}
