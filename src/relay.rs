//! The Keyless relay: an HTTP proxy on 127.0.0.1 that keyless panes reach through
//! `HTTPS_PROXY`. Each pane logs in with its own token (the proxy URL's password).
//!
//! For each `CONNECT host:port` from a pane:
//! - a host one of the pane's keys is tied to: the relay ends TLS itself with a
//!   certificate from keeptty's local CA (trusted only by keyless panes, through env vars),
//!   swaps the key's stand-in for the real key, forwards over a fresh, verified TLS
//!   connection to that same host, and masks real keys in the response;
//! - any other host on the allow list: a plain tunnel; the relay never sees inside, so
//!   Claude Code's and Codex's own sign-ins pass untouched;
//! - anything else: 403, logged, and flashed in the status bar.
//!
//! A real key can only ever be written to a TLS connection to a host it is tied to.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, Context, Result};
use crossbeam_channel::Sender;
use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned};
use rustls_pki_types::pem::PemObject;
use serde_json::{json, Value};

use crate::keyless::{self, Config, KeyMeta, MaskKey, Masker, PaneRule, Secret, Store};
use crate::persist::now_ms;
use crate::server::Msg;

/// What the relay tells the daemon (for the status bar and `keeptty json`).
#[derive(Debug, Clone)]
pub enum Event {
    Blocked { pane: u32, host: String },
    /// A stand-in went to a host its key is not tied to; it was not swapped.
    Kept { pane: u32, host: String, keys: Vec<String> },
    Swapped { pane: u32, host: String, keys: Vec<String> },
    Masked { pane: u32, host: String, n: usize },
    /// A program in the pane refused keeptty's certificate (it ignores SSL_CERT_FILE).
    TlsRefused { pane: u32, host: String },
}

pub struct Shared {
    pub port: u16,
    /// The listening socket's fd (handed to the new daemon on `keeptty upgrade`).
    pub listen_fd: i32,
    pub ca_path: PathBuf,
    pub bundle_path: PathBuf,
    dir: PathBuf,
    home: PathBuf,
    ca_cert: rcgen::Certificate,
    ca_key: KeyPair,
    leaf_key: KeyPair,
    leaves: Mutex<HashMap<String, Arc<ServerConfig>>>,
    upstream: Arc<ClientConfig>,
    provider: Arc<rustls::crypto::CryptoProvider>,
    /// token -> (pane id, rule)
    pub panes: RwLock<HashMap<String, (u32, PaneRule)>>,
    cfg: Mutex<(Option<SystemTime>, Arc<Config>)>,
    secrets: Mutex<HashMap<String, Secret>>,
    /// Every real key read since the daemon started, for masking. Unlike `secrets` it is not
    /// emptied when the config changes, so a key stays masked until keeptty restarts.
    seen: Mutex<HashMap<String, String>>,
    masks: RwLock<Arc<Vec<MaskKey>>>,
    log_lock: Mutex<()>,
    tx: Sender<Msg>,
    resolve: HashMap<String, String>,
    store: Store,
}

fn ca_params() -> CertificateParams {
    let mut p = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "keeptty keyless local CA");
    dn.push(DnType::OrganizationName, "keeptty (this computer only)");
    p.distinguished_name = dn;
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
    p.not_before = rcgen::date_time_ymd(2025, 1, 1);
    p.not_after = rcgen::date_time_ymd(2036, 1, 1);
    p
}

/// The CA's key is made once and kept (0600). The certificate clients trust is `ca.pem`;
/// the one rebuilt here has the same name and key, so leaves it signs chain to `ca.pem`.
fn load_or_make_ca(dir: &Path) -> Result<(rcgen::Certificate, KeyPair)> {
    let (kp, cp) = (dir.join("ca-key.pem"), dir.join("ca.pem"));
    if kp.exists() && cp.exists() {
        let key = KeyPair::from_pem(&fs::read_to_string(&kp)?).context("reading the CA key")?;
        let cert = ca_params().self_signed(&key)?;
        return Ok((cert, key));
    }
    let key = KeyPair::generate()?;
    let cert = ca_params().self_signed(&key)?;
    let _ = fs::remove_file(&kp);
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&kp)?;
    f.write_all(key.serialize_pem().as_bytes())?;
    fs::write(&cp, cert.pem())?;
    Ok((cert, key))
}

/// Days since 1970-01-01 -> (year, month, day).
fn civil(days: i64) -> (i32, u8, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let y = (yoe + era * 400 + i64::from(m <= 2)) as i32;
    (y, m, d)
}

/// System roots plus keeptty's CA, for programs that read one bundle (SSL_CERT_FILE and
/// friends): tunnelled hosts keep their real certificates, so the system roots must stay.
fn write_bundle(dir: &Path, ca_pem: &str, extra: Option<&str>) -> Result<PathBuf> {
    let out = dir.join("bundle.pem");
    let mut body = String::new();
    let mut cands: Vec<PathBuf> = vec![];
    if let Ok(p) = std::env::var("SSL_CERT_FILE") {
        if Path::new(&p) != out {
            cands.push(p.into());
        }
    }
    for p in [
        "/etc/ssl/cert.pem",
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/opt/homebrew/etc/ca-certificates/cert.pem",
        "/usr/local/etc/ca-certificates/cert.pem",
    ] {
        cands.push(p.into());
    }
    for c in cands {
        if let Ok(s) = fs::read_to_string(&c) {
            if s.contains("BEGIN CERTIFICATE") {
                body = s;
                break;
            }
        }
    }
    if !body.ends_with('\n') && !body.is_empty() {
        body.push('\n');
    }
    if let Some(e) = extra {
        body.push_str(e);
        body.push('\n');
    }
    body.push_str("# keeptty keyless local CA (trusted only by keyless panes)\n");
    body.push_str(ca_pem);
    let tmp = dir.join("bundle.pem.tmp");
    fs::write(&tmp, body)?;
    fs::rename(&tmp, &out)?;
    Ok(out)
}

/// Starts the relay. `inherited`: the listening socket of an older daemon (`keeptty upgrade`),
/// so keyless panes keep their proxy address.
pub fn start(home: &Path, tx: Sender<Msg>, inherited: Option<TcpListener>) -> Result<Arc<Shared>> {
    let dir = keyless::dir(home);
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let (ca_cert, ca_key) = load_or_make_ca(&dir)?;
    let ca_path = dir.join("ca.pem");
    let ca_pem = fs::read_to_string(&ca_path)?;
    // Tests point the relay at a local fake API with its own test CA: test mode only, where
    // no real key can be read (see keyless::test_mode).
    let test = keyless::test_mode();
    for v in ["KEEPTTY_KEYLESS_UPSTREAM_CA", "KEEPTTY_KEYLESS_RESOLVE"] {
        if !test && std::env::var_os(v).is_some() {
            eprintln!("[{}] keyless relay: ignoring {v} (only honored with KEEPTTY_KEYLESS_TEST=1)", now_ms());
        }
    }
    let extra = std::env::var("KEEPTTY_KEYLESS_UPSTREAM_CA").ok().filter(|_| test).and_then(|p| fs::read_to_string(p).ok());
    let bundle_path = write_bundle(&dir, &ca_pem, extra.as_deref())?;

    // ring's classic key exchanges are enough for a loopback hop and the upstream TLS.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    if let Some(e) = &extra {
        for c in CertificateDer::pem_slice_iter(e.as_bytes()).flatten() {
            let _ = roots.add(c);
        }
    }
    let mut cc = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    cc.alpn_protocols = vec![b"http/1.1".to_vec()];

    let port: u16 = std::env::var("KEEPTTY_KEYLESS_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(0);
    let listener = match inherited {
        Some(l) => l,
        None => TcpListener::bind(("127.0.0.1", port)).context("keyless relay: bind")?,
    };
    let listen_fd = std::os::fd::AsRawFd::as_raw_fd(&listener);
    let port = listener.local_addr()?.port();
    let resolve = std::env::var("KEEPTTY_KEYLESS_RESOLVE")
        .ok()
        .filter(|_| test)
        .unwrap_or_default()
        .split(',')
        .filter_map(|kv| kv.split_once('=').map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())))
        .collect();
    let sh = Arc::new(Shared {
        port,
        listen_fd,
        ca_path,
        bundle_path,
        home: home.to_path_buf(),
        dir,
        ca_cert,
        ca_key,
        leaf_key: KeyPair::generate()?,
        leaves: Mutex::new(HashMap::new()),
        upstream: Arc::new(cc),
        provider,
        panes: RwLock::new(HashMap::new()),
        cfg: Mutex::new((None, Arc::new(Config::default()))),
        secrets: Mutex::new(HashMap::new()),
        seen: Mutex::new(HashMap::new()),
        masks: RwLock::new(Arc::new(vec![])),
        log_lock: Mutex::new(()),
        tx,
        resolve,
        store: Store::get(home),
    });
    let s2 = sh.clone();
    std::thread::spawn(move || {
        for c in listener.incoming().flatten() {
            let sh = s2.clone();
            std::thread::spawn(move || {
                if let Err(e) = handle(&sh, c) {
                    eprintln!("[{}] keyless relay: {e:#}", now_ms());
                }
            });
        }
    });
    Ok(sh)
}

enum Decision {
    Block,
    Tunnel,
    /// Swap these keys' stand-ins (the pane's keys tied to this host).
    Swap(Vec<String>),
}

impl Shared {
    /// The config, re-read when the file changes (the CLI writes it).
    pub fn config(&self) -> Arc<Config> {
        let path = keyless::config_path(&self.home);
        let mtime = fs::metadata(&path).and_then(|m| m.modified()).ok();
        let mut g = self.cfg.lock().unwrap();
        if g.0 != mtime || mtime.is_none() && g.0.is_some() {
            g.0 = mtime;
            g.1 = Arc::new(keyless::load_config(&self.home));
            // A key may have been replaced: read secrets again.
            self.secrets.lock().unwrap().clear();
        }
        g.1.clone()
    }

    fn decide(&self, rule: &PaneRule, host: &str, port: u16) -> Decision {
        let cfg = self.config();
        // Which host a key may go to comes from the key store, stored with the key, not
        // from config.json (any program can edit that).
        let keyed: Vec<String> = cfg
            .keys
            .iter()
            .filter(|k| rule.has_key(&k.name))
            .filter(|k| self.secret(&k.name).is_some_and(|s| s.hosts.iter().any(|h| keyless::key_host_matches(h, host, port))))
            .map(|k| k.name.clone())
            .collect();
        if !keyed.is_empty() {
            return Decision::Swap(keyed);
        }
        let allow = keyless::expand(&cfg.allow).into_iter().chain(keyless::expand(&rule.allow));
        if allow.into_iter().any(|p| keyless::allow_matches(&p, host, port)) {
            Decision::Tunnel
        } else {
            Decision::Block
        }
    }

    fn secret(&self, name: &str) -> Option<Secret> {
        if let Some(s) = self.secrets.lock().unwrap().get(name) {
            return Some(s.clone());
        }
        // May show a Keychain prompt: never hold a lock meanwhile.
        let s = self.store.read(name)?;
        self.secrets.lock().unwrap().insert(name.into(), s.clone());
        let new = self.seen.lock().unwrap().insert(name.into(), s.key.clone()).as_ref() != Some(&s.key);
        if new {
            self.refresh_masks();
        }
        Some(s)
    }

    fn refresh_masks(&self) {
        let m: Vec<MaskKey> = self.seen.lock().unwrap().iter().map(|(n, k)| MaskKey::new(n, k)).collect();
        *self.masks.write().unwrap() = Arc::new(m);
    }

    /// Real keys known so far, to mask in pane output.
    pub fn masks(&self) -> Arc<Vec<MaskKey>> {
        self.masks.read().unwrap().clone()
    }

    /// Reads every key once, off the daemon's main thread (a Keychain prompt may wait on
    /// the user), so output masking knows them before any agent runs.
    pub fn preload(self: &Arc<Self>) {
        let sh = self.clone();
        std::thread::spawn(move || {
            for k in sh.config().keys.iter() {
                sh.secret(&k.name);
            }
        });
    }

    /// The pane's keys with their real values (and the hosts stored with them).
    fn keys_for(&self, rule: &PaneRule) -> Vec<(KeyMeta, String)> {
        let cfg = self.config();
        cfg.keys
            .iter()
            .filter(|k| rule.has_key(&k.name))
            .filter_map(|k| self.secret(&k.name).map(|s| (KeyMeta { hosts: s.hosts, ..k.clone() }, s.key)))
            .collect()
    }

    pub fn log(&self, mut v: Value) {
        v["ms"] = json!(now_ms());
        let _g = self.log_lock.lock().unwrap();
        let p = self.dir.join("log.jsonl");
        if fs::metadata(&p).map(|m| m.len() > 5 << 20).unwrap_or(false) {
            let _ = fs::rename(&p, self.dir.join("log.1.jsonl"));
        }
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&p) {
            let _ = writeln!(f, "{v}");
        }
    }

    fn event(&self, e: Event) {
        let _ = self.tx.send(Msg::Keyless(e));
    }

    fn leaf(&self, host: &str) -> Result<Arc<ServerConfig>> {
        if let Some(c) = self.leaves.lock().unwrap().get(host) {
            return Ok(c.clone());
        }
        let mut p = CertificateParams::new(vec![host.to_string()])?;
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, host);
        p.distinguished_name = dn;
        p.is_ca = IsCa::NoCa;
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        // Python 3.13+ and other strict verifiers require it.
        p.use_authority_key_identifier_extension = true;
        let today = (now_ms() / 86_400_000) as i64;
        let ((y0, m0, d0), (y1, m1, d1)) = (civil(today - 1), civil(today + 90));
        p.not_before = rcgen::date_time_ymd(y0, m0, d0);
        p.not_after = rcgen::date_time_ymd(y1, m1, d1);
        let cert = p.signed_by(&self.leaf_key, &self.ca_cert, &self.ca_key)?;
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.leaf_key.serialize_der()));
        let mut cfg = ServerConfig::builder_with_provider(self.provider.clone())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], key)?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let cfg = Arc::new(cfg);
        self.leaves.lock().unwrap().insert(host.into(), cfg.clone());
        Ok(cfg)
    }

    fn connect(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        let h = host.to_ascii_lowercase();
        let target = self.resolve.get(&format!("{h}:{port}")).or_else(|| self.resolve.get(&h)).cloned();
        let target = target.unwrap_or_else(|| if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") });
        let mut last = None;
        for a in target.to_socket_addrs()? {
            match TcpStream::connect_timeout(&a, Duration::from_secs(10)) {
                Ok(s) => {
                    let _ = s.set_nodelay(true);
                    return Ok(s);
                }
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| io::Error::other(format!("no address for {host}"))))
    }

    fn connect_tls(&self, host: &str, port: u16) -> Result<Conn<StreamOwned<ClientConnection, TcpStream>>> {
        let tcp = self.connect(host, port)?;
        // Models can think for minutes before the first byte.
        tcp.set_read_timeout(Some(Duration::from_secs(900)))?;
        let name = ServerName::try_from(host.to_string()).map_err(|_| anyhow!("bad host name {host}"))?;
        let conn = ClientConnection::new(self.upstream.clone(), name)?;
        let mut s = StreamOwned::new(conn, tcp);
        while s.conn.is_handshaking() {
            s.conn.complete_io(&mut s.sock).with_context(|| format!("TLS to {host}"))?;
        }
        Ok(Conn::new(s))
    }
}

// ---------- reading HTTP/1.1 ----------

/// A TCP stream with bytes already read in front (the start of the TLS hello can arrive
/// together with CONNECT).
struct Pre {
    pre: Vec<u8>,
    s: TcpStream,
}

impl Read for Pre {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        if !self.pre.is_empty() {
            let n = b.len().min(self.pre.len());
            b[..n].copy_from_slice(&self.pre[..n]);
            self.pre.drain(..n);
            return Ok(n);
        }
        self.s.read(b)
    }
}

impl Write for Pre {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.s.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.s.flush()
    }
}

struct Conn<S: Read + Write> {
    s: S,
    buf: Vec<u8>,
    pos: usize,
}

impl<S: Read + Write> Conn<S> {
    fn new(s: S) -> Self {
        Conn { s, buf: vec![], pos: 0 }
    }

    fn avail(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    /// Reads more bytes; 0 means the other side closed.
    fn fill(&mut self) -> io::Result<usize> {
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let mut tmp = [0u8; 16 * 1024];
        let n = match self.s.read(&mut tmp) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof || e.kind() == io::ErrorKind::ConnectionReset => 0,
            Err(e) => return Err(e),
        };
        self.buf.extend_from_slice(&tmp[..n]);
        Ok(n)
    }

    /// The request or response head, through the blank line. None: closed before a byte.
    fn read_head(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            if let Some(i) = self.avail().windows(4).position(|w| w == b"\r\n\r\n") {
                let head = self.avail()[..i + 4].to_vec();
                self.pos += i + 4;
                return Ok(Some(head));
            }
            if self.avail().len() > 256 * 1024 {
                return Err(io::Error::other("headers too large"));
            }
            if self.fill()? == 0 {
                return if self.avail().is_empty() { Ok(None) } else { Err(io::ErrorKind::UnexpectedEof.into()) };
            }
        }
    }

    fn read_line(&mut self) -> io::Result<Vec<u8>> {
        loop {
            if let Some(i) = self.avail().windows(2).position(|w| w == b"\r\n") {
                let line = self.avail()[..i].to_vec();
                self.pos += i + 2;
                return Ok(line);
            }
            if self.avail().len() > 64 * 1024 {
                return Err(io::Error::other("line too long"));
            }
            if self.fill()? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
    }

    /// Up to `max` bytes; empty means the other side closed.
    fn chunk(&mut self, max: usize) -> io::Result<Vec<u8>> {
        if self.avail().is_empty() && self.fill()? == 0 {
            return Ok(vec![]);
        }
        let n = max.min(self.avail().len());
        let v = self.avail()[..n].to_vec();
        self.pos += n;
        Ok(v)
    }

    fn put(&mut self, b: &[u8]) -> io::Result<()> {
        self.s.write_all(b)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.s.flush()
    }
}

struct Head {
    line: String,
    headers: Vec<(String, String)>,
}

impl Head {
    fn parse(b: &[u8]) -> Result<Head> {
        let s = String::from_utf8_lossy(b);
        let mut lines = s.split("\r\n");
        let line = lines.next().unwrap_or_default().to_string();
        let mut headers = vec![];
        for l in lines {
            if l.is_empty() {
                continue;
            }
            let (k, v) = l.split_once(':').ok_or_else(|| anyhow!("bad header line"))?;
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
        Ok(Head { line, headers })
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn remove(&mut self, name: &str) {
        self.headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
    }

    fn set(&mut self, name: &str, v: &str) {
        self.remove(name);
        self.headers.push((name.into(), v.into()));
    }

    fn bytes(&self) -> Vec<u8> {
        let mut s = format!("{}\r\n", self.line);
        for (k, v) in &self.headers {
            s.push_str(&format!("{k}: {v}\r\n"));
        }
        s.push_str("\r\n");
        s.into_bytes()
    }

    fn parts(&self) -> (String, String, String) {
        let mut it = self.line.splitn(3, ' ');
        let a = it.next().unwrap_or_default().to_string();
        let b = it.next().unwrap_or_default().to_string();
        let c = it.next().unwrap_or_default().to_string();
        (a, b, c)
    }

    fn has_token(&self, name: &str, tok: &str) -> bool {
        self.get(name).is_some_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(tok)))
    }
}

enum Body {
    None,
    Len(u64),
    Chunked,
    UntilClose,
}

fn body_of(h: &Head, response: bool) -> Body {
    if h.get("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        Body::Chunked
    } else if let Some(n) = h.get("content-length").and_then(|v| v.parse().ok()) {
        Body::Len(n)
    } else if response {
        Body::UntilClose
    } else {
        Body::None
    }
}

fn host_port(s: &str, default: u16) -> Option<(String, u16)> {
    if let Some(rest) = s.strip_prefix('[') {
        let (h, tail) = rest.split_once(']')?;
        let port = tail.strip_prefix(':').map_or(Some(default), |p| p.parse().ok())?;
        return Some((h.to_ascii_lowercase(), port));
    }
    match s.rsplit_once(':') {
        Some((h, p)) => Some((h.to_ascii_lowercase(), p.parse().ok()?)),
        None => Some((s.to_ascii_lowercase(), default)),
    }
}

fn respond<W: Write>(w: &mut W, code: u16, reason: &str, extra: &[(&str, &str)], body: &str) -> io::Result<()> {
    let mut s = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra {
        s.push_str(&format!("{k}: {v}\r\n"));
    }
    s.push_str("\r\n");
    s.push_str(body);
    w.write_all(s.as_bytes())?;
    w.flush()
}

fn proxy_token(h: &Head) -> Option<String> {
    use base64::Engine;
    let v = h.get("proxy-authorization")?;
    let b64 = v.strip_prefix("Basic ").or_else(|| v.strip_prefix("basic "))?;
    let plain = String::from_utf8(base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok()?).ok()?;
    Some(plain.split_once(':')?.1.to_string())
}

fn path_only(target: &str) -> String {
    let p = target.split('?').next().unwrap_or_default();
    p.chars().take(160).collect()
}

// ---------- serving a connection ----------

fn handle(sh: &Arc<Shared>, s: TcpStream) -> Result<()> {
    let _ = s.set_nodelay(true);
    s.set_read_timeout(Some(Duration::from_secs(120)))?;
    let mut c = Conn::new(s);
    let Some(head) = c.read_head()? else { return Ok(()) };
    let h = Head::parse(&head)?;
    let (method, target, _) = h.parts();
    let pane = proxy_token(&h).and_then(|t| sh.panes.read().unwrap().get(&t).cloned());
    let Some((pane, rule)) = pane else {
        sh.log(json!({ "action": "refused", "why": "no pane token", "target": path_only(&target) }));
        respond(&mut c.s, 407, "Proxy Authentication Required", &[("Proxy-Authenticate", "Basic realm=\"keeptty keyless\"")], "keeptty keyless: this relay only serves keeptty panes\n")?;
        return Ok(());
    };
    if method.eq_ignore_ascii_case("CONNECT") {
        let Some((host, port)) = host_port(&target, 443) else {
            respond(&mut c.s, 400, "Bad Request", &[], "bad CONNECT target\n")?;
            return Ok(());
        };
        match sh.decide(&rule, &host, port) {
            Decision::Block => block(sh, &mut c.s, pane, &host, port),
            Decision::Tunnel => tunnel(sh, c, pane, &host, port),
            Decision::Swap(names) => mitm(sh, c, pane, &rule, &host, port, names),
        }
    } else {
        plain_http(sh, c, h, pane, &rule)
    }
}

fn block<W: Write>(sh: &Shared, w: &mut W, pane: u32, host: &str, port: u16) -> Result<()> {
    sh.log(json!({ "pane": pane, "host": host, "port": port, "action": "block" }));
    sh.event(Event::Blocked { pane, host: host.into() });
    let body = format!("keeptty keyless: {host} is not on this pane's allow list. To allow it: keeptty keyless allow {host}\n");
    respond(w, 403, "Forbidden", &[], &body)?;
    Ok(())
}

fn pipe(a: TcpStream, b: TcpStream) -> Result<()> {
    a.set_read_timeout(None)?;
    b.set_read_timeout(None)?;
    let (mut a2, mut b2) = (a.try_clone()?, b.try_clone()?);
    let t = std::thread::spawn(move || {
        let mut a = a;
        let _ = io::copy(&mut a, &mut b2);
        let _ = b2.shutdown(Shutdown::Write);
    });
    let mut b = b;
    let _ = io::copy(&mut b, &mut a2);
    let _ = a2.shutdown(Shutdown::Write);
    let _ = t.join();
    Ok(())
}

fn tunnel(sh: &Shared, mut c: Conn<TcpStream>, pane: u32, host: &str, port: u16) -> Result<()> {
    let mut up = match sh.connect(host, port) {
        Ok(u) => u,
        Err(e) => {
            sh.log(json!({ "pane": pane, "host": host, "port": port, "action": "tunnel", "error": e.to_string() }));
            respond(&mut c.s, 502, "Bad Gateway", &[], &format!("keeptty keyless: can't reach {host}: {e}\n"))?;
            return Ok(());
        }
    };
    c.put(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
    sh.log(json!({ "pane": pane, "host": host, "port": port, "action": "tunnel" }));
    let early = c.avail().to_vec();
    if !early.is_empty() {
        up.write_all(&early)?;
    }
    pipe(c.s, up)
}

/// Plain http:// through the proxy: allow-list only. Keys never travel over plain HTTP.
fn plain_http(sh: &Shared, mut c: Conn<TcpStream>, mut h: Head, pane: u32, rule: &PaneRule) -> Result<()> {
    let (method, target, ver) = h.parts();
    let Some(rest) = target.strip_prefix("http://") else {
        respond(&mut c.s, 400, "Bad Request", &[], "keeptty keyless: only proxy requests are served here\n")?;
        return Ok(());
    };
    let (auth, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let Some((host, port)) = host_port(auth, 80) else {
        respond(&mut c.s, 400, "Bad Request", &[], "bad URL\n")?;
        return Ok(());
    };
    if let Decision::Block = sh.decide(rule, &host, port) {
        return block(sh, &mut c.s, pane, &host, port);
    }
    let mut up = match sh.connect(&host, port) {
        Ok(u) => u,
        Err(e) => {
            respond(&mut c.s, 502, "Bad Gateway", &[], &format!("keeptty keyless: can't reach {host}: {e}\n"))?;
            return Ok(());
        }
    };
    h.line = format!("{method} {path} {ver}");
    h.remove("proxy-authorization");
    h.remove("proxy-connection");
    h.set("Connection", "close");
    up.write_all(&h.bytes())?;
    let early = c.avail().to_vec();
    up.write_all(&early)?;
    sh.log(json!({ "pane": pane, "host": host, "port": port, "action": "http", "method": method, "path": path_only(path) }));
    pipe(c.s, up)
}

fn copy_body<A: Read + Write, B: Read + Write>(from: &mut Conn<A>, to: &mut Conn<B>, body: Body) -> io::Result<()> {
    match body {
        Body::None => Ok(()),
        Body::Len(mut n) => {
            while n > 0 {
                let c = from.chunk(n.min(64 * 1024) as usize)?;
                if c.is_empty() {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                n -= c.len() as u64;
                to.put(&c)?;
            }
            Ok(())
        }
        Body::Chunked => loop {
            let line = from.read_line()?;
            to.put(&line)?;
            to.put(b"\r\n")?;
            let size = usize::from_str_radix(String::from_utf8_lossy(&line).split(';').next().unwrap_or("").trim(), 16)
                .map_err(|_| io::Error::other("bad chunk size"))?;
            if size == 0 {
                loop {
                    let t = from.read_line()?;
                    to.put(&t)?;
                    to.put(b"\r\n")?;
                    if t.is_empty() {
                        return Ok(());
                    }
                }
            }
            let mut left = size;
            while left > 0 {
                let c = from.chunk(left)?;
                if c.is_empty() {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                left -= c.len();
                to.put(&c)?;
            }
            let crlf = from.read_line()?;
            to.put(&crlf)?;
            to.put(b"\r\n")?;
        },
        Body::UntilClose => {
            loop {
                let c = from.chunk(64 * 1024)?;
                if c.is_empty() {
                    return Ok(());
                }
                to.put(&c)?;
            }
        }
    }
}

/// Streams a response body to the client, masking real keys (even split across reads).
/// Chunked bodies are re-chunked; other bodies keep their length (masks are the same size).
fn copy_masked<A: Read + Write, B: Read + Write>(from: &mut Conn<A>, to: &mut Conn<B>, body: Body, keys: &[MaskKey], m: &mut Masker) -> io::Result<()> {
    let send = |to: &mut Conn<B>, b: &[u8], chunked: bool| -> io::Result<()> {
        if b.is_empty() {
            return Ok(());
        }
        if chunked {
            to.put(format!("{:x}\r\n", b.len()).as_bytes())?;
            to.put(b)?;
            to.put(b"\r\n")?;
        } else {
            to.put(b)?;
        }
        to.flush()
    };
    match body {
        Body::None => Ok(()),
        Body::Len(mut n) => {
            while n > 0 {
                let c = from.chunk(n.min(64 * 1024) as usize)?;
                if c.is_empty() {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                n -= c.len() as u64;
                let out = m.push(&c, keys, 1);
                send(to, &out, false)?;
            }
            let rest = m.flush();
            send(to, &rest, false)
        }
        Body::UntilClose => {
            loop {
                let c = from.chunk(64 * 1024)?;
                if c.is_empty() {
                    break;
                }
                let out = m.push(&c, keys, 1);
                send(to, &out, false)?;
            }
            let rest = m.flush();
            send(to, &rest, false)
        }
        Body::Chunked => {
            loop {
                let line = from.read_line()?;
                let size = usize::from_str_radix(String::from_utf8_lossy(&line).split(';').next().unwrap_or("").trim(), 16)
                    .map_err(|_| io::Error::other("bad chunk size"))?;
                if size == 0 {
                    while !from.read_line()?.is_empty() {}
                    break;
                }
                let mut left = size;
                while left > 0 {
                    let c = from.chunk(left)?;
                    if c.is_empty() {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    left -= c.len();
                    let out = m.push(&c, keys, 1);
                    send(to, &out, true)?;
                }
                from.read_line()?;
            }
            let rest = m.flush();
            send(to, &rest, true)?;
            to.put(b"0\r\n\r\n")?;
            to.flush()
        }
    }
}

/// After `101 Switching Protocols` (websockets): pass bytes both ways, unmasked.
fn pump(cl: &mut Conn<StreamOwned<ServerConnection, Pre>>, up: &mut Conn<StreamOwned<ClientConnection, TcpStream>>) -> Result<()> {
    let early = cl.avail().to_vec();
    if !early.is_empty() {
        up.put(&early)?;
        up.flush()?;
    }
    let early = up.avail().to_vec();
    if !early.is_empty() {
        cl.put(&early)?;
        cl.flush()?;
    }
    let tick = Some(Duration::from_millis(30));
    cl.s.sock.s.set_read_timeout(tick)?;
    up.s.sock.set_read_timeout(tick)?;
    let mut buf = [0u8; 16 * 1024];
    let idle = |e: &io::Error| matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut);
    loop {
        match cl.s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                up.s.write_all(&buf[..n])?;
                up.s.flush()?;
            }
            Err(e) if idle(&e) => {}
            Err(_) => break,
        }
        match up.s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                cl.s.write_all(&buf[..n])?;
                cl.s.flush()?;
            }
            Err(e) if idle(&e) => {}
            Err(_) => break,
        }
    }
    Ok(())
}

fn mitm(sh: &Arc<Shared>, mut c: Conn<TcpStream>, pane: u32, rule: &PaneRule, host: &str, port: u16, names: Vec<String>) -> Result<()> {
    let cfg = sh.leaf(host)?;
    c.put(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
    let pre = c.avail().to_vec();
    let Conn { s, .. } = c;
    let tls = ServerConnection::new(cfg)?;
    let mut cl = Conn::new(StreamOwned::new(tls, Pre { pre, s }));
    let keys = sh.keys_for(rule);
    let masks = sh.masks();
    let mut up: Option<Conn<StreamOwned<ClientConnection, TcpStream>>> = None;
    loop {
        let head = match cl.read_head() {
            Ok(Some(h)) => h,
            Ok(None) => break,
            Err(e) => {
                if cl.s.conn.is_handshaking() {
                    // The program doesn't trust keeptty's CA: nothing was sent anywhere.
                    sh.log(json!({ "pane": pane, "host": host, "port": port, "action": "tls-refused", "error": e.to_string() }));
                    sh.event(Event::TlsRefused { pane, host: host.into() });
                }
                break;
            }
        };
        let mut h = Head::parse(&head)?;
        let (method, mut target, ver) = h.parts();
        if let Some(rest) = target.strip_prefix("https://") {
            target = rest.find('/').map_or("/".into(), |i| rest[i..].to_string());
        }
        let path = path_only(&target);
        let (mut used, mut kept) = (vec![], vec![]);
        if let Some(t) = keyless::swap(&target, &keys, &names, &mut used, &mut kept) {
            target = t;
        }
        for (k, v) in h.headers.iter_mut() {
            let lk = k.to_ascii_lowercase();
            if lk == "host" || lk.starts_with("proxy-") {
                continue;
            }
            let new = if lk == "authorization" && v.len() > 6 && v[..6].eq_ignore_ascii_case("basic ") {
                keyless::swap_basic(v, &keys, &names, &mut used, &mut kept)
            } else {
                keyless::swap(v, &keys, &names, &mut used, &mut kept)
            };
            if let Some(n) = new {
                *v = n;
            }
        }
        h.line = format!("{method} {target} {ver}");
        h.remove("proxy-authorization");
        h.remove("proxy-connection");
        // Uncompressed responses, so real keys in them can be masked.
        h.set("Accept-Encoding", "identity");
        if h.get("expect").is_some_and(|v| v.eq_ignore_ascii_case("100-continue")) {
            h.remove("expect");
            cl.put(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            cl.flush()?;
        }
        let client_close = h.has_token("connection", "close") || ver.eq_ignore_ascii_case("HTTP/1.0");
        let req_body = body_of(&h, false);
        if up.is_none() {
            match sh.connect_tls(host, port) {
                Ok(u) => up = Some(u),
                Err(e) => {
                    sh.log(json!({ "pane": pane, "host": host, "port": port, "action": "upstream-error", "method": method, "path": path, "error": format!("{e:#}") }));
                    respond(&mut cl.s, 502, "Bad Gateway", &[], &format!("keeptty keyless: can't reach {host}: {e:#}\n"))?;
                    break;
                }
            }
        }
        let u = up.as_mut().unwrap();
        u.put(&h.bytes())?;
        copy_body(&mut cl, u, req_body)?;
        u.flush()?;
        let mut m = Masker::default();
        let (status, rh) = loop {
            let Some(rhead) = u.read_head()? else {
                respond(&mut cl.s, 502, "Bad Gateway", &[], "keeptty keyless: the server closed the connection\n")?;
                return Ok(());
            };
            let mut rh = Head::parse(&rhead)?;
            for (_, v) in rh.headers.iter_mut() {
                let mut b = v.clone().into_bytes();
                let n = keyless::mask_in_place(&mut b, &masks);
                if n > 0 {
                    m.masked += n;
                    *v = String::from_utf8_lossy(&b).into_owned();
                }
            }
            let status: u16 = rh.parts().1.parse().unwrap_or(0);
            if (100..200).contains(&status) && status != 101 {
                cl.put(&rh.bytes())?;
                cl.flush()?;
                continue;
            }
            break (status, rh);
        };
        let server_close = rh.has_token("connection", "close") || rh.parts().0.eq_ignore_ascii_case("HTTP/1.0");
        cl.put(&rh.bytes())?;
        cl.flush()?;
        let action = if used.is_empty() { "pass" } else { "swap" };
        let entry = json!({ "pane": pane, "host": host, "port": port, "action": action, "method": method, "path": path, "status": status, "keys": used, "kept": kept });
        if status == 101 {
            sh.log(entry);
            pump(&mut cl, u)?;
            return Ok(());
        }
        let kind = if method.eq_ignore_ascii_case("HEAD") || status == 204 || status == 304 { Body::None } else { body_of(&rh, true) };
        let until_close = matches!(kind, Body::UntilClose);
        let r = copy_masked(u, &mut cl, kind, &masks, &mut m);
        let mut entry = entry;
        entry["masked"] = json!(m.masked);
        sh.log(entry);
        if !used.is_empty() {
            sh.event(Event::Swapped { pane, host: host.into(), keys: used.clone() });
        }
        if !kept.is_empty() {
            sh.event(Event::Kept { pane, host: host.into(), keys: kept.clone() });
        }
        if m.masked > 0 {
            sh.event(Event::Masked { pane, host: host.into(), n: m.masked });
        }
        r?;
        if client_close || until_close {
            break;
        }
        if server_close {
            up = None;
        }
    }
    cl.s.conn.send_close_notify();
    let _ = cl.flush();
    Ok(())
}

/// The environment a keyless pane starts with.
pub fn pane_env(sh: &Shared, pane: u32, rule: &PaneRule) -> Vec<(String, String)> {
    let url = format!("http://p{pane}:{}@127.0.0.1:{}", rule.token, sh.port);
    let ca = sh.ca_path.to_string_lossy().to_string();
    let bundle = sh.bundle_path.to_string_lossy().to_string();
    let mut v: Vec<(String, String)> = vec![];
    for k in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        v.push((k.into(), url.clone()));
    }
    for k in ["NO_PROXY", "no_proxy"] {
        v.push((k.into(), "localhost,127.0.0.1,::1".into()));
    }
    v.push(("NODE_EXTRA_CA_CERTS".into(), ca));
    v.push(("NODE_USE_ENV_PROXY".into(), "1".into()));
    for k in ["SSL_CERT_FILE", "REQUESTS_CA_BUNDLE", "CURL_CA_BUNDLE", "GIT_SSL_CAINFO", "PIP_CERT", "AWS_CA_BUNDLE", "CARGO_HTTP_CAINFO", "DENO_CERT", "CODEX_CA_CERTIFICATE"] {
        v.push((k.into(), bundle.clone()));
    }
    let cfg = sh.config();
    for k in cfg.keys.iter().filter(|k| rule.has_key(&k.name)) {
        for e in &k.env {
            v.push((e.clone(), k.stand_in.clone()));
        }
    }
    // Variables of keys this pane wasn't given are removed, not left with a real value.
    let given: Vec<&String> = cfg.keys.iter().filter(|k| rule.has_key(&k.name)).flat_map(|k| &k.env).collect();
    let unset: Vec<String> = cfg.keys.iter().flat_map(|k| k.env.iter()).filter(|e| !given.contains(e)).cloned().collect();
    // keeptty's zsh integration applies these again after your .zshrc, so an `export
    // OPENAI_API_KEY=…` there can't put a real key back into the pane.
    let set = v.iter().map(|(k, x)| format!("{k}={x}")).collect::<Vec<_>>().join("\n");
    v.push(("KEEPTTY_KEYLESS_SET".into(), set));
    v.push(("KEEPTTY_KEYLESS_UNSET".into(), unset.join(" ")));
    for e in unset {
        v.insert(0, (e, "\0".into()));
    }
    v.push(("KEEPTTY_KEYLESS".into(), "1".into()));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(20_443), (2025, 12, 21));
        assert_eq!(civil(20_808), (2026, 12, 21));
    }

    #[test]
    fn heads_and_targets() {
        let h = Head::parse(b"CONNECT api.openai.com:443 HTTP/1.1\r\nHost: api.openai.com:443\r\nProxy-Connection: keep-alive\r\n\r\n").unwrap();
        assert_eq!(h.parts().0, "CONNECT");
        assert_eq!(host_port(&h.parts().1, 443), Some(("api.openai.com".into(), 443)));
        assert_eq!(host_port("[::1]:8443", 443), Some(("::1".into(), 8443)));
        assert_eq!(host_port("example.com", 80), Some(("example.com".into(), 80)));
        assert_eq!(path_only("/v1/x?key=abc"), "/v1/x");
        let mut h = h;
        h.set("accept-encoding", "identity");
        assert!(String::from_utf8(h.bytes()).unwrap().ends_with("accept-encoding: identity\r\n\r\n"));
    }
}
