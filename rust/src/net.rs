//! A phone reached over Wi-Fi through the PhoneGallery app on it (see ../../android and netphone.py).
//! Its "pnp id" is "wifi:<id of the app on that phone>".
//!
//! Everything goes over TLS. Anybody in the network can claim to be the phone, so a paired phone is known by the
//! fingerprint of its certificate: it is checked before the key or anything else is sent. How the fingerprint is
//! learned with the code from the phone's screen is described in ../../android/src/app/phonegallery/phone/Server.java.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ring::{digest, hmac};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{ring as provider, verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use serde_json::Value;

pub const PREFIX: &str = "wifi:";
const PORT: u16 = 8767;
const ASK: &[u8] = b"PHONEGALLERY?";
/// A phone that has not answered for this long is considered gone.
const FRESH: Duration = Duration::from_secs(12);
const TIMEOUT: Duration = Duration::from_secs(15);

const CODE_BITS: u32 = 20;

const NO_LINK: &str = "нет связи с телефоном по Wi-Fi";
const CUT: &str = "связь с телефоном прервалась";
/// The phone no longer accepts our key.
pub const UNPAIRED: &str = "Телефон отвязал этот компьютер. Подключитесь снова: кнопка «Wi-Fi» и код с телефона.";

const OLD_APP: &str = "На телефоне старая версия приложения PhoneGallery. Наведите камеру телефона на QR-код в окне «Wi-Fi» и установите новую.";
const NOT_THE_PHONE: &str = "По адресу телефона отвечает другое устройство. Если вы переустановили приложение, подключите телефон заново.";
const IMPOSTOR: &str = "Отвечает не ваш телефон: он не знает код с экрана. Подключение отменено. Проверьте, что вы в своей сети Wi-Fi, затем выключите и снова включите доступ в приложении.";
const SPENT: &str = "Этот код уже использован. Введите новый с экрана телефона. Если он не изменился, выключите и снова включите доступ в приложении.";

type Res<T> = Result<T, String>;

// ---------------------------------------------------------------- TLS
/// What pairing gives: the key to show to the phone and the fingerprint of the only certificate to show it to.
#[derive(Clone)]
pub struct Access {
    pub key: String,
    pub fp: String,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn fingerprint(cert: &CertificateDer) -> String {
    hex(digest::digest(&digest::SHA256, cert).as_ref())
}

/// The phone's certificate is self-signed: instead of a chain its fingerprint is compared.
/// None accepts any certificate; nothing secret may be sent then.
#[derive(Debug)]
struct Pinned {
    fp: Option<String>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(&self, cert: &CertificateDer, _: &[CertificateDer], _: &ServerName, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        if self.fp.as_ref().is_some_and(|fp| *fp != fingerprint(cert)) {
            return Err(CertificateError::ApplicationVerificationFailure.into());
        }
        Ok(ServerCertVerified::assertion())
    }
    // the phone must also own the key of that certificate
    fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer, s: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(m, c, s, &self.provider.signature_verification_algorithms)
    }
    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer, s: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(m, c, s, &self.provider.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

type Tls = StreamOwned<ClientConnection, TcpStream>;

/// Connects and completes the handshake, so an impostor is found out before a request is written.
fn dial(addr: SocketAddr, fp: Option<&str>, connect: Duration) -> Res<Tls> {
    let lost = |_| NO_LINK.to_string();
    #[allow(deprecated)] // phones have no post-quantum algorithms yet, and the other provider is several times bigger
    let provider = Arc::new(provider::default_provider());
    let verifier = Arc::new(Pinned { fp: fp.map(String::from), provider: provider.clone() });
    let mut conf = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    conf.enable_sni = false;
    let mut con = ClientConnection::new(Arc::new(conf), ServerName::IpAddress(addr.ip().into())).map_err(|e| e.to_string())?;
    let mut s = TcpStream::connect_timeout(&addr, connect).map_err(lost)?;
    s.set_read_timeout(Some(TIMEOUT)).map_err(lost)?;
    s.set_write_timeout(Some(TIMEOUT)).map_err(lost)?;
    s.set_nodelay(true).map_err(lost)?;
    while con.is_handshaking() {
        con.complete_io(&mut s).map_err(|e| {
            let tls = e.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>());
            let other = matches!(tls, Some(rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)));
            if other { NOT_THE_PHONE } else { NO_LINK }.to_string()
        })?;
    }
    Ok(StreamOwned::new(con, s))
}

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
    rd: BufReader<Box<dyn Read + Send>>,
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

fn request(addr: SocketAddr, method: &str, path: &str, q: &[(&str, &str)], access: Option<&Access>, range: Option<&str>, connect: Duration) -> Res<Answer> {
    let mut url = path.to_string();
    for (i, (k, v)) in q.iter().enumerate() {
        url += &format!("{}{k}={}", if i == 0 { '?' } else { '&' }, encode(v));
    }
    let mut req = format!("{method} {url} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: 0\r\n");
    if let Some(a) = access {
        req += &format!("Authorization: Bearer {}\r\n", a.key);
    }
    if let Some(r) = range.filter(|r| !r.contains(['\r', '\n'])) {
        req += &format!("Range: {r}\r\n");
    }
    req += "\r\n";
    let mut s = dial(addr, access.map(|a| a.fp.as_str()), connect)?;
    s.write_all(req.as_bytes()).and_then(|()| s.flush()).map_err(|_| NO_LINK.to_string())?;
    answer(Box::new(s))
}

fn answer(s: Box<dyn Read + Send>) -> Res<Answer> {
    let io = || -> std::io::Result<Answer> {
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
    /// False: an old version of the app, without encryption.
    tls: bool,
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
    let f = Found { id: id.into(), name: name.into(), addr: SocketAddr::new(ip, port), tls: info["tls"] == true, seen: Instant::now() };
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

fn proof(nonce: &str, who: &str, i: u32, bit: u32, fp: &str) -> String {
    let k = hmac::Key::new(hmac::HMAC_SHA256, nonce.as_bytes());
    hex(hmac::sign(&k, format!("{who}:{i}:{bit}:{fp}").as_bytes()).as_ref())
}

/// Codes that must not be used again: a part of them may be known to somebody else.
fn spent() -> &'static Mutex<HashSet<String>> {
    static S: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

/// Prove to the phone that we know the code on its screen, and let the phone prove the same. The code itself is never sent.
pub fn pair(f: &Found, code: &str, pc: &str) -> Res<Access> {
    if !f.tls {
        return Err(OLD_APP.into());
    }
    let bits: u32 = code.parse().ok().filter(|_| code.len() == 6).ok_or("Введите 6 цифр с экрана телефона.")?;
    if spent().lock().unwrap().contains(code) {
        return Err(SPENT.into());
    }
    let s = dial(f.addr, None, TIMEOUT)?;
    let fp = s.conn.peer_certificates().and_then(|c| c.first()).map(fingerprint).ok_or(NO_LINK)?;
    let mut rd = BufReader::new(s);
    fn send(rd: &mut BufReader<Tls>, text: &str) -> Res<()> {
        let s = rd.get_mut();
        s.write_all(text.as_bytes()).and_then(|()| s.flush()).map_err(|_| NO_LINK.into())
    }
    fn receive(rd: &mut BufReader<Tls>) -> Res<String> {
        let mut l = String::new();
        (&mut *rd).take(16_384).read_line(&mut l).map_err(|_| NO_LINK)?;
        let l = l.trim_end();
        if let Some(e) = serde_json::from_str::<Value>(l).ok().and_then(|v| v["error"].as_str().map(String::from)) {
            return Err(e);
        }
        Ok(l.into())
    }
    send(&mut rd, &format!("POST /pair?pc={} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", encode(pc), f.addr))?;
    let status = receive(&mut rd)?;
    while !receive(&mut rd)?.is_empty() {}
    if status.split(' ').nth(1) != Some("200") {
        receive(&mut rd)?;
        return Err(NO_LINK.into());
    }
    for i in 0..CODE_BITS {
        let bit = bits >> i & 1;
        let nonce = hex(&crate::sys::random::<32>()?);
        send(&mut rd, &(proof(&nonce, "pc", i, bit, &fp) + "\n"))?;
        let theirs = receive(&mut rd)?;
        if theirs.is_empty() {
            return Err(NO_LINK.into());
        }
        spent().lock().unwrap().insert(code.into());
        send(&mut rd, &(nonce + "\n"))?;
        let opened = receive(&mut rd)?;
        if opened.is_empty() {
            return Err(NO_LINK.into());
        }
        if !crate::sys::ct_eq(&proof(&opened, "phone", i, bit, &fp), &theirs) {
            return Err(IMPOSTOR.into());
        }
    }
    let v: Value = serde_json::from_str(&receive(&mut rd)?).map_err(|_| NO_LINK)?;
    let key = v["key"].as_str().ok_or("телефон ответил непонятно")?.to_string();
    Ok(Access { key, fp })
}

// ---------------------------------------------------------------- a connected phone
pub enum Entry {
    Dir(String),
    File { id: String, size: u64, mtime_ms: i64 },
}

pub struct Phone {
    pub pnp_id: String,
    id: String,
    access: Access,
    closed: AtomicBool,
}

impl Phone {
    /// Checks that the phone is there and the key is still good.
    pub fn open(id: &str, access: Access) -> Res<Phone> {
        let p = Phone { pnp_id: format!("{PREFIX}{id}"), id: id.into(), access, closed: AtomicBool::new(false) };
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
        request(f.addr, method, path, q, Some(&self.access), range, TIMEOUT)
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
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n12345");
        });
        let mut a = answer(Box::new(TcpStream::connect(addr).unwrap())).unwrap();
        assert_eq!(a.body.next_chunk().unwrap(), b"12345");
        assert!(a.body.next_chunk().is_err());
    }
}
