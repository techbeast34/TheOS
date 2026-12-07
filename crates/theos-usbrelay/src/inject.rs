//! Control socket and human-like timing for Claude's injected input.
//!
//! The socket speaks JSON lines; every request gets one `{"ok":true}` or
//! `{"ok":false,"error":...}` line. The driver turns a request into a series
//! of [`Cmd`]s for the relay, which merges them into the real device's stream.
//! Which keys exist, what the human holds and which endpoint is used is all
//! the relay's business; this file only decides what to press and when.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{mpsc, oneshot, watch, Mutex};

use crate::relay::{Cmd, Inject, CANCELLED};

/// How long a key stays down, in ms (uniform).
pub const HOLD_MS: (u64, u64) = (40, 90);
/// Pause between keystrokes, in ms (uniform).
pub const GAP_MS: (u64, u64) = (70, 160);

const LSHIFT: u8 = 0xE1;
const ESC: u8 = 0x29;
const MAX_SCROLL: i32 = 1000;
const MAX_TEXT: usize = 10_000;

/// xorshift64*: small, seedable, good enough for jitter.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn from_clock() -> Rng {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
        Rng::new(t ^ (std::process::id() as u64) << 32)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// Uniform duration in `[lo, hi]` ms, microsecond resolution.
    pub fn between(&mut self, (lo, hi): (u64, u64)) -> Duration {
        let (lo, hi) = (lo * 1000, hi * 1000);
        Duration::from_micros(lo + self.next() % (hi - lo + 1))
    }
}

/// HID usage id for a key name (case-insensitive).
pub fn key_usage(name: &str) -> Option<u8> {
    let n = name.to_ascii_lowercase();
    let b = n.as_bytes();
    if b.len() == 1 {
        match b[0] {
            c @ b'a'..=b'z' => return Some(0x04 + (c - b'a')),
            c @ b'1'..=b'9' => return Some(0x1E + (c - b'1')),
            b'0' => return Some(0x27),
            _ => {}
        }
    }
    if let Some(f) = n.strip_prefix('f').and_then(|d| d.parse::<u8>().ok()) {
        if (1..=12).contains(&f) {
            return Some(0x3A + f - 1);
        }
    }
    Some(match n.as_str() {
        "enter" | "return" => 0x28,
        "esc" | "escape" => ESC,
        "backspace" => 0x2A,
        "tab" => 0x2B,
        "space" => 0x2C,
        "minus" => 0x2D,
        "equal" => 0x2E,
        "lbracket" => 0x2F,
        "rbracket" => 0x30,
        "backslash" => 0x31,
        "semicolon" => 0x33,
        "quote" => 0x34,
        "grave" => 0x35,
        "comma" => 0x36,
        "period" => 0x37,
        "slash" => 0x38,
        "capslock" => 0x39,
        "printscreen" => 0x46,
        "insert" => 0x49,
        "home" => 0x4A,
        "pageup" => 0x4B,
        "delete" | "del" => 0x4C,
        "end" => 0x4D,
        "pagedown" => 0x4E,
        "right" => 0x4F,
        "left" => 0x50,
        "down" => 0x51,
        "up" => 0x52,
        "ctrl" | "control" | "lctrl" => 0xE0,
        "shift" | "lshift" => LSHIFT,
        "alt" | "lalt" => 0xE2,
        "gui" | "super" | "win" | "meta" | "lgui" => 0xE3,
        "rctrl" => 0xE4,
        "rshift" => 0xE5,
        "ralt" | "altgr" => 0xE6,
        "rgui" => 0xE7,
        _ => return None,
    })
}

/// US-layout key for a character: (usage, needs shift).
pub fn char_usage(c: char) -> Option<(u8, bool)> {
    Some(match c {
        'a'..='z' => (0x04 + (c as u8 - b'a'), false),
        'A'..='Z' => (0x04 + (c as u8 - b'A'), true),
        '1'..='9' => (0x1E + (c as u8 - b'1'), false),
        '0' => (0x27, false),
        '!' => (0x1E, true),
        '@' => (0x1F, true),
        '#' => (0x20, true),
        '$' => (0x21, true),
        '%' => (0x22, true),
        '^' => (0x23, true),
        '&' => (0x24, true),
        '*' => (0x25, true),
        '(' => (0x26, true),
        ')' => (0x27, true),
        '\n' => (0x28, false),
        '\t' => (0x2B, false),
        ' ' => (0x2C, false),
        '-' => (0x2D, false),
        '_' => (0x2D, true),
        '=' => (0x2E, false),
        '+' => (0x2E, true),
        '[' => (0x2F, false),
        '{' => (0x2F, true),
        ']' => (0x30, false),
        '}' => (0x30, true),
        '\\' => (0x31, false),
        '|' => (0x31, true),
        ';' => (0x33, false),
        ':' => (0x33, true),
        '\'' => (0x34, false),
        '"' => (0x34, true),
        '`' => (0x35, false),
        '~' => (0x35, true),
        ',' => (0x36, false),
        '<' => (0x36, true),
        '.' => (0x37, false),
        '>' => (0x37, true),
        '/' => (0x38, false),
        '?' => (0x38, true),
        _ => return None,
    })
}

fn button_bit(name: &str) -> Option<u8> {
    Some(match name {
        "left" => 0,
        "right" => 1,
        "middle" => 2,
        "back" => 3,
        "forward" => 4,
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Req {
    Chord(Vec<u8>),
    Text(String),
    Move(i32, i32),
    Button(u8, String),
    Scroll(i32),
}

/// Parse one request line.
pub fn parse_request(line: &str) -> Result<Req, String> {
    let v: Value = serde_json::from_str(line).map_err(|e| format!("bad json: {e}"))?;
    if let Some(k) = v.get("keys") {
        let arr = k.as_array().ok_or("keys must be an array of names")?;
        let mut out = Vec::new();
        for n in arr {
            let n = n.as_str().ok_or("keys must be strings")?;
            out.push(key_usage(n).ok_or_else(|| format!("unknown key {n:?}"))?);
        }
        if out.is_empty() {
            return Err("keys is empty".into());
        }
        return Ok(Req::Chord(out));
    }
    if let Some(t) = v.get("text") {
        let t = t.as_str().ok_or("text must be a string")?;
        if t.chars().count() > MAX_TEXT {
            return Err("text too long".into());
        }
        return Ok(Req::Text(t.to_string()));
    }
    if let Some(m) = v.get("move") {
        let a = m.as_array().filter(|a| a.len() == 2).ok_or("move must be [dx,dy]")?;
        let n = |x: &Value| x.as_i64().and_then(|n| i32::try_from(n).ok()).ok_or("move values must be integers");
        return Ok(Req::Move(n(&a[0])?, n(&a[1])?));
    }
    if let Some(b) = v.get("button") {
        let name = b.as_str().ok_or("button must be a name")?;
        let bit = button_bit(name).ok_or_else(|| format!("unknown button {name:?}"))?;
        let act = v.get("action").and_then(Value::as_str).unwrap_or("click");
        if !matches!(act, "click" | "down" | "up") {
            return Err(format!("unknown action {act:?}"));
        }
        return Ok(Req::Button(bit, act.to_string()));
    }
    if let Some(s) = v.get("scroll") {
        let n = s.as_i64().and_then(|n| i32::try_from(n).ok()).ok_or("scroll must be an integer")?;
        if n.abs() > MAX_SCROLL {
            return Err("scroll too large".into());
        }
        return Ok(Req::Scroll(n));
    }
    Err("unknown command".into())
}

/// Turns requests into timed [`Cmd`]s. One per relay; requests run one at a time.
pub struct Driver {
    tx: mpsc::Sender<Inject>,
    rng: Rng,
    buttons: u8,
    /// The relay's cancel epoch (bumped on every real human report).
    cancel: Option<watch::Receiver<u64>>,
    /// The epoch the running request began at.
    epoch: Option<u64>,
}

impl Driver {
    pub fn new(tx: mpsc::Sender<Inject>, rng: Rng) -> Driver {
        Driver { tx, rng, buttons: 0, cancel: None, epoch: None }
    }

    /// Stop a request as soon as a human touches the device: its later
    /// commands are refused by the relay, and its waits end early.
    pub fn cancel_on(mut self, rx: watch::Receiver<u64>) -> Driver {
        self.cancel = Some(rx);
        self
    }

    async fn send(&mut self, cmd: Cmd) -> Result<(), String> {
        let (r, rx) = oneshot::channel();
        self.tx.send(Inject { cmd, reply: Some(r), epoch: self.epoch }).await.map_err(|_| "relay is gone")?;
        rx.await.map_err(|_| "relay is gone")?
    }

    /// Sleep `d`, or fail at once with [`CANCELLED`] when a human takes over.
    async fn wait(&mut self, d: Duration) -> Result<(), String> {
        let (Some(rx), Some(e)) = (self.cancel.as_mut(), self.epoch) else {
            tokio::time::sleep(d).await;
            return Ok(());
        };
        tokio::select! {
            _ = tokio::time::sleep(d) => Ok(()),
            _ = rx.wait_for(|v| *v != e) => Err(CANCELLED.into()),
        }
    }

    async fn hold(&mut self) -> Result<(), String> {
        let d = self.rng.between(HOLD_MS);
        self.wait(d).await
    }

    /// Press `keys` in order, hold, release in reverse.
    async fn chord(&mut self, keys: &[u8]) -> Result<(), String> {
        let all: BTreeSet<u8> = keys.iter().copied().collect();
        if all.contains(&ESC) && (all.contains(&0xE3) || all.contains(&0xE7)) {
            return Err("refused: the pause chord (Super+Escape) is never injected".into());
        }
        let mut set = BTreeSet::new();
        let mut res = Ok(());
        for k in keys {
            set.insert(*k);
            res = self.send(Cmd::Keys(set.clone())).await;
            if res.is_ok() {
                res = self.hold().await;
            }
            if res.is_err() {
                break;
            }
        }
        if res.is_ok() {
            for (i, k) in keys.iter().enumerate().rev() {
                set.remove(k);
                res = self.send(Cmd::Keys(set.clone())).await;
                if res.is_err() {
                    break;
                }
                if i > 0 {
                    res = self.hold().await;
                    if res.is_err() {
                        break;
                    }
                }
            }
        }
        if res.is_err() {
            let _ = self.send(Cmd::Keys(BTreeSet::new())).await; // never leave a key down
        }
        res
    }

    async fn mouse(&mut self, dx: i32, dy: i32, wheel: i8) -> Result<(), String> {
        let buttons = self.buttons;
        self.send(Cmd::Mouse { buttons, dx, dy, wheel }).await
    }

    pub async fn run(&mut self, req: Req) -> Result<(), String> {
        self.epoch = self.cancel.as_ref().map(|rx| *rx.borrow());
        let r = self.run_req(req).await;
        if matches!(&r, Err(e) if e == CANCELLED) {
            self.buttons = 0; // the relay released them
        }
        r
    }

    async fn run_req(&mut self, req: Req) -> Result<(), String> {
        match req {
            Req::Chord(k) => self.chord(&k).await,
            Req::Text(t) => {
                let mut first = true;
                for c in t.chars() {
                    let (u, shift) = char_usage(c).ok_or_else(|| format!("cannot type {c:?}"))?;
                    if !first {
                        let g = self.rng.between(GAP_MS);
                        self.wait(g).await?;
                    }
                    first = false;
                    if shift {
                        self.chord(&[LSHIFT, u]).await?;
                    } else {
                        self.chord(&[u]).await?;
                    }
                }
                Ok(())
            }
            Req::Move(dx, dy) => self.mouse(dx, dy, 0).await,
            Req::Button(bit, act) => {
                let m = 1u8 << bit;
                if act != "up" {
                    self.buttons |= m;
                    self.mouse(0, 0, 0).await?;
                }
                if act == "click" {
                    if let Err(e) = self.hold().await {
                        self.buttons &= !m;
                        let _ = self.mouse(0, 0, 0).await; // refused when cancelled: the relay already released it
                        return Err(e);
                    }
                }
                if act != "down" {
                    self.buttons &= !m;
                    self.mouse(0, 0, 0).await?;
                }
                Ok(())
            }
            Req::Scroll(n) => {
                let w: i8 = if n >= 0 { 1 } else { -1 };
                for i in 0..n.abs() {
                    if i > 0 {
                        self.hold().await?;
                    }
                    self.mouse(0, 0, w).await?;
                }
                Ok(())
            }
        }
    }
}

/// Create the control socket: parent dir made, a stale socket file removed.
pub fn bind_control(path: &Path, group: Option<&str>) -> Result<UnixListener> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let _ = std::fs::remove_file(path);
    let l = UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    use std::os::unix::fs::PermissionsExt;
    if let Some(g) = group {
        let c = std::ffi::CString::new(g).context("group name")?;
        let gr = unsafe { libc::getgrnam(c.as_ptr()) };
        anyhow::ensure!(!gr.is_null(), "unknown group {g:?}");
        let gid = unsafe { (*gr).gr_gid };
        let p = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).context("path")?;
        anyhow::ensure!(unsafe { libc::chown(p.as_ptr(), u32::MAX, gid) } == 0, "chown {}: {}", path.display(), std::io::Error::last_os_error());
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
    Ok(l)
}

/// Serve requests until the process ends.
pub async fn serve_control(listener: UnixListener, driver: Arc<Mutex<Driver>>) -> Result<()> {
    loop {
        let (conn, _) = listener.accept().await?;
        let driver = driver.clone();
        tokio::spawn(async move {
            let (r, mut w) = conn.into_split();
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let res = match parse_request(&line) {
                    Ok(req) => driver.lock().await.run(req).await,
                    Err(e) => Err(e),
                };
                let out = match res {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => json!({"ok": false, "error": e}),
                };
                if w.write_all(format!("{out}\n").as_bytes()).await.is_err() {
                    break;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    /// A fake relay: records (time, cmd), answers with `answer`.
    fn fake(answer: Result<(), String>) -> (mpsc::Sender<Inject>, Arc<std::sync::Mutex<Vec<(Instant, Cmd)>>>) {
        let (tx, mut rx) = mpsc::channel::<Inject>(16);
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let l = log.clone();
        tokio::spawn(async move {
            while let Some(i) = rx.recv().await {
                l.lock().unwrap().push((Instant::now(), i.cmd));
                if let Some(r) = i.reply {
                    let _ = r.send(answer.clone());
                }
            }
        });
        (tx, log)
    }

    fn set(k: &[u8]) -> Cmd {
        Cmd::Keys(k.iter().copied().collect())
    }

    #[tokio::test(start_paused = true)]
    async fn text_timing_within_bounds() {
        for seed in [1u64, 7, 42, 0xDEAD_BEEF] {
            let (tx, log) = fake(Ok(()));
            let mut d = Driver::new(tx, Rng::new(seed));
            d.run(Req::Text("hello world".into())).await.unwrap();
            let log = log.lock().unwrap();
            assert_eq!(log.len(), 22);
            for (i, w) in log.windows(2).enumerate() {
                let dt = w[1].0 - w[0].0;
                if i % 2 == 0 {
                    assert!((Duration::from_millis(40)..=Duration::from_millis(90)).contains(&dt), "hold {dt:?}");
                } else {
                    assert!((Duration::from_millis(70)..=Duration::from_millis(160)).contains(&dt), "gap {dt:?}");
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn timing_is_seeded_and_jittered() {
        let run = |seed| async move {
            let (tx, log) = fake(Ok(()));
            let mut d = Driver::new(tx, Rng::new(seed));
            d.run(Req::Text("abcdef".into())).await.unwrap();
            let l = log.lock().unwrap();
            l.windows(2).map(|w| w[1].0 - w[0].0).collect::<Vec<_>>()
        };
        let (a, b, c) = (run(5).await, run(5).await, run(6).await);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.iter().collect::<std::collections::BTreeSet<_>>().len() > 5);
    }

    #[tokio::test(start_paused = true)]
    async fn chord_presses_in_order_releases_in_reverse() {
        let (tx, log) = fake(Ok(()));
        let mut d = Driver::new(tx, Rng::new(1));
        d.run(parse_request(r#"{"keys":["ctrl","shift","l"]}"#).unwrap()).await.unwrap();
        let cmds: Vec<Cmd> = log.lock().unwrap().iter().map(|e| e.1.clone()).collect();
        assert_eq!(cmds, vec![set(&[0xE0]), set(&[0xE0, 0xE1]), set(&[0xE0, 0xE1, 0x0F]), set(&[0xE0, 0xE1]), set(&[0xE0]), set(&[])]);
    }

    #[tokio::test(start_paused = true)]
    async fn text_uses_shift_for_capitals() {
        let (tx, log) = fake(Ok(()));
        let mut d = Driver::new(tx, Rng::new(1));
        d.run(Req::Text("A!".into())).await.unwrap();
        let cmds: Vec<Cmd> = log.lock().unwrap().iter().map(|e| e.1.clone()).collect();
        assert_eq!(cmds[..3], [set(&[0xE1]), set(&[0xE1, 0x04]), set(&[0xE1])]);
        assert_eq!(cmds[3], set(&[]));
        assert_eq!(cmds[5], set(&[0xE1, 0x1E]));
    }

    #[tokio::test(start_paused = true)]
    async fn pause_chord_refused_before_anything_is_sent() {
        let (tx, log) = fake(Ok(()));
        let mut d = Driver::new(tx, Rng::new(1));
        assert!(d.run(Req::Chord(vec![0xE3, 0x29])).await.unwrap_err().contains("pause"));
        assert!(d.run(Req::Chord(vec![0xE7, 0x04, 0x29])).await.unwrap_err().contains("pause"));
        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn error_mid_chord_releases() {
        let (tx, mut rx) = mpsc::channel::<Inject>(4);
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let s = seen.clone();
        tokio::spawn(async move {
            let mut n = 0;
            while let Some(i) = rx.recv().await {
                n += 1;
                s.lock().unwrap().push(i.cmd);
                let _ = i.reply.unwrap().send(if n == 2 { Err("boom".into()) } else { Ok(()) });
            }
        });
        let mut d = Driver::new(tx, Rng::new(1));
        assert_eq!(d.run(Req::Chord(vec![0xE0, 0x0F])).await.unwrap_err(), "boom");
        assert_eq!(seen.lock().unwrap().last(), Some(&set(&[])));
    }

    #[tokio::test(start_paused = true)]
    async fn mouse_requests() {
        let (tx, log) = fake(Ok(()));
        let mut d = Driver::new(tx, Rng::new(1));
        d.run(parse_request(r#"{"move":[5,-6]}"#).unwrap()).await.unwrap();
        d.run(parse_request(r#"{"button":"left","action":"down"}"#).unwrap()).await.unwrap();
        d.run(Req::Move(1, 1)).await.unwrap(); // drag keeps the button
        d.run(parse_request(r#"{"button":"left","action":"up"}"#).unwrap()).await.unwrap();
        d.run(parse_request(r#"{"button":"right","action":"click"}"#).unwrap()).await.unwrap();
        d.run(parse_request(r#"{"scroll":-2}"#).unwrap()).await.unwrap();
        let m = |buttons, dx, dy, wheel| Cmd::Mouse { buttons, dx, dy, wheel };
        let cmds: Vec<Cmd> = log.lock().unwrap().iter().map(|e| e.1.clone()).collect();
        assert_eq!(
            cmds,
            vec![m(0, 5, -6, 0), m(1, 0, 0, 0), m(1, 1, 1, 0), m(0, 0, 0, 0), m(2, 0, 0, 0), m(0, 0, 0, 0), m(0, 0, 0, -1), m(0, 0, 0, -1)]
        );
    }

    #[test]
    fn requests_parse_and_reject() {
        assert_eq!(parse_request(r#"{"keys":["ctrl","l"]}"#), Ok(Req::Chord(vec![0xE0, 0x0F])));
        assert_eq!(parse_request(r#"{"text":"hi"}"#), Ok(Req::Text("hi".into())));
        assert_eq!(parse_request(r#"{"button":"middle"}"#), Ok(Req::Button(2, "click".into())));
        assert!(parse_request(r#"{"keys":["nope"]}"#).is_err());
        assert!(parse_request(r#"{"keys":[]}"#).is_err());
        assert!(parse_request(r#"{"move":[1]}"#).is_err());
        assert!(parse_request(r#"{"button":"left","action":"x"}"#).is_err());
        assert!(parse_request(r#"{"scroll":100000}"#).is_err());
        assert!(parse_request("nonsense").is_err());
        assert!(parse_request("{}").is_err());
        for c in " ~!azAZ09{}|\n".chars() {
            assert!(char_usage(c).is_some(), "{c:?}");
        }
        assert!(char_usage('é').is_none());
    }

    #[tokio::test]
    async fn control_socket_answers_each_line() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("run/theos/kbd.ctl");
        // stale file from a crashed run is replaced, parent dir is created
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"stale").unwrap();
        let l = bind_control(&path, None).unwrap();
        let (tx, log) = fake(Err("not injectable".into()));
        let d = Arc::new(Mutex::new(Driver::new(tx, Rng::new(1))));
        tokio::spawn(serve_control(l, d));
        let mut c = tokio::net::UnixStream::connect(&path).await.unwrap();
        c.write_all(b"{\"move\":[1,2]}\nnot json\n").await.unwrap();
        let mut lines = BufReader::new(c).lines();
        let a: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(a, json!({"ok": false, "error": "not injectable"}));
        let b: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(b["ok"], json!(false));
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn control_socket_mode_is_0660() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("m.ctl");
        let _l = bind_control(&path, None).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o660);
        assert!(bind_control(&t.path().join("n.ctl"), Some("no-such-group-xyz")).is_err());
    }

    #[tokio::test]
    async fn control_socket_ok_reply() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("a.ctl");
        let l = bind_control(&path, None).unwrap();
        let (tx, _log) = fake(Ok(()));
        tokio::spawn(serve_control(l, Arc::new(Mutex::new(Driver::new(tx, Rng::new(1))))));
        let mut c = tokio::net::UnixStream::connect(&path).await.unwrap();
        c.write_all(b"{\"move\":[1,2]}\n").await.unwrap();
        let line = BufReader::new(c).lines().next_line().await.unwrap().unwrap();
        assert_eq!(line, r#"{"ok":true}"#);
    }
}
