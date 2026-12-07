//! Claude's eyes and hands for the Windows VM.
//!
//! * Eyes: `theos vm shot|ui|invoke` ask theosd, which asks the Windows Bridge app over `/eyes`.
//! * Hands: `theos input --vm …` writes JSON lines to the usbrelay control sockets, which inject
//!   into the real keyboard's and mouse's report streams (so a human's hands always win).
//! * `theos vm dump|pcap`: capture from outside the guest (QMP memory dump, passive tcpdump).
//!
//! Everything that touches the machine goes through [`Io`] or an injected function, so the tests
//! use fakes only.

use crate::cli::desktop::{InputCmd, HUMAN_GRACE_MS};
use crate::cli::Out;
use crate::event::Event;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use crate::client::{emit, Bus};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;
use theos_bridge_proto::{EyesReq, EyesResp};

/// The relays' names in `/etc/theos/vm-windows.json` `usb[].name`.
pub const KEYBOARD: &str = "keyboard";
pub const MOUSE: &str = "mouse";

/// What `--vm` input needs from the outside world.
pub trait Io {
    /// Ms since a human last touched the real keyboard or mouse (None: never seen / daemon down).
    fn human_idle_ms(&mut self) -> Option<u64>;
    /// The guest's cursor in virtual-screen pixels (Bridge `Cursor`).
    fn cursor(&mut self) -> Result<(i32, i32)>;
    /// One JSON-lines command to the relay named `name`; Err carries the relay's error.
    fn relay(&mut self, name: &str, cmd: &Value) -> Result<()>;
    /// Exe name of the guest's foreground window, if known.
    fn foreground(&mut self) -> Option<String>;
    fn emit(&mut self, ev: Event);
}

pub struct Cfg {
    pub keyboard: String,
    pub mouse: String,
    pub online_games: Vec<String>,
}

/// The pointer must land within this many px of the target (both axes) before a click.
const AIM_TOLERANCE: i32 = 1;
/// At most this many corrective moves.
const AIM_MOVES: usize = 5;

fn action_name(cmd: &InputCmd) -> &'static str {
    match cmd {
        InputCmd::Type { .. } => "type",
        InputCmd::Key { .. } => "key",
        InputCmd::Move { .. } => "move",
        InputCmd::Click { .. } => "click",
        InputCmd::Scroll { .. } => "scroll",
    }
}

fn blocked(io: &mut dyn Io, action: &str, why: String, data: Value) {
    io.emit(Event::new("act.input.blocked").title("input stopped").text(format!("vm {action}: {why}")).data(data));
}

/// Move the guest's pointer onto (x, y) by relative moves through the mouse relay. The guest's
/// pointer acceleration is unknown (and not linear), so each round measures how far the last move
/// really went and scales the next one by that gain. Gives up (no click) after [`AIM_MOVES`].
fn aim(io: &mut dyn Io, cfg: &Cfg, action: &str, x: i32, y: i32) -> Result<(i32, i32)> {
    let mut gain = 1.0f64;
    let mut prev: Option<((i32, i32), (i32, i32))> = None; // (cursor before, move sent)
    for round in 0..=AIM_MOVES {
        if round > 0 {
            guard(io, cfg, action)?;
        }
        let (cx, cy) = io.cursor()?;
        if let Some(((px, py), (sx, sy))) = prev {
            let sent2 = (sx as f64).powi(2) + (sy as f64).powi(2);
            let g = (((cx - px) as f64) * sx as f64 + ((cy - py) as f64) * sy as f64) / sent2;
            if (0.05..20.0).contains(&g) {
                gain = g;
            }
        }
        let (dx, dy) = (x - cx, y - cy);
        if dx.abs() <= AIM_TOLERANCE && dy.abs() <= AIM_TOLERANCE {
            return Ok((cx, cy));
        }
        if round == AIM_MOVES {
            bail!("the guest pointer did not converge on {x},{y} after {AIM_MOVES} moves (it is at {cx},{cy}); not clicking");
        }
        let (mut sx, mut sy) = ((dx as f64 / gain).round() as i32, (dy as f64 / gain).round() as i32);
        if sx == 0 && sy == 0 {
            sx = dx.signum();
            sy = dy.signum();
        }
        io.relay(&cfg.mouse, &json!({"move": [sx, sy]}))?;
        prev = Some(((cx, cy), (sx, sy)));
    }
    unreachable!()
}

/// Refuse while a human is driving or an online game is in the foreground. Called before the
/// first send and again before every later send of a multi-step action, so a human who sits down
/// mid-click or mid-sentence stops us within one step.
pub fn guard(io: &mut dyn Io, cfg: &Cfg, action: &str) -> Result<()> {
    if let Some(ms) = io.human_idle_ms().filter(|ms| *ms < HUMAN_GRACE_MS) {
        blocked(io, action, "a human is using the mouse or keyboard".into(), json!({"action": action, "human_idle_ms": ms, "vm": true}));
        bail!("a human is using the mouse or keyboard right now ({:.1}s ago), so `theos input --vm {action}` stopped instead of fighting them. Let them drive: wait for them, or ask them to do the step.", ms as f64 / 1000.0);
    }
    if let Some(fg) = io.foreground() {
        if cfg.online_games.iter().any(|g| g.eq_ignore_ascii_case(&fg)) {
            blocked(io, action, format!("{fg} is an online game"), json!({"action": action, "foreground": fg, "vm": true}));
            bail!("{fg} is in the foreground and is on the owner's online-games list: `theos input --vm` refuses so anti-cheat never sees automated input. Ask the owner.");
        }
    }
    Ok(())
}

/// Text per relay command, and notches per scroll command: the lockout is re-checked between.
const TEXT_CHUNK: usize = 8;
const SCROLL_CHUNK: i32 = 5;
/// Same cap as the relay's own.
pub const MAX_TEXT: usize = 10_000;
pub const MAX_SCROLL: i32 = 50;

/// `theos input --vm …`.
pub fn input_with(io: &mut dyn Io, cfg: &Cfg, cmd: InputCmd) -> Out {
    let action = action_name(&cmd);
    guard(io, cfg, action)?;
    let (title, text, data) = match cmd {
        InputCmd::Type { text } => {
            let t = text.join(" ");
            anyhow::ensure!(t.chars().count() <= MAX_TEXT, "text too long (max {MAX_TEXT} characters)");
            let chars: Vec<char> = t.chars().collect();
            for (i, chunk) in chars.chunks(TEXT_CHUNK).enumerate() {
                if i > 0 {
                    guard(io, cfg, action)?;
                }
                io.relay(&cfg.keyboard, &json!({"text": chunk.iter().collect::<String>()}))?;
            }
            ("type", t.clone(), json!({"action": "type", "text": t, "vm": true}))
        }
        InputCmd::Key { combo } => {
            let keys: Vec<&str> = combo.split('+').collect();
            io.relay(&cfg.keyboard, &json!({"keys": keys}))?;
            ("key", combo.clone(), json!({"action": "key", "combo": combo, "vm": true}))
        }
        InputCmd::Move { x, y } => {
            let (cx, cy) = aim(io, cfg, action, x, y)?;
            ("move", format!("{cx},{cy}"), json!({"action": "move", "x": cx, "y": cy, "vm": true}))
        }
        InputCmd::Click { x, y, button, double } => {
            let at = match (x, y) {
                (Some(x), Some(y)) => Some(aim(io, cfg, action, x, y)?),
                _ => None,
            };
            for _ in 0..if double { 2 } else { 1 } {
                guard(io, cfg, action)?; // a human may have arrived while the pointer was moving
                io.relay(&cfg.mouse, &json!({"button": button}))?;
            }
            let pos = at.map(|(x, y)| format!(" @ {x},{y}")).unwrap_or_default();
            ("click", format!("{button}{}{pos}", if double { "×2" } else { "" }),
             json!({"action": "click", "x": at.map(|a| a.0), "y": at.map(|a| a.1), "button": button, "double": double, "vm": true}))
        }
        InputCmd::Scroll { amount } => {
            // The relay's HID wheel is positive = up; the CLI's amount is positive = down.
            anyhow::ensure!(amount.unsigned_abs() <= MAX_SCROLL as u32, "scroll too large (max {MAX_SCROLL} notches)");
            let mut left = amount;
            let mut first = true;
            while left != 0 {
                if !first {
                    guard(io, cfg, action)?;
                }
                first = false;
                let n = left.clamp(-SCROLL_CHUNK, SCROLL_CHUNK);
                io.relay(&cfg.mouse, &json!({"scroll": n.saturating_neg()}))?;
                left -= n;
            }
            ("scroll", amount.to_string(), json!({"action": "scroll", "amount": amount, "vm": true}))
        }
    };
    io.emit(Event::new(format!("act.input.{title}")).title(title).text(text).data(data));
    Ok(json!({"ok": true}))
}

// ───────────────────────────── the real world ─────────────────────────────

/// Where the relays' control sockets are (tests override with THEOS_USBRELAY_DIR).
fn relay_dir() -> PathBuf {
    std::env::var("THEOS_USBRELAY_DIR").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "/run/theos/usbrelay".into()).into()
}

/// Cached by whatever watches the guest's foreground window (TODO: nothing writes this yet; the
/// online-games refusal works as soon as something does). One exe name, e.g. `Fortnite.exe`.
/// Only trusted while its mtime is under 10 s old, so the writer must refresh it at least that often.
fn foreground_file() -> PathBuf {
    std::env::var("THEOS_VM_FOREGROUND").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "/run/theos/vm/foreground".into()).into()
}

/// The foreground file is a cache: a name older than this is stale and ignored (so a game that
/// was closed long ago cannot block input forever, and a writer that died stops mattering).
pub const FOREGROUND_MAX_AGE: Duration = Duration::from_secs(10);

pub fn read_foreground(p: &Path, max_age: Duration) -> Option<String> {
    let age = std::fs::metadata(p).ok()?.modified().ok()?.elapsed().unwrap_or_default();
    if age > max_age {
        return None;
    }
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

struct Real;

impl Io for Real {
    fn human_idle_ms(&mut self) -> Option<u64> {
        Bus::connect().and_then(|mut b| b.call(&json!({"op": "human"}), Some(Duration::from_millis(500)))).ok().and_then(|v| v["idle_ms"].as_u64())
    }
    fn cursor(&mut self) -> Result<(i32, i32)> {
        match eyes(&EyesReq::Cursor)? {
            EyesResp::Cursor { x, y } => Ok((x, y)),
            other => bail!("unexpected Bridge reply to Cursor: {other:?}"),
        }
    }
    fn relay(&mut self, name: &str, cmd: &Value) -> Result<()> {
        let path = relay_dir().join(format!("{name}.ctl"));
        let mut s = UnixStream::connect(&path).map_err(|e| anyhow!("{}: {e} (is theos-usbrelay@{name} running?)", path.display()))?;
        // Typing is paced like a human (~0.15 s a character).
        let chars = cmd.get("text").and_then(Value::as_str).map_or(0, |t| t.chars().count()) as u64;
        s.set_read_timeout(Some(Duration::from_secs(10 + chars / 4)))?;
        writeln!(s, "{cmd}")?;
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line)?;
        let v: Value = serde_json::from_str(line.trim()).map_err(|e| anyhow!("relay {name}: bad reply {line:?}: {e}"))?;
        if v["ok"] == true {
            if cmd.get("move").is_some() {
                std::thread::sleep(Duration::from_millis(40)); // let Windows apply the move before the next cursor read
            }
            Ok(())
        } else {
            bail!("relay {name}: {}", v["error"].as_str().unwrap_or("failed"))
        }
    }
    fn foreground(&mut self) -> Option<String> {
        read_foreground(&foreground_file(), FOREGROUND_MAX_AGE)
    }
    fn emit(&mut self, ev: Event) {
        emit(ev);
    }
}

/// Ask theosd to ask the Bridge. Png replies come back as a file path (the bytes never ride the bus).
fn eyes_raw(req: &EyesReq) -> Result<Value> {
    let mut bus = Bus::connect()?;
    bus.call(&json!({"op": "vm_eyes", "req": req}), Some(Duration::from_secs(40)))
}

fn eyes(req: &EyesReq) -> Result<EyesResp> {
    let v = eyes_raw(req)?;
    Ok(serde_json::from_value(v["resp"].clone())?)
}

/// `theos vm shot|ui|invoke`.
pub fn shot(scale: f32) -> Out {
    anyhow::ensure!(scale > 0.0 && scale <= 1.0, "scale must be in (0, 1]");
    let v = eyes_raw(&EyesReq::Shot { scale })?;
    Ok(json!({"path": v["path"]}))
}

pub fn ui(depth: u32) -> Out {
    match eyes(&EyesReq::UiTree { max_depth: depth })? {
        EyesResp::Tree(t) => Ok(t),
        other => bail!("unexpected Bridge reply: {other:?}"),
    }
}

/// Invoking a UIA element acts on the guest like a click, so it obeys the same lockout and
/// online-games refusal as `input --vm`, and shows up on HANDS as `act.input.invoke`.
pub fn invoke_with(io: &mut dyn Io, cfg: &Cfg, path: &str, action: &str, ask: &mut dyn FnMut(&EyesReq) -> Result<EyesResp>) -> Out {
    guard(io, cfg, "invoke")?;
    match ask(&EyesReq::Invoke { path: path.into(), action: action.into() })? {
        EyesResp::Ok => {
            io.emit(Event::new("act.input.invoke").title("invoke").text(format!("{action} {path}")).data(json!({"action": "invoke", "path": path, "uia_action": action, "vm": true})));
            Ok(json!({"ok": true}))
        }
        other => bail!("unexpected Bridge reply: {other:?}"),
    }
}

pub fn invoke(path: &str, action: &str) -> Out {
    let cfg = real_cfg()?;
    invoke_with(&mut Real, &cfg, path, action, &mut eyes)
}

fn config() -> Result<super::args::VmConfig> {
    super::args::VmConfig::load(Path::new(super::CONFIG_PATH))
}

fn real_cfg() -> Result<Cfg> {
    let c = config()?;
    for n in [KEYBOARD, MOUSE] {
        anyhow::ensure!(c.usb.iter().any(|u| u.name == n), "{} has no usb relay named {n:?}", super::CONFIG_PATH);
    }
    Ok(Cfg { keyboard: KEYBOARD.into(), mouse: MOUSE.into(), online_games: c.online_games })
}

/// `theos input --vm`.
pub fn input(cmd: InputCmd) -> Out {
    input_with(&mut Real, &real_cfg()?, cmd)
}

// ───────────────────────────── dump and pcap ─────────────────────────────

pub const DUMP_DIR: &str = "/var/lib/theos/vm/dumps";

/// Free bytes on the filesystem holding a path.
pub type FreeFn<'a> = &'a dyn Fn(&Path) -> Result<u64>;

pub fn free_bytes(p: &Path) -> Result<u64> {
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes())?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    anyhow::ensure!(unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0, "statvfs {}: {}", p.display(), std::io::Error::last_os_error());
    Ok(st.f_bavail as u64 * st.f_frsize as u64)
}

fn need_root(what: &str) -> Result<()> {
    anyhow::ensure!(unsafe { libc::geteuid() } == 0, "`theos vm {what}` needs root: run it with sudo");
    Ok(())
}

fn make_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o750))?;
    Ok(())
}

fn qmp_call(r: &mut BufReader<UnixStream>, w: &mut UnixStream, cmd: Value) -> Result<Value> {
    writeln!(w, "{cmd}")?;
    loop {
        let mut line = String::new();
        anyhow::ensure!(r.read_line(&mut line)? > 0, "QMP socket closed");
        let v: Value = serde_json::from_str(line.trim())?;
        if v.get("event").is_some() {
            continue;
        }
        if let Some(e) = v.get("error") {
            bail!("QMP {}: {}", cmd["execute"], e["desc"].as_str().unwrap_or("error"));
        }
        return Ok(v["return"].clone());
    }
}

/// QMP `dump-guest-memory` (ELF, no paging: guest page tables are not walked, so it cannot fault
/// or hang on them) into `<dir>/<ts>.elf`, then poll `query-dump` until it finishes.
pub fn dump_with(qmp: &Path, dir: &Path, ts: &str, size: u64, free: FreeFn, poll: Duration, deadline: Duration) -> Out {
    make_dir(dir)?;
    let need = size + size / 10;
    let have = free(dir)?;
    anyhow::ensure!(have >= need, "refusing to dump: {} has {have} bytes free but the dump needs {need} (guest RAM {size} + 10%)", dir.display());
    let path = dir.join(format!("{ts}.elf"));
    let mut w = UnixStream::connect(qmp).map_err(|e| anyhow!("{}: {e} (is the VM running?)", qmp.display()))?;
    w.set_read_timeout(Some(Duration::from_secs(60)))?;
    let mut r = BufReader::new(w.try_clone()?);
    let mut greeting = String::new();
    r.read_line(&mut greeting)?;
    qmp_call(&mut r, &mut w, json!({"execute": "qmp_capabilities"}))?;
    qmp_call(&mut r, &mut w, json!({"execute": "dump-guest-memory", "arguments": {
        "paging": false, "protocol": format!("file:{}", path.display()), "detach": true}}))?;
    emit(Event::new("act.vm.dump").title("memory dump").text(path.display().to_string()).data(json!({"path": path})));
    let end = std::time::Instant::now() + deadline;
    loop {
        anyhow::ensure!(std::time::Instant::now() < end, "memory dump still running after {}s; gave up waiting (QEMU may still be writing {})", deadline.as_secs(), path.display());
        let st = qmp_call(&mut r, &mut w, json!({"execute": "query-dump"}))?;
        match st["status"].as_str() {
            Some("completed") => break,
            Some("failed") => bail!("QMP dump failed"),
            _ => std::thread::sleep(poll),
        }
    }
    let bytes = std::fs::metadata(&path).map(|m| m.len()).ok();
    Ok(json!({"path": path, "bytes": bytes}))
}

pub fn dump() -> Out {
    need_root("dump")?;
    let c = config()?;
    let ts = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    dump_with(Path::new(super::args::QMP_SOCK), Path::new(DUMP_DIR), &ts, c.mem_gib as u64 * (1 << 30), &free_bytes, Duration::from_secs(2), DUMP_DEADLINE)
}

/// tcpdump's location, fixed at build time (it runs as root): see nix/pkgs/theos.nix.
const TCPDUMP_BIN: Option<&str> = option_env!("THEOS_TCPDUMP_BIN");

pub const PCAP_MAX_SECS: u64 = 3600;
/// Refuse to start a capture with less than this free.
pub const PCAP_MIN_FREE: u64 = 1 << 30;
/// Overall wait for a memory dump to finish.
pub const DUMP_DEADLINE: Duration = Duration::from_secs(30 * 60);

/// Passive capture (AF_PACKET): no promiscuous mode, no name resolution, stay root so the file
/// can be written, flush per packet.
pub fn pcap_args(tap: &str, file: &Path) -> Vec<String> {
    ["-p", "-n", "-U", "-Z", "root", "-C", "512", "-W", "8", "-i", tap, "-w"].iter().map(|s| s.to_string()).chain([file.display().to_string()]).collect()
}

pub fn pcap(secs: u64) -> Out {
    need_root("pcap")?;
    anyhow::ensure!((1..=PCAP_MAX_SECS).contains(&secs), "--secs must be 1..={PCAP_MAX_SECS}");
    let c = config()?;
    let dir = Path::new(DUMP_DIR);
    make_dir(dir)?;
    let have = free_bytes(dir)?;
    anyhow::ensure!(have >= PCAP_MIN_FREE, "refusing to capture: {} has {have} bytes free, under {PCAP_MIN_FREE}", dir.display());
    let file = dir.join(format!("{}.pcap", chrono::Utc::now().format("%Y%m%dT%H%M%SZ")));
    let bin = TCPDUMP_BIN.map(|d| format!("{}/tcpdump", d.trim_end_matches('/'))).unwrap_or_else(|| "tcpdump".into());
    let mut child = std::process::Command::new(&bin).args(pcap_args(&c.tap, &file)).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped())
        .spawn().map_err(|e| anyhow!("{bin}: {e}"))?;
    emit(Event::new("act.vm.pcap").title("packet capture").text(format!("{} for {secs}s", c.tap)).data(json!({"path": file, "tap": c.tap, "secs": secs})));
    let end = std::time::Instant::now() + Duration::from_secs(secs);
    while std::time::Instant::now() < end {
        if let Some(st) = child.try_wait()? {
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = std::io::Read::read_to_string(&mut e, &mut err);
            }
            bail!("tcpdump exited early ({st}): {}", err.trim());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    let stop = std::time::Instant::now() + Duration::from_secs(10);
    while child.try_wait()?.is_none() {
        if std::time::Instant::now() >= stop {
            let _ = child.kill(); // did not stop on SIGINT
            child.wait()?;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(json!({"path": file, "rotation": "files are <path>0 .. <path>7 (512 MB each, newest overwrite oldest)", "bytes": std::fs::metadata(&file).map(|m| m.len()).ok(), "secs": secs}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    struct Fake {
        idle: Option<u64>,
        pos: (f64, f64),
        gain: f64,
        sent: Vec<(String, Value)>,
        events: Vec<Event>,
        fg: Option<String>,
        reads: usize,
        /// After this many relay sends, a human touches the mouse.
        flip_after: Option<usize>,
    }
    impl Fake {
        fn new() -> Self {
            Fake { idle: None, pos: (100.0, 100.0), gain: 1.5, sent: vec![], events: vec![], fg: None, reads: 0, flip_after: None }
        }
    }
    impl Io for Fake {
        fn human_idle_ms(&mut self) -> Option<u64> { self.idle }
        fn cursor(&mut self) -> Result<(i32, i32)> {
            self.reads += 1;
            Ok((self.pos.0.round() as i32, self.pos.1.round() as i32))
        }
        fn relay(&mut self, name: &str, cmd: &Value) -> Result<()> {
            if let Some(m) = cmd.get("move") {
                self.pos.0 += m[0].as_f64().unwrap() * self.gain;
                self.pos.1 += m[1].as_f64().unwrap() * self.gain;
            }
            self.sent.push((name.into(), cmd.clone()));
            if self.flip_after == Some(self.sent.len()) {
                self.idle = Some(10);
            }
            Ok(())
        }
        fn foreground(&mut self) -> Option<String> { self.fg.clone() }
        fn emit(&mut self, ev: Event) { self.events.push(ev); }
    }
    fn cfg() -> Cfg {
        Cfg { keyboard: "keyboard".into(), mouse: "mouse".into(), online_games: vec!["Fortnite.exe".into()] }
    }
    fn click(x: i32, y: i32) -> InputCmd {
        InputCmd::Click { x: Some(x), y: Some(y), button: "left".into(), double: false }
    }

    #[test]
    fn vm_input_refuses_during_lockout() {
        let mut io = Fake::new();
        io.idle = Some(HUMAN_GRACE_MS - 1);
        let e = input_with(&mut io, &cfg(), InputCmd::Type { text: vec!["hi".into()] }).unwrap_err().to_string();
        assert!(e.contains("human is using"), "{e}");
        assert!(io.sent.is_empty());
        assert!(io.events.iter().any(|e| e.kind == "act.input.blocked"));
        // Just past the grace period it goes through, and emits act.input.
        io.idle = Some(HUMAN_GRACE_MS);
        input_with(&mut io, &cfg(), InputCmd::Type { text: vec!["hi".into(), "there".into()] }).unwrap();
        assert_eq!(io.sent, vec![("keyboard".to_string(), json!({"text": "hi there"}))]);
        assert!(io.events.iter().any(|e| e.kind == "act.input.type"));
    }

    #[test]
    fn vm_input_refuses_while_online_game_in_foreground() {
        let mut io = Fake::new();
        io.fg = Some("fortnite.EXE".into());
        let e = input_with(&mut io, &cfg(), InputCmd::Key { combo: "enter".into() }).unwrap_err().to_string();
        assert!(e.contains("online-games"), "{e}");
        assert!(io.sent.is_empty());
        io.fg = Some("notepad.exe".into());
        input_with(&mut io, &cfg(), InputCmd::Key { combo: "ctrl+shift+t".into() }).unwrap();
        assert_eq!(io.sent[0], ("keyboard".to_string(), json!({"keys": ["ctrl", "shift", "t"]})));
    }

    #[test]
    fn vm_click_closed_loop() {
        let mut io = Fake::new(); // every move lands 1.5x too far
        input_with(&mut io, &cfg(), click(1000, 400)).unwrap();
        let moves = io.sent.iter().filter(|(_, c)| c.get("move").is_some()).count();
        assert!((1..=5).contains(&moves), "{moves} moves");
        assert!((io.pos.0 - 1000.0).abs() <= 1.0 && (io.pos.1 - 400.0).abs() <= 1.0, "{:?}", io.pos);
        let (name, last) = io.sent.last().unwrap();
        assert_eq!((name.as_str(), last), ("mouse", &json!({"button": "left"})));
        assert!(io.sent[..io.sent.len() - 1].iter().all(|(n, _)| n == "mouse"));
    }

    #[test]
    fn vm_click_does_not_click_when_it_cannot_converge() {
        let mut io = Fake::new();
        io.gain = 0.0; // the pointer never moves
        let e = input_with(&mut io, &cfg(), click(500, 500)).unwrap_err().to_string();
        assert!(e.contains("converge"), "{e}");
        assert!(io.sent.iter().all(|(_, c)| c.get("button").is_none()), "no click");
        assert!(io.sent.len() <= 5);
    }

    #[test]
    fn vm_move_and_scroll_and_double_click() {
        let mut io = Fake::new();
        input_with(&mut io, &cfg(), InputCmd::Move { x: 300, y: 50 }).unwrap();
        assert!(io.sent.iter().all(|(_, c)| c.get("button").is_none()));
        assert!((io.pos.0 - 300.0).abs() <= 1.0 && (io.pos.1 - 50.0).abs() <= 1.0, "{:?}", io.pos);
        io.sent.clear();
        input_with(&mut io, &cfg(), InputCmd::Scroll { amount: 3 }).unwrap();
        assert_eq!(io.sent, vec![("mouse".to_string(), json!({"scroll": -3}))]); // + is down; HID wheel + is up
        io.sent.clear();
        let reads = io.reads;
        input_with(&mut io, &cfg(), InputCmd::Click { x: None, y: None, button: "right".into(), double: true }).unwrap();
        assert_eq!(io.sent.len(), 2);
        assert_eq!(io.sent[0].1, json!({"button": "right"}));
        assert_eq!(io.reads, reads, "a click without coordinates never reads the cursor");
    }

    fn fake_qmp(dir: &Path) -> (PathBuf, std::thread::JoinHandle<Vec<Value>>) {
        let sock = dir.join("qmp.sock");
        let l = UnixListener::bind(&sock).unwrap();
        let h = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut w = s.try_clone().unwrap();
            let mut r = BufReader::new(s);
            writeln!(w, "{}", json!({"QMP": {"version": {}, "capabilities": []}})).unwrap();
            let mut got = vec![];
            let mut polls = 0;
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap() == 0 { break; }
                let v: Value = serde_json::from_str(&line).unwrap();
                let cmd = v["execute"].as_str().unwrap().to_string();
                got.push(v);
                match cmd.as_str() {
                    "query-dump" => {
                        polls += 1;
                        // An async event sneaks in before the reply; the client must skip it.
                        writeln!(w, "{}", json!({"event": "STOP"})).unwrap();
                        let st = if polls < 2 { "active" } else { "completed" };
                        writeln!(w, "{}", json!({"return": {"status": st, "completed": 5, "total": 10}})).unwrap();
                    }
                    _ => writeln!(w, "{}", json!({"return": {}})).unwrap(),
                }
                if polls >= 2 { break; }
            }
            got
        });
        (sock, h)
    }

    #[test]
    fn dump_sends_qmp_command() {
        let d = tempfile::tempdir().unwrap();
        let (sock, h) = fake_qmp(d.path());
        let dumps = d.path().join("dumps");
        let free = |_: &Path| -> Result<u64> { Ok(1 << 40) };
        let out = dump_with(&sock, &dumps, "20261206T101500", 1000, &free, std::time::Duration::from_millis(1), std::time::Duration::from_secs(60)).unwrap();
        let want = dumps.join("20261206T101500.elf");
        assert_eq!(out["path"], want.to_str().unwrap());
        let got = h.join().unwrap();
        let cmds: Vec<&str> = got.iter().map(|v| v["execute"].as_str().unwrap()).collect();
        assert_eq!(cmds, ["qmp_capabilities", "dump-guest-memory", "query-dump", "query-dump"]);
        let a = &got[1]["arguments"];
        assert_eq!(a["paging"], json!(false));
        assert_eq!(a["detach"], json!(true));
        assert_eq!(a["protocol"], format!("file:{}", want.display()));
    }

    #[test]
    fn lockout_is_rechecked_inside_the_closed_loop() {
        let mut io = Fake::new();
        io.flip_after = Some(1); // a human arrives right after the first move
        let e = input_with(&mut io, &cfg(), click(1000, 400)).unwrap_err().to_string();
        assert!(e.contains("human is using"), "{e}");
        assert_eq!(io.sent.len(), 1, "no second move, no click");
        assert!(io.events.iter().any(|e| e.kind == "act.input.blocked"));
    }

    #[test]
    fn lockout_is_rechecked_before_the_click_and_the_second_click() {
        // Already on target, so the only sends are buttons: flip after the first click of a double.
        let mut io = Fake::new();
        io.pos = (200.0, 200.0);
        io.flip_after = Some(1);
        let e = input_with(&mut io, &cfg(), InputCmd::Click { x: Some(200), y: Some(200), button: "left".into(), double: true });
        assert!(e.is_err());
        assert_eq!(io.sent.len(), 1, "second click not sent");
        // And flipping during the aim stops before the button.
        let mut io = Fake::new();
        io.flip_after = Some(2);
        assert!(input_with(&mut io, &cfg(), click(900, 900)).is_err());
        assert!(io.sent.iter().all(|(_, c)| c.get("button").is_none()));
    }

    #[test]
    fn long_text_and_scroll_are_chunked_and_stop_mid_run() {
        let mut io = Fake::new();
        input_with(&mut io, &cfg(), InputCmd::Type { text: vec!["abcdefghijklmnopqrstu".into()] }).unwrap();
        let parts: Vec<&str> = io.sent.iter().map(|(_, c)| c["text"].as_str().unwrap()).collect();
        assert_eq!(parts, ["abcdefgh", "ijklmnop", "qrstu"]);
        let mut io = Fake::new();
        io.flip_after = Some(1);
        assert!(input_with(&mut io, &cfg(), InputCmd::Type { text: vec!["abcdefghijklmnopqrstu".into()] }).is_err());
        assert_eq!(io.sent.len(), 1, "stopped after the first chunk");
        // Scroll: 12 notches up = chunks 5,5,2 (sign flipped); stops when a human arrives.
        let mut io = Fake::new();
        input_with(&mut io, &cfg(), InputCmd::Scroll { amount: -12 }).unwrap();
        let v: Vec<i64> = io.sent.iter().map(|(_, c)| c["scroll"].as_i64().unwrap()).collect();
        assert_eq!(v, [5, 5, 2]);
        let mut io = Fake::new();
        io.flip_after = Some(1);
        assert!(input_with(&mut io, &cfg(), InputCmd::Scroll { amount: 12 }).is_err());
        assert_eq!(io.sent.len(), 1);
        // Caps.
        let mut io = Fake::new();
        assert!(input_with(&mut io, &cfg(), InputCmd::Scroll { amount: 51 }).is_err());
        assert!(input_with(&mut io, &cfg(), InputCmd::Scroll { amount: i32::MIN }).is_err());
        assert!(input_with(&mut io, &cfg(), InputCmd::Type { text: vec!["x".repeat(MAX_TEXT + 1)] }).is_err());
        assert!(io.sent.is_empty());
    }

    #[test]
    fn invoke_obeys_lockout_and_online_games_and_emits_input() {
        let mut ask = |_: &EyesReq| -> Result<EyesResp> { Ok(EyesResp::Ok) };
        let mut io = Fake::new();
        io.idle = Some(5);
        assert!(invoke_with(&mut io, &cfg(), "0/1", "invoke", &mut ask).is_err());
        assert!(io.events.iter().any(|e| e.kind == "act.input.blocked"));
        let mut io = Fake::new();
        io.fg = Some("Fortnite.exe".into());
        let mut called = false;
        let mut ask2 = |_: &EyesReq| -> Result<EyesResp> { called = true; Ok(EyesResp::Ok) };
        assert!(invoke_with(&mut io, &cfg(), "0/1", "invoke", &mut ask2).is_err());
        assert!(!called, "the Bridge is never asked");
        let mut io = Fake::new();
        invoke_with(&mut io, &cfg(), "0/1", "invoke", &mut ask).unwrap();
        assert!(io.events.iter().any(|e| e.kind == "act.input.invoke"));
    }

    #[test]
    fn stale_foreground_file_is_ignored() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("foreground");
        std::fs::write(&f, "Fortnite.exe\n").unwrap();
        assert_eq!(read_foreground(&f, Duration::from_secs(10)).as_deref(), Some("Fortnite.exe"));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(read_foreground(&f, Duration::from_millis(1)), None);
        assert_eq!(read_foreground(&d.path().join("none"), Duration::from_secs(10)), None);
    }

    #[test]
    fn pcap_is_passive_and_bounded() {
        let a = pcap_args("tapvm0", Path::new("/x/a.pcap"));
        assert!(a.contains(&"-p".into()) && !a.contains(&"-P".into()));
        assert_eq!(a.windows(2).find(|w| w[0] == "-i").unwrap()[1], "tapvm0");
        assert_eq!(a.last().unwrap(), "/x/a.pcap");
        assert_eq!(PCAP_MAX_SECS, 3600);
        assert!(a.join(" ").contains("-C 512 -W 8"));
    }

    #[test]
    fn dump_refuses_without_disk_space() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("never.sock"); // must not even be connected to
        let free = |_: &Path| -> Result<u64> { Ok(1099) }; // size 1000 + 10% = 1100
        let e = dump_with(&sock, &d.path().join("dumps"), "t", 1000, &free, std::time::Duration::from_millis(1), std::time::Duration::from_secs(60)).unwrap_err().to_string();
        assert!(e.contains("free") && e.contains("1100"), "{e}");
        let free = |_: &Path| -> Result<u64> { Ok(1100) };
        // Exactly enough passes the check (then fails on the missing socket).
        let e = dump_with(&sock, &d.path().join("dumps"), "t", 1000, &free, std::time::Duration::from_millis(1), std::time::Duration::from_secs(60)).unwrap_err().to_string();
        assert!(!e.contains("free"), "{e}");
    }
}
