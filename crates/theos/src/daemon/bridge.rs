//! The Bridge listener: the cockpit and a Claude terminal, served over TLS to
//! the Windows app running in the owner's VM, so humans can watch and talk to
//! Claude while the GPU and monitors belong to Windows.
//!
//! * Bound to the host's `br0` IPv4 address (looked up at runtime), port 7443,
//!   never `0.0.0.0`. br0 also carries the LAN, so the VM module's bridge-family
//!   nftables table drops 7443 from every bridge port but the VM's tap, and the
//!   windows-vm firewall opens it on `br0`.
//! * Every request needs `Authorization: Bearer <key>` (`bridge.key`) or the
//!   session cookie `/bridge` hands out after a header-authenticated load (browsers
//!   can't set headers on WebSocket upgrades).
//! * Guest malware can read that key, so the dangerous actions (terminal
//!   keystrokes, answering asks, presence, resume) are also gated on the USB
//!   relay having seen real keyboard or mouse input in the last 2 s
//!   (`Hub.last_relay_human_ms`). Pause is always accepted. See the design's 5b.

use super::http::{self, Gated};
use super::Hub;
use crate::event::Event;
use anyhow::{Context, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use serde_json::Value;
use theos_bridge_proto::{EyesReply, EyesReq, EyesRequest, EyesResp};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;

pub const PORT: u16 = 7443;
const IFACE: &str = "br0";
/// Real keyboard/mouse input this recent opens the gate.
const HANDS_MS: u64 = 2000;
/// At most one "without human hands" warning per this long.
const WARN_EVERY_MS: u64 = 10_000;

// ── The human-hands gate ────────────────────────────────────────────────────

/// A human touched a relayed (real) keyboard or mouse within the last 2 s.
pub fn human_hands(hub: &Hub) -> bool {
    let last = hub.last_relay_human_ms.load(Ordering::Relaxed);
    last != 0 && super::humaninput::now_ms().saturating_sub(last) <= HANDS_MS
}

/// True when a Bridge action may proceed. Otherwise false, and a `sys.warn`
/// goes on the bus (at most one per 10 s).
pub fn gate(hub: &Hub) -> bool {
    if human_hands(hub) {
        return true;
    }
    let now = super::humaninput::now_ms();
    let prev = hub.bridge_warn_ms.load(Ordering::Relaxed);
    if now.saturating_sub(prev) >= WARN_EVERY_MS && hub.bridge_warn_ms.compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        hub.emit(Event::new("sys.warn").title("Bridge input without human hands")
            .text("The Bridge sent input, but no real keyboard or mouse input reached the USB relay in the last 2 s. Dropped."));
    }
    false
}

/// Which cockpit messages the Bridge may only send with human hands on the
/// devices: answers, presence, night mode, display changes, and anything that un-pauses. Pausing never needs them.
pub fn needs_hands(msg: &Value, paused: bool) -> bool {
    match msg.get("type").and_then(|t| t.as_str()) {
        Some("answer" | "presence" | "night") => true,
        // Everything but looking at the layout changes the host's screens.
        Some("displays") => msg.get("op").and_then(|o| o.as_str()) != Some("query"),
        Some("pause") => match msg.get("op").and_then(|o| o.as_str()).unwrap_or("toggle") {
            "pause" => false,
            "resume" => true,
            _ => paused,
        },
        _ => false,
    }
}

// ── Key and TLS ─────────────────────────────────────────────────────────────

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    f.write_all(bytes)
}

/// 32 random bytes as hex, kept in `bridge.key` (0600) and created if missing.
pub fn load_or_create_key(dir: &Path) -> std::io::Result<String> {
    let path = dir.join("bridge.key");
    if let Ok(k) = std::fs::read_to_string(&path) {
        let k = k.trim().to_string();
        if k.len() == 64 && k.bytes().all(|b| b.is_ascii_hexdigit()) {
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
            return Ok(k);
        }
    }
    std::fs::create_dir_all(dir)?;
    let key = random_hex()?;
    write_private(&path, key.as_bytes())?;
    Ok(key)
}

/// The self-signed certificate (and key) in `bridge-cert.pem` / `bridge-key.pem`,
/// generated on first start for `ip` and `localhost`, then reused.
pub fn load_or_create_tls(dir: &Path, ip: Ipv4Addr) -> Result<Arc<rustls::ServerConfig>> {
    use rustls_pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    let (cert_path, key_path) = (dir.join("bridge-cert.pem"), dir.join("bridge-key.pem"));
    if !cert_path.exists() || !key_path.exists() {
        std::fs::create_dir_all(dir)?;
        let ck = rcgen::generate_simple_self_signed(vec![ip.to_string(), "localhost".into()]).context("generating the Bridge certificate")?;
        write_private(&cert_path, ck.cert.pem().as_bytes())?;
        write_private(&key_path, ck.signing_key.serialize_pem().as_bytes())?;
    }
    let certs = CertificateDer::pem_slice_iter(&std::fs::read(&cert_path)?).collect::<Result<Vec<_>, _>>().context("reading bridge-cert.pem")?;
    let key = PrivateKeyDer::from_pem_slice(&std::fs::read(&key_path)?).context("reading bridge-key.pem")?;
    let cfg = rustls::ServerConfig::builder_with_protocol_versions(rustls::DEFAULT_VERSIONS)
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    Ok(Arc::new(cfg))
}

/// Compare without stopping at the first difference.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// How long a Bridge session cookie lives.
const SESSION_MS: u64 = 12 * 3600 * 1000;
const COOKIE: &str = "theos_bridge";

#[derive(Clone, Copy, PartialEq, Debug)]
enum AuthKind {
    Bearer,
    Cookie,
}

/// The key and the session ids it has handed out. Never logged.
pub struct Auth {
    key: Mutex<String>,
    /// Where the key lives; re-read when its mtime changes, which also drops every session.
    key_file: Option<(std::path::PathBuf, Mutex<Option<std::time::SystemTime>>)>,
    sessions: Mutex<HashMap<String, u64>>,
    ttl_ms: u64,
    terms: AtomicUsize,
}

impl Auth {
    pub fn new(key: String, key_file: Option<std::path::PathBuf>, ttl_ms: u64) -> Arc<Auth> {
        let key_file = key_file.map(|p| { let m = std::fs::metadata(&p).and_then(|m| m.modified()).ok(); (p, Mutex::new(m)) });
        Arc::new(Auth { key: Mutex::new(key), key_file, sessions: Mutex::new(HashMap::new()), ttl_ms, terms: AtomicUsize::new(0) })
    }

    /// Pick up a changed key file: new key, no old sessions.
    fn refresh(&self) {
        let Some((path, seen)) = &self.key_file else { return };
        let m = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        let mut seen = seen.lock().unwrap();
        if *seen == m {
            return;
        }
        *seen = m;
        if let Ok(k) = std::fs::read_to_string(path) {
            let k = k.trim().to_string();
            if k.len() == 64 && k.bytes().all(|b| b.is_ascii_hexdigit()) {
                *self.key.lock().unwrap() = k;
            }
        }
        self.sessions.lock().unwrap().clear();
    }

    fn check_key(&self, token: &str) -> bool {
        ct_eq(token.as_bytes(), self.key.lock().unwrap().as_bytes())
    }

    fn new_session(&self) -> std::io::Result<String> {
        let id = random_hex()?;
        let now = super::humaninput::now_ms();
        let mut s = self.sessions.lock().unwrap();
        s.retain(|_, t| now.saturating_sub(*t) < self.ttl_ms);
        s.insert(id.clone(), now);
        Ok(id)
    }

    fn check_session(&self, token: &str) -> bool {
        let now = super::humaninput::now_ms();
        // Constant-time over every live session: no early exit on a match.
        let mut ok = false;
        for (id, t) in self.sessions.lock().unwrap().iter() {
            ok |= ct_eq(token.as_bytes(), id.as_bytes()) && now.saturating_sub(*t) < self.ttl_ms;
        }
        ok
    }
}

fn random_hex() -> std::io::Result<String> {
    let mut raw = [0u8; 32];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut raw)?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

fn cookie_value(headers: &axum::http::HeaderMap) -> Option<String> {
    headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(&format!("{COOKIE}=")).map(String::from))
}

async fn auth(State(auth): State<Arc<Auth>>, mut req: Request, next: Next) -> Response {
    auth.refresh();
    let bearer = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| auth.check_key(t));
    let kind = if bearer {
        Some(AuthKind::Bearer)
    } else if cookie_value(req.headers()).is_some_and(|c| auth.check_session(&c)) {
        Some(AuthKind::Cookie)
    } else {
        None
    };
    let Some(kind) = kind else {
        return (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, "Bearer")], "unauthorized").into_response();
    };
    req.extensions_mut().insert(kind);
    next.run(req).await
}

/// The cockpit-plus-terminal page. A header-authenticated load also starts a session cookie.
async fn bridge_page(Extension(auth): Extension<Arc<Auth>>, Extension(kind): Extension<AuthKind>) -> Response {
    let mut resp = http::asset("bridge.html");
    if kind == AuthKind::Bearer {
        if let Ok(id) = auth.new_session() {
            let c = format!("{COOKIE}={id}; Secure; HttpOnly; SameSite=Strict; Path=/; Max-Age={}", auth.ttl_ms / 1000);
            if let Ok(v) = header::HeaderValue::from_str(&c) {
                resp.headers_mut().append(header::SET_COOKIE, v);
            }
        }
    }
    resp
}

// ── Listening ───────────────────────────────────────────────────────────────

/// The IPv4 address of a network interface, if it has one.
pub fn iface_ipv4(name: &str) -> Option<Ipv4Addr> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return None;
    }
    let mut found = None;
    let mut p = list;
    while !p.is_null() {
        let ifa = unsafe { &*p };
        if !ifa.ifa_addr.is_null() && unsafe { (*ifa.ifa_addr).sa_family } as i32 == libc::AF_INET
            && unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_bytes() == name.as_bytes()
        {
            let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
            found = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
            break;
        }
        p = ifa.ifa_next;
    }
    unsafe { libc::freeifaddrs(list) };
    found
}

/// Bind `port` on the address `lookup` finds, retrying every `every` until it
/// has one. Never falls back to another address.
pub async fn bind_listener(mut lookup: impl FnMut() -> Option<Ipv4Addr>, port: u16, every: Duration) -> TcpListener {
    loop {
        if let Some(ip) = lookup() {
            match TcpListener::bind((ip, port)).await {
                Ok(l) => return l,
                Err(e) => eprintln!("theosd: bridge: cannot bind {ip}:{port}: {e}"),
            }
        }
        tokio::time::sleep(every).await;
    }
}

/// TLS in front of a TCP listener, for `axum::serve`. Handshakes run on their
/// own tasks so a stalled client can't block the others.
pub struct TlsListener {
    rx: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    local: SocketAddr,
}

impl TlsListener {
    pub fn new(tcp: TcpListener, cfg: Arc<rustls::ServerConfig>) -> Self {
        let local = tcp.local_addr().expect("bound listener has an address");
        let (tx, rx) = mpsc::channel(64);
        let acceptor = TlsAcceptor::from(cfg);
        tokio::spawn(async move {
            loop {
                let (s, peer) = tokio::select! {
                    _ = tx.closed() => return,
                    r = tcp.accept() => match r {
                        Ok(x) => x,
                        Err(_) => { tokio::time::sleep(Duration::from_millis(50)).await; continue; }
                    },
                };
                let (acceptor, tx) = (acceptor.clone(), tx.clone());
                tokio::spawn(async move {
                    if let Ok(Ok(t)) = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(s)).await {
                        let _ = tx.send((t, peer)).await;
                    }
                });
            }
        });
        TlsListener { rx, local }
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(x) => x,
            None => std::future::pending().await,
        }
    }
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.local)
    }
}

/// The Bridge's routes: the cockpit's own (gated), the terminal page, `/term`
/// and `/eyes`, all behind the key check.
pub fn app(hub: Arc<Hub>, key: String) -> Router {
    app_with(hub, Auth::new(key, None, SESSION_MS))
}

pub fn app_with(hub: Arc<Hub>, auth_state: Arc<Auth>) -> Router {
    http::routes()
        .route("/bridge", get(bridge_page))
        .route("/term", get(term))
        .route("/eyes", get(eyes))
        .layer(Extension(Gated(true)))
        .layer(Extension(auth_state.clone()))
        .layer(axum::middleware::from_fn_with_state(auth_state, auth))
        .with_state(hub)
}

/// Run the listener: key, certificate, wait for `br0`'s address, serve.
pub async fn serve(hub: Arc<Hub>) -> Result<()> {
    let dir = crate::paths::state_dir().join("vm");
    let key = load_or_create_key(&dir).context("bridge.key")?;
    let tcp = bind_listener(|| iface_ipv4(IFACE), PORT, Duration::from_secs(5)).await;
    let addr = tcp.local_addr()?;
    let ip = match addr.ip() {
        std::net::IpAddr::V4(ip) => ip,
        std::net::IpAddr::V6(_) => anyhow::bail!("bridge bound a non-IPv4 address"),
    };
    // A broken certificate must be visible, and fixable without restarting theosd.
    let tls = loop {
        match load_or_create_tls(&dir, ip) {
            Ok(t) => break t,
            Err(e) => {
                hub.emit(Event::new("sys.warn").title("Bridge TLS setup failed").text(format!("{e:#}; retrying in 30 s")));
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        }
    };
    hub.emit(Event::new("sys.info").title("Bridge listening").text(format!("https://{addr}")));
    let auth = Auth::new(key, Some(dir.join("bridge.key")), SESSION_MS);
    axum::serve(TlsListener::new(tcp, tls), app_with(hub, auth)).await?;
    Ok(())
}

// ── The terminal ────────────────────────────────────────────────────────────

/// Who the terminal's shell runs as.
pub struct User {
    uid: libc::uid_t,
    gid: libc::gid_t,
    groups: Vec<libc::gid_t>,
    home: String,
    name: String,
}

/// The `claude` account (uid 1000), with its supplementary groups, looked up
/// before the fork so the child only makes async-signal-safe calls.
pub fn claude_user() -> Option<User> {
    let name = std::ffi::CString::new("claude").ok()?;
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let mut buf = vec![0u8; 4096];
    let rc = unsafe { libc::getpwnam_r(name.as_ptr(), &mut pw, buf.as_mut_ptr() as *mut _, buf.len(), &mut result) };
    if rc != 0 || result.is_null() {
        return None;
    }
    let (uid, gid) = (pw.pw_uid, pw.pw_gid);
    let home = unsafe { std::ffi::CStr::from_ptr(pw.pw_dir) }.to_string_lossy().into_owned();
    let mut n: libc::c_int = 64;
    let mut groups = vec![0 as libc::gid_t; n as usize];
    if unsafe { libc::getgrouplist(name.as_ptr(), gid, groups.as_mut_ptr(), &mut n) } < 0 {
        groups = vec![gid];
    } else {
        groups.truncate(n as usize);
    }
    Some(User { uid, gid, groups, home, name: "claude".into() })
}

/// A command on a pseudo-terminal. The master side is non-blocking and driven by tokio.
pub struct Pty {
    fd: AsyncFd<OwnedFd>,
    pid: libc::pid_t,
}

impl Pty {
    /// Fork/exec `argv` with a new pty as its controlling terminal (80x24 to start),
    /// dropping to `user` first when given.
    pub fn spawn(argv: &[&str], user: Option<&User>) -> std::io::Result<Pty> {
        // Every fd is close-on-exec from the moment it exists (no openpty: its slave isn't),
        // so a concurrent spawn elsewhere can never inherit a pty.
        let m = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        if m < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let master = unsafe { OwnedFd::from_raw_fd(m) };
        if unsafe { libc::grantpt(m) } != 0 || unsafe { libc::unlockpt(m) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut name = [0 as libc::c_char; 128];
        if unsafe { libc::ptsname_r(m, name.as_mut_ptr(), name.len()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let s = unsafe { libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        if s < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let slave = unsafe { OwnedFd::from_raw_fd(s) };
        let ws = libc::winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
        unsafe {
            libc::ioctl(m, libc::TIOCSWINSZ as _, &ws);
            libc::fcntl(m, libc::F_SETFL, libc::fcntl(m, libc::F_GETFL) | libc::O_NONBLOCK);
        }
        let mut cmd = std::process::Command::new(argv[0]);
        cmd.args(&argv[1..]).env_clear()
            .env("TERM", "xterm-256color")
            .env("PATH", format!("/run/wrappers/bin:/run/current-system/sw/bin:/usr/bin:/bin:{}", std::env::var("PATH").unwrap_or_default()))
            .stdin(slave.try_clone()?).stdout(slave.try_clone()?).stderr(slave);
        let drop_to = user.map(|u| (u.uid, u.gid, u.groups.clone()));
        if let Some(u) = user {
            cmd.env("HOME", &u.home).env("USER", &u.name).env("LOGNAME", &u.name);
        }
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some((uid, gid, groups)) = &drop_to {
                    if libc::setgroups(groups.len(), groups.as_ptr()) != 0 || libc::setgid(*gid) != 0 || libc::setuid(*uid) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        let pid = child.id() as libc::pid_t;
        // Reaped when it exits; nothing else waits on it.
        std::thread::spawn(move || { let mut c = child; let _ = c.wait(); });
        // SAFETY: `master` is a valid, owned, non-blocking fd, registered here once.
        let fd = unsafe { AsyncFd::register_with_interest(master, tokio::io::Interest::READABLE | tokio::io::Interest::WRITABLE)? };
        Ok(Pty { fd, pid })
    }

    /// Read output. 0 once the program has exited.
    pub async fn read(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let mut g = self.fd.readable().await?;
            match g.try_io(|f| {
                let n = unsafe { libc::read(f.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len()) };
                if n < 0 { Err(std::io::Error::last_os_error()) } else { Ok(n as usize) }
            }) {
                Ok(Ok(n)) => return Ok(n),
                Ok(Err(e)) if e.raw_os_error() == Some(libc::EIO) => return Ok(0),
                Ok(Err(e)) => return Err(e),
                Err(_) => continue,
            }
        }
    }

    pub async fn write_all(&self, mut data: &[u8]) -> std::io::Result<()> {
        while !data.is_empty() {
            let mut g = self.fd.writable().await?;
            match g.try_io(|f| {
                let n = unsafe { libc::write(f.as_raw_fd(), data.as_ptr() as *const _, data.len()) };
                if n < 0 { Err(std::io::Error::last_os_error()) } else { Ok(n as usize) }
            }) {
                Ok(Ok(n)) => data = &data[n..],
                Ok(Err(e)) => return Err(e),
                Err(_) => continue,
            }
        }
        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> std::io::Result<()> {
        let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        if unsafe { libc::ioctl(self.fd.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // The terminal went away. The child called setsid, so its pid is its process
        // group: kill the whole group (a program may ignore SIGHUP). The thread
        // started in `spawn` reaps the child.
        unsafe { libc::kill(-self.pid, libc::SIGKILL) };
    }
}

/// Terminal keystrokes reach the pty only with human hands on the real devices.
pub async fn forward_input(hub: &Hub, pty: &Pty, bytes: &[u8]) -> bool {
    if !gate(hub) {
        return false;
    }
    pty.write_all(bytes).await.is_ok()
}

/// `{"resize":[cols,rows]}`
fn parse_resize(text: &str) -> Option<(u16, u16)> {
    let v: Value = serde_json::from_str(text).ok()?;
    let r = v.get("resize")?.as_array()?;
    let (c, w) = (r.first()?.as_u64()?, r.get(1)?.as_u64()?);
    (c > 0 && w > 0 && c < 1000 && w < 1000).then_some((c as u16, w as u16))
}

/// The same attach logic as the cockpit's terminal window, as user `claude`.
fn spawn_claude_terminal() -> Result<Pty> {
    let script = crate::cli::session::attach_script("brain", "brain", "Waiting for the brain…");
    // As root, only ever run the shell as claude: never fall back to root.
    let user = if unsafe { libc::geteuid() } == 0 { Some(claude_user().context("no `claude` user")?) } else { None };
    Ok(Pty::spawn(&["sh", "-c", &script], user.as_ref())?)
}

/// At most this many terminals at once.
const MAX_TERMS: usize = 2;

struct TermSlot(Arc<Auth>);
impl Drop for TermSlot {
    fn drop(&mut self) {
        self.0.terms.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn term(State(hub): State<Arc<Hub>>, Extension(auth): Extension<Arc<Auth>>, up: WebSocketUpgrade) -> Response {
    if auth.terms.fetch_add(1, Ordering::Relaxed) >= MAX_TERMS {
        auth.terms.fetch_sub(1, Ordering::Relaxed);
        return (StatusCode::TOO_MANY_REQUESTS, "too many terminals").into_response();
    }
    let slot = TermSlot(auth);
    up.on_upgrade(move |sock| async move {
        let _slot = slot;
        term_session(hub, sock).await
    })
}

async fn term_session(hub: Arc<Hub>, mut sock: WebSocket) {
    let pty = match spawn_claude_terminal() {
        Ok(p) => p,
        Err(e) => {
            hub.emit(Event::new("sys.warn").title("Bridge terminal failed").text(format!("{e:#}")));
            let _ = sock.send(Message::Text(format!("terminal failed: {e:#}\r\n").into())).await;
            return;
        }
    };
    let mut buf = [0u8; 4096];
    loop {
        tokio::select! {
            r = pty.read(&mut buf) => match r {
                Ok(n) if n > 0 => {
                    if sock.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() { break; }
                }
                _ => break,
            },
            m = sock.recv() => match m {
                Some(Ok(Message::Text(t))) => match parse_resize(&t) {
                    Some((c, r)) => { let _ = pty.resize(c, r); }
                    None => { forward_input(&hub, &pty, t.as_bytes()).await; }
                },
                Some(Ok(Message::Binary(b))) => { forward_input(&hub, &pty, &b).await; }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }
}

// ── /eyes: held open by the Windows app; the screen-capture work uses it ────

async fn eyes(State(hub): State<Arc<Hub>>, up: WebSocketUpgrade) -> Response {
    up.on_upgrade(move |sock| eyes_session(hub, sock))
}

/// The host's end of `/eyes`: numbered requests out, replies matched back by id.
pub struct EyesLink {
    tx: mpsc::UnboundedSender<Message>,
    pending: std::sync::Mutex<std::collections::HashMap<u64, tokio::sync::oneshot::Sender<EyesResp>>>,
    next_id: std::sync::atomic::AtomicU64,
    /// The guest app answers `busy` to a second request, so the host sends one at a time.
    gate: tokio::sync::Mutex<()>,
}

/// Drops a request's pending slot however the request ends (reply, timeout, caller gone).
struct Slot<'a>(&'a EyesLink, u64);
impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.pending.lock().unwrap().remove(&self.1);
    }
}

impl EyesLink {
    pub fn new(tx: mpsc::UnboundedSender<Message>) -> Arc<Self> {
        Arc::new(EyesLink { tx, pending: Default::default(), next_id: std::sync::atomic::AtomicU64::new(1), gate: tokio::sync::Mutex::new(()) })
    }

    /// Send `req` and wait for the reply with its id (the guest's own deadline is 30 s; the
    /// caller's `timeout` should sit slightly above that).
    pub async fn request(&self, req: EyesReq, timeout: Duration) -> Result<EyesResp> {
        let _one = self.gate.lock().await;
        let id = self.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let _slot = Slot(self, id);
        let frame = serde_json::to_string(&EyesRequest { id, req })?;
        self.tx.send(Message::Text(frame.into())).map_err(|_| anyhow::anyhow!("Bridge not connected"))?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(_)) => anyhow::bail!("Bridge disconnected"),
            Err(_) => anyhow::bail!("Bridge did not answer in {}s", timeout.as_secs()),
        }
    }

    /// One text frame from the guest. A reply nobody waits for any more (late, duplicate, or an
    /// id we never sent) is dropped.
    pub fn on_frame(&self, text: &str) {
        let Ok(reply) = serde_json::from_str::<EyesReply>(text) else { return };
        if let Some(tx) = self.pending.lock().unwrap().remove(&reply.id) {
            let _ = tx.send(reply.resp);
        }
    }

    fn fail_all(&self) {
        self.pending.lock().unwrap().clear(); // dropping the senders wakes the waiters
    }
}

async fn eyes_session(hub: Arc<Hub>, mut sock: WebSocket) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let link = EyesLink::new(tx.clone());
    let old = hub.eyes.lock().unwrap().replace(link.clone());
    if old.is_some() {
        // Only one Windows app should ever be connected: a second one is worth a look.
        hub.emit(Event::new("sys.warn").title("Bridge link replaced")
            .text("A new /eyes connection replaced the existing one (Desk Companion restarted, or a second client has the key)."));
    }
    loop {
        tokio::select! {
            out = rx.recv() => match out {
                Some(m) => { if sock.send(m).await.is_err() { break; } }
                None => break,
            },
            m = sock.recv() => match m {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(Message::Text(t))) => link.on_frame(t.as_str()),
                // Pings (the app sends one every 20 s) are answered with a pong by axum itself.
                Some(Ok(_)) => {}
            },
        }
    }
    link.fail_all();
    let mut slot = hub.eyes.lock().unwrap();
    if slot.as_ref().is_some_and(|l| Arc::ptr_eq(l, &link)) {
        *slot = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::humaninput::note_human;
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn hub() -> (tempfile::TempDir, Arc<Hub>) {
        let d = tempfile::tempdir().unwrap();
        let h = Hub::new(d.path().join("journal"));
        (d, h)
    }

    async fn serve_plain(hub: Arc<Hub>, key: &str) -> std::net::SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let key = key.to_string();
        tokio::spawn(async move { let _ = axum::serve(l, app(hub, key)).await; });
        addr
    }

    async fn get(addr: std::net::SocketAddr, path: &str, auth: Option<&str>) -> String {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let auth = auth.map(|a| format!("Authorization: {a}\r\n")).unwrap_or_default();
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: bridge\r\nConnection: close\r\n{auth}\r\n").as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    fn warns(hub: &Hub) -> usize {
        hub.history(100, &["sys.warn".into()]).iter().filter(|e| e.title.contains("Bridge input without human hands") || e.text.contains("Bridge input without human hands")).count()
    }

    #[tokio::test]
    async fn rejects_without_key() {
        let (_d, hub) = hub();
        let addr = serve_plain(hub, "k3y").await;
        for path in ["/", "/api/state", "/bridge", "/ws", "/term", "/eyes", "/cockpit.js"] {
            assert!(get(addr, path, None).await.starts_with("HTTP/1.1 401"), "{path} without key");
            assert!(get(addr, path, Some("Bearer wrong")).await.starts_with("HTTP/1.1 401"), "{path} wrong key");
            assert!(get(addr, path, Some("k3y")).await.starts_with("HTTP/1.1 401"), "{path} no Bearer scheme");
        }
    }

    #[tokio::test]
    async fn accepts_with_key() {
        let (_d, hub) = hub();
        let addr = serve_plain(hub, "k3y").await;
        let r = get(addr, "/api/state", Some("Bearer k3y")).await;
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(r.contains("\"paused\""), "{r}");
        assert!(get(addr, "/", Some("Bearer k3y")).await.starts_with("HTTP/1.1 200"));
        let b = get(addr, "/bridge", Some("Bearer k3y")).await;
        assert!(b.starts_with("HTTP/1.1 200") && b.contains("xterm"), "{b}");
    }

    #[tokio::test]
    async fn binds_only_br0_addr() {
        let want = iface_ipv4("lo").expect("lo has an IPv4 address");
        let l = bind_listener(|| iface_ipv4("lo"), 0, Duration::from_millis(10)).await;
        let got = l.local_addr().unwrap();
        assert_eq!(got.ip(), std::net::IpAddr::V4(want));
        assert!(!got.ip().is_unspecified());
    }

    #[tokio::test]
    async fn waits_for_the_address_and_never_falls_back() {
        let mut calls = 0;
        let l = bind_listener(|| { calls += 1; if calls < 3 { None } else { Some(Ipv4Addr::LOCALHOST) } }, 0, Duration::from_millis(5)).await;
        assert_eq!(l.local_addr().unwrap().ip(), std::net::IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(calls, 3);
    }

    #[test]
    fn gate_drops_without_relay_input_and_debounces_the_warning() {
        let (_d, hub) = hub();
        assert!(!gate(&hub));
        assert!(!gate(&hub));
        assert_eq!(warns(&hub), 1, "one warning per 10 s");
        // Ten seconds later, another.
        hub.bridge_warn_ms.store(crate::daemon::humaninput::now_ms() - 10_001, Ordering::Relaxed);
        assert!(!gate(&hub));
        assert_eq!(warns(&hub), 2);
    }

    #[test]
    fn gate_opens_for_two_seconds_after_relay_input() {
        let (_d, hub) = hub();
        note_human(&hub, "usbrelay:kbd");
        assert!(gate(&hub));
        assert_eq!(warns(&hub), 0);
        let now = crate::daemon::humaninput::now_ms();
        hub.last_relay_human_ms.store(now - 1_900, Ordering::Relaxed);
        assert!(gate(&hub));
        hub.last_relay_human_ms.store(now - 2_500, Ordering::Relaxed);
        assert!(!gate(&hub));
    }

    #[test]
    fn evdev_input_does_not_open_the_gate() {
        let (_d, hub) = hub();
        note_human(&hub, "Keychron Keychron K2");
        note_human(&hub, "usbrelay"); // not the `usbrelay:` prefix
        assert!(hub.last_human_ms.load(Ordering::Relaxed) > 0);
        assert_eq!(hub.last_relay_human_ms.load(Ordering::Relaxed), 0);
        assert!(!gate(&hub));
    }

    #[test]
    fn which_cockpit_messages_need_hands() {
        let v = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        assert!(needs_hands(&v(r#"{"type":"answer","ask_id":1,"answer":"yes"}"#), false));
        assert!(needs_hands(&v(r#"{"type":"presence","op":"here"}"#), false));
        assert!(needs_hands(&v(r#"{"type":"presence","op":"away"}"#), false));
        assert!(needs_hands(&v(r#"{"type":"pause","op":"resume"}"#), false));
        assert!(needs_hands(&v(r#"{"type":"pause","op":"toggle"}"#), true));
        assert!(needs_hands(&v(r#"{"type":"pause"}"#), true), "toggle is the default");
        // Pause is the safe direction.
        assert!(!needs_hands(&v(r#"{"type":"pause","op":"pause"}"#), false));
        assert!(!needs_hands(&v(r#"{"type":"pause","op":"pause"}"#), true));
        assert!(!needs_hands(&v(r#"{"type":"pause","op":"toggle"}"#), false));
        // Night mode and display changes (the host's screens); only looking is free.
        assert!(needs_hands(&v(r#"{"type":"night"}"#), false));
        for op in ["apply", "keep", "revert", "identify", "capture", "", "bogus"] {
            assert!(needs_hands(&v(&format!(r#"{{"type":"displays","op":"{op}"}}"#)), false), "{op}");
        }
        assert!(needs_hands(&v(r#"{"type":"displays"}"#), false));
        assert!(!needs_hands(&v(r#"{"type":"displays","op":"query"}"#), false));
    }

    #[test]
    fn night_and_displays_are_gated_on_the_bridge() {
        use crate::daemon::http::handle_client;
        let (_d, hub) = hub();
        let kinds = ["human.night".to_string(), "human.displays".to_string()];
        handle_client(&hub, r#"{"type":"night"}"#, true);
        handle_client(&hub, r#"{"type":"displays","op":"apply","layout":{}}"#, true);
        assert!(hub.history(10, &kinds).is_empty(), "dropped without hands");
        assert_eq!(warns(&hub), 1);
        handle_client(&hub, r#"{"type":"displays","op":"query"}"#, true);
        assert_eq!(hub.history(10, &kinds).len(), 1, "query is free");
        note_human(&hub, "usbrelay:mouse");
        handle_client(&hub, r#"{"type":"night"}"#, true);
        handle_client(&hub, r#"{"type":"displays","op":"apply","layout":{}}"#, true);
        assert_eq!(hub.history(10, &kinds).len(), 3);
        // The local cockpit is untouched.
        let (_d2, local) = self::hub();
        handle_client(&local, r#"{"type":"night"}"#, false);
        assert_eq!(local.history(10, &kinds).len(), 1);
    }

    #[tokio::test]
    async fn toggle_is_resolved_once_to_pause_or_resume() {
        use crate::daemon::http::handle_client;
        let (_d, hub) = hub();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let c2 = calls.clone();
        hub.set_pause_backend(Box::new(move |op| { c2.lock().unwrap().push(op.to_string()); Ok(true) }));
        handle_client(&hub, r#"{"type":"pause","op":"toggle"}"#, true);
        assert_eq!(*calls.lock().unwrap(), vec!["pause"], "toggle while running is a pause, ungated");
        hub.paused.store(true, Ordering::Relaxed);
        handle_client(&hub, r#"{"type":"pause"}"#, true);
        assert_eq!(*calls.lock().unwrap(), vec!["pause"], "toggle while paused is a resume, gated");
        note_human(&hub, "usbrelay:kbd");
        handle_client(&hub, r#"{"type":"pause"}"#, true);
        assert_eq!(*calls.lock().unwrap(), vec!["pause", "resume"]);
    }

    #[tokio::test]
    async fn bridge_answer_is_gated_but_local_is_not() {
        use crate::daemon::http::handle_client;
        let (_d, hub) = hub();
        let h2 = hub.clone();
        let task = tokio::spawn(async move { h2.ask("Proceed?".into(), vec![], None, None).await });
        let id = loop {
            if let Some(e) = hub.open_asks().first() { break e.id; }
            tokio::task::yield_now().await;
        };
        let msg = format!(r#"{{"type":"answer","ask_id":{id},"answer":"yes"}}"#);
        handle_client(&hub, &msg, true);
        assert_eq!(hub.open_asks().len(), 1, "answer from the Bridge without hands is dropped");
        assert_eq!(warns(&hub), 1);
        note_human(&hub, "usbrelay:mouse");
        handle_client(&hub, &msg, true);
        assert!(hub.open_asks().is_empty());
        let a = task.await.unwrap().unwrap();
        assert_eq!(a["answer"], "yes");
        assert_eq!(a["by"], "bridge", "an answer from the Bridge says so");
    }

    #[tokio::test]
    async fn a_second_eyes_link_replacing_the_first_is_a_warning() {
        let (_d, hub) = hub();
        let addr = serve_plain(hub.clone(), "k3y").await;
        let _a = ws_connect(addr, "k3y").await;
        for _ in 0..100 {
            if hub.eyes.lock().unwrap().is_some() { break; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let replaced = |h: &Hub| h.history(50, &["sys.warn".into()]).iter().filter(|e| e.title.contains("Bridge link replaced")).count();
        assert_eq!(replaced(&hub), 0);
        let _b = ws_connect(addr, "k3y").await;
        for _ in 0..100 {
            if replaced(&hub) > 0 { break; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(replaced(&hub), 1);
    }

    #[tokio::test]
    async fn local_cockpit_is_never_gated() {
        use crate::daemon::http::handle_client;
        let (_d, hub) = hub();
        handle_client(&hub, r#"{"type":"presence","op":"here"}"#, false);
        assert_eq!(warns(&hub), 0);
        assert!(hub.presence()["present"].as_bool().unwrap_or(false), "{}", hub.presence());
    }

    #[tokio::test]
    async fn pause_from_the_bridge_is_always_accepted() {
        use crate::daemon::http::handle_client;
        let (_d, hub) = hub();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let c2 = calls.clone();
        hub.set_pause_backend(Box::new(move |op| { c2.lock().unwrap().push(op.to_string()); Ok(true) }));
        handle_client(&hub, r#"{"type":"pause","op":"pause"}"#, true);
        assert_eq!(warns(&hub), 0, "never gated");
        assert_eq!(*calls.lock().unwrap(), vec!["pause"]);
        // Resume without hands is refused and never reaches the backend.
        hub.paused.store(true, Ordering::Relaxed);
        handle_client(&hub, r#"{"type":"pause","op":"resume"}"#, true);
        assert_eq!(*calls.lock().unwrap(), vec!["pause"]);
        assert_eq!(warns(&hub), 1);
        note_human(&hub, "usbrelay:kbd");
        handle_client(&hub, r#"{"type":"pause","op":"resume"}"#, true);
        assert_eq!(*calls.lock().unwrap(), vec!["pause", "resume"]);
    }

    async fn read_until(pty: &Pty, needle: &str) -> String {
        let mut out = String::new();
        let mut buf = [0u8; 1024];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while !out.contains(needle) {
            let n = tokio::time::timeout_at(deadline, pty.read(&mut buf)).await.unwrap_or_else(|_| panic!("timed out, got {out:?}; child: {:?} {:?}", std::fs::read_to_string(format!("/proc/{}/stat", pty.pid)), std::fs::read_to_string(format!("/proc/{}/wchan", pty.pid)))).unwrap();
            if n == 0 { break; }
            out.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        out
    }

    #[tokio::test]
    async fn pty_runs_a_command() {
        let pty = Pty::spawn(&["sh", "-c", "echo pty-ok; sleep 2"], None).unwrap();
        assert!(read_until(&pty, "pty-ok").await.contains("pty-ok"));
    }

    #[tokio::test]
    async fn pty_resize_sets_the_window_size() {
        // The child waits for a line, so the resize always lands before it looks.
        let pty = Pty::spawn(&["sh", "-c", "read _; stty size; read _"], None).unwrap();
        pty.resize(100, 30).unwrap();
        pty.write_all(b"\n").await.unwrap();
        assert!(read_until(&pty, "30 100").await.contains("30 100"));
    }

    #[tokio::test]
    async fn dropping_a_pty_kills_a_child_that_ignores_hangup() {
        let pty = Pty::spawn(&["sh", "-c", "trap '' HUP; echo pid=$$; sleep 100 & sleep 100"], None).unwrap();
        let out = read_until(&pty, "pid=").await;
        let out = if out.contains('\n') { out } else { out + &read_until(&pty, "\n").await };
        let pid: i32 = out.split("pid=").nth(1).unwrap().trim().split_whitespace().next().unwrap().parse().unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "child is running");
        drop(pty);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(std::time::Instant::now() < deadline, "child {pid} survived the drop");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn terminal_input_needs_human_hands() {
        let (_d, hub) = hub();
        let pty = Pty::spawn(&["cat"], None).unwrap();
        assert!(!forward_input(&hub, &pty, b"nope\n").await);
        assert_eq!(warns(&hub), 1);
        note_human(&hub, "Keychron K2"); // evdev: not enough
        assert!(!forward_input(&hub, &pty, b"nope\n").await);
        note_human(&hub, "usbrelay:kbd");
        assert!(forward_input(&hub, &pty, b"hello\n").await);
        let out = read_until(&pty, "hello").await;
        assert!(out.contains("hello") && !out.contains("nope"), "{out:?}");
    }

    #[test]
    fn key_is_32_random_bytes_hex_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let k = load_or_create_key(d.path()).unwrap();
        assert_eq!(k.len(), 64);
        assert!(k.bytes().all(|b| b.is_ascii_hexdigit()));
        let p = d.path().join("bridge.key");
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(load_or_create_key(d.path()).unwrap(), k, "kept across restarts");
    }

    #[test]
    fn constant_time_compare() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
        assert!(!ct_eq(b"", b"a"));
    }

    #[tokio::test]
    async fn tls_with_the_generated_cert() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let cfg = load_or_create_tls(d.path(), Ipv4Addr::LOCALHOST).unwrap();
        for f in ["bridge-cert.pem", "bridge-key.pem"] {
            assert_eq!(std::fs::metadata(d.path().join(f)).unwrap().permissions().mode() & 0o777, 0o600, "{f}");
        }
        let (_dd, hub) = hub();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(TlsListener::new(tcp, cfg), app(hub, "k3y".into())).await; });

        let pem = std::fs::read(d.path().join("bridge-cert.pem")).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        use rustls_pki_types::{pem::PemObject, CertificateDer, ServerName};
        roots.add(CertificateDer::from_pem_slice(&pem).unwrap()).unwrap();
        let client = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
        let conn = tokio_rustls::TlsConnector::from(Arc::new(client));
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut s = conn.connect(ServerName::try_from("127.0.0.1").unwrap(), tcp).await.unwrap();
        s.write_all(b"GET /api/state HTTP/1.1\r\nHost: b\r\nConnection: close\r\nAuthorization: Bearer k3y\r\n\r\n").await.unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out).await;
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    }

    /// Raw request; returns the head of the response (until the first blank line).
    async fn raw(addr: std::net::SocketAddr, req: &str) -> String {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if tokio::time::timeout(Duration::from_secs(5), s.read(&mut b)).await.expect("response").unwrap() == 0 { break; }
            head.push(b[0]);
        }
        String::from_utf8_lossy(&head).into_owned()
    }

    fn ws_upgrade(path: &str, extra: &str) -> String {
        format!("GET {path} HTTP/1.1\r\nHost: bridge\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{extra}\r\n")
    }

    fn set_cookie(head: &str) -> Option<String> {
        head.lines().find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
            .map(|l| l.split_once(':').unwrap().1.trim().to_string())
    }

    #[tokio::test]
    async fn session_cookie_is_issued_only_after_header_auth_and_opens_the_websocket() {
        let (_d, hub) = hub();
        let addr = serve_plain(hub, "k3y").await;
        // No credentials: no cookie, and a websocket upgrade is refused.
        let r = raw(addr, "GET /bridge HTTP/1.1\r\nHost: b\r\nConnection: close\r\n\r\n").await;
        assert!(r.starts_with("HTTP/1.1 401") && set_cookie(&r).is_none(), "{r}");
        assert!(raw(addr, &ws_upgrade("/ws", "")).await.starts_with("HTTP/1.1 401"));
        assert!(raw(addr, &ws_upgrade("/ws", "Cookie: theos_bridge=guess\r\n")).await.starts_with("HTTP/1.1 401"));
        // Header-authenticated /bridge issues the cookie.
        let r = raw(addr, "GET /bridge HTTP/1.1\r\nHost: b\r\nAuthorization: Bearer k3y\r\nConnection: close\r\n\r\n").await;
        let c = set_cookie(&r).expect("cookie issued");
        for flag in ["Secure", "HttpOnly", "SameSite=Strict", "Path=/"] {
            assert!(c.contains(flag), "{c}");
        }
        let (name, value) = c.split(';').next().unwrap().split_once('=').unwrap();
        assert_eq!(name, "theos_bridge");
        assert_eq!(value.len(), 64);
        // The cookie alone opens the upgrade (101) and the API, and is not re-issued.
        let cookie = format!("Cookie: theos_bridge={value}\r\n");
        assert!(raw(addr, &ws_upgrade("/ws", &cookie)).await.starts_with("HTTP/1.1 101"));
        let r = raw(addr, &format!("GET /bridge HTTP/1.1\r\nHost: b\r\n{cookie}Connection: close\r\n\r\n")).await;
        assert!(r.starts_with("HTTP/1.1 200") && set_cookie(&r).is_none(), "{r}");
    }

    #[tokio::test]
    async fn expired_session_cookie_is_refused() {
        let (_d, hub) = hub();
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(l, app_with(hub, Auth::new("k3y".into(), None, 150))).await; });
        let r = raw(addr, "GET /bridge HTTP/1.1\r\nHost: b\r\nAuthorization: Bearer k3y\r\nConnection: close\r\n\r\n").await;
        let c = set_cookie(&r).unwrap();
        let value = c.split(';').next().unwrap().split_once('=').unwrap().1.to_string();
        let ws = ws_upgrade("/ws", &format!("Cookie: theos_bridge={value}\r\n"));
        assert!(raw(addr, &ws).await.starts_with("HTTP/1.1 101"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(raw(addr, &ws).await.starts_with("HTTP/1.1 401"), "expired");
    }

    #[tokio::test]
    async fn changing_the_key_file_drops_every_session() {
        let (_d, hub) = hub();
        let dir = tempfile::tempdir().unwrap();
        let key1 = load_or_create_key(dir.path()).unwrap();
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let auth = Auth::new(key1.clone(), Some(dir.path().join("bridge.key")), SESSION_MS);
        tokio::spawn(async move { let _ = axum::serve(l, app_with(hub, auth)).await; });
        let r = raw(addr, &format!("GET /bridge HTTP/1.1\r\nHost: b\r\nAuthorization: Bearer {key1}\r\nConnection: close\r\n\r\n")).await;
        let value = set_cookie(&r).unwrap().split(';').next().unwrap().split_once('=').unwrap().1.to_string();
        let ws = ws_upgrade("/ws", &format!("Cookie: theos_bridge={value}\r\n"));
        assert!(raw(addr, &ws).await.starts_with("HTTP/1.1 101"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let key2 = "ab".repeat(32);
        std::fs::write(dir.path().join("bridge.key"), &key2).unwrap();
        assert!(raw(addr, &ws).await.starts_with("HTTP/1.1 401"), "old session dropped");
        assert!(raw(addr, &format!("GET /api/state HTTP/1.1\r\nHost: b\r\nAuthorization: Bearer {key2}\r\nConnection: close\r\n\r\n")).await.starts_with("HTTP/1.1 200"));
    }

    // ── /eyes ────────────────────────────────────────────────────────────────

    fn link() -> (Arc<EyesLink>, mpsc::UnboundedReceiver<Message>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (EyesLink::new(tx), rx)
    }

    fn sent_id(m: Message) -> u64 {
        let Message::Text(t) = m else { panic!("not text") };
        serde_json::from_str::<EyesRequest>(t.as_str()).unwrap().id
    }

    fn reply(id: u64, resp: EyesResp) -> String {
        serde_json::to_string(&EyesReply { id, resp }).unwrap()
    }

    #[tokio::test]
    async fn eyes_replies_are_matched_by_id_and_late_ones_dropped() {
        let (l, mut rx) = link();
        // A reply for an id never sent is ignored; the real one still resolves the request.
        let l2 = l.clone();
        let t = tokio::spawn(async move { l2.request(EyesReq::Cursor, Duration::from_secs(5)).await });
        let id1 = sent_id(rx.recv().await.unwrap());
        l.on_frame(&reply(id1 + 100, EyesResp::Cursor { x: 9, y: 9 }));
        l.on_frame("not json at all");
        assert!(!t.is_finished());
        l.on_frame(&reply(id1, EyesResp::Cursor { x: 1, y: 2 }));
        assert_eq!(t.await.unwrap().unwrap(), EyesResp::Cursor { x: 1, y: 2 });
        // A request that times out frees its slot; its late reply must not answer the next request.
        let e = l.request(EyesReq::Cursor, Duration::from_millis(30)).await.unwrap_err().to_string();
        assert!(e.contains("did not answer"), "{e}");
        let id2 = sent_id(rx.recv().await.unwrap());
        assert!(l.pending.lock().unwrap().is_empty());
        let l2 = l.clone();
        let t = tokio::spawn(async move { l2.request(EyesReq::Cursor, Duration::from_secs(5)).await });
        let id3 = sent_id(rx.recv().await.unwrap());
        assert_ne!(id2, id3);
        l.on_frame(&reply(id2, EyesResp::Err("stale".into()))); // late reply for the old id: dropped
        l.on_frame(&reply(id3, EyesResp::Ok));
        assert_eq!(t.await.unwrap().unwrap(), EyesResp::Ok);
    }

    #[tokio::test]
    async fn eyes_sends_one_request_at_a_time() {
        let (l, mut rx) = link();
        let (a, b) = (l.clone(), l.clone());
        let t1 = tokio::spawn(async move { a.request(EyesReq::Cursor, Duration::from_secs(5)).await });
        let id1 = sent_id(rx.recv().await.unwrap());
        let t2 = tokio::spawn(async move { b.request(EyesReq::Cursor, Duration::from_secs(5)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(rx.try_recv().is_err(), "second request waits for the first");
        l.on_frame(&reply(id1, EyesResp::Ok));
        t1.await.unwrap().unwrap();
        let id2 = sent_id(rx.recv().await.unwrap());
        l.on_frame(&reply(id2, EyesResp::Ok));
        t2.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn eyes_disconnect_fails_waiters() {
        let (l, mut rx) = link();
        let l2 = l.clone();
        let t = tokio::spawn(async move { l2.request(EyesReq::Cursor, Duration::from_secs(5)).await });
        rx.recv().await.unwrap();
        l.fail_all();
        assert!(t.await.unwrap().unwrap_err().to_string().contains("disconnected"));
    }

    /// A minimal websocket client: handshake, then masked frames.
    async fn ws_connect(addr: std::net::SocketAddr, key: &str) -> TcpStream {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(format!("GET /eyes HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(s.read_u8().await.unwrap());
        }
        assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 101"), "{}", String::from_utf8_lossy(&head));
        s
    }
    async fn ws_send(s: &mut TcpStream, opcode: u8, payload: &[u8]) {
        assert!(payload.len() < 126);
        let mask = [1u8, 2, 3, 4];
        let mut f = vec![0x80 | opcode, 0x80 | payload.len() as u8];
        f.extend(mask);
        f.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        s.write_all(&f).await.unwrap();
    }
    async fn ws_recv(s: &mut TcpStream) -> (u8, Vec<u8>) {
        let b0 = s.read_u8().await.unwrap();
        let mut len = (s.read_u8().await.unwrap() & 0x7f) as usize;
        if len == 126 { len = s.read_u16().await.unwrap() as usize; }
        let mut p = vec![0; len];
        s.read_exact(&mut p).await.unwrap();
        (b0 & 0x0f, p)
    }

    #[tokio::test]
    async fn eyes_websocket_round_trip_and_ping_is_answered() {
        let (_d, hub) = hub();
        let addr = serve_plain(hub.clone(), "k3y").await;
        let mut ws = ws_connect(addr, "k3y").await;
        let h = hub.clone();
        let t = tokio::spawn(async move { h.eyes_request(EyesReq::Cursor, Duration::from_secs(5)).await });
        let (op, p) = tokio::time::timeout(Duration::from_secs(5), ws_recv(&mut ws)).await.unwrap();
        assert_eq!(op, 1);
        let id = serde_json::from_slice::<EyesRequest>(&p).unwrap().id;
        // The app's keepalive ping gets a pong with the same payload, even mid-request.
        ws_send(&mut ws, 9, b"hi").await;
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), ws_recv(&mut ws)).await.unwrap(), (10, b"hi".to_vec()));
        ws_send(&mut ws, 1, reply(id, EyesResp::Cursor { x: 3, y: 4 }).as_bytes()).await;
        assert_eq!(t.await.unwrap().unwrap(), EyesResp::Cursor { x: 3, y: 4 });
        // Closing the socket clears the link.
        drop(ws);
        for _ in 0..100 {
            if hub.eyes.lock().unwrap().is_none() { break; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(hub.eyes_request(EyesReq::Cursor, Duration::from_secs(1)).await.unwrap_err().to_string(), "Bridge not connected");
    }
}
