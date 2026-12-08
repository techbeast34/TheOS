//! `theos session`: lays the cockpit out across the monitors and keeps it
//! that way when monitors come and go. Started once by Hyprland (exec-once).
//!
//! Roles, left to right (override per output in /etc/theos-monitors.json,
//! e.g. {"DP-2": "desk"}):
//!
//!   1 monitor : all                      (cockpit + terminal; desk on workspace 3)
//!   2         : mindhands, desk
//!   3         : mind, hands, desk
//!   4+        : mind, hands, desk, vitals, vitals…
//!
//! An output overridden to `mirror` (e.g. a capture card; Hyprland's config
//! does the actual mirroring, see `theos.mirrors`) is left out of the count
//! and gets no cockpit, so it can't steal MIND from a real monitor.
//!
//! Keys in both files name an output by its port ("HDMI-A-2") or, to follow
//! a device from port to port, by `desc:` + the start of its description
//! (maker, model and serial from its EDID, as `hyprctl monitors` shows them):
//! the same selector Hyprland's monitor rules take. See `resolve`.
//!
//! A capture output can instead show the MEMORY page (a live physical RAM
//! map), chosen in the Displays panel: it then becomes its own screen, placed
//! far from the others so the mouse can't wander onto it, still outside the
//! count, with the page fullscreen on workspace `MEMORY_WS`.

use super::desktop::{dispatch, hypr};
use super::Out;
use crate::client::emit;
use crate::event::Event;
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub struct Slot {
    pub output: String,
    pub role: String,
    pub workspace: u32,
}

/// Workspace of a capture output showing the MEMORY page.
pub const MEMORY_WS: u32 = 9;
/// Where such an output sits: not touching any real monitor (the mouse only
/// crosses shared edges), so nothing can be dragged or wander onto it.
const FAR_X: i64 = 20000;

/// What the Displays panel chose for each capture output, keyed by its
/// `theos.mirrors` key (or, if saved before keys could be devices, its port).
pub fn capture_shows() -> HashMap<String, String> {
    std::fs::read_to_string(crate::paths::capture_file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// What capture output `out` (configured as `key`) shows: "memory" if the
/// panel chose it, else "mirror".
pub fn capture_show(shows: &HashMap<String, String>, key: &str, out: &str) -> &'static str {
    match shows.get(key).or_else(|| shows.get(out)).map(String::as_str) {
        Some("memory") => "memory",
        _ => "mirror",
    }
}

/// Outputs configured as capture outputs (`theos.mirrors`): key → config.
fn configured_mirrors() -> serde_json::Map<String, Value> {
    mirrors().as_object().cloned().unwrap_or_default()
}

/// Does config key `key` name monitor `m` (an entry of `hyprctl -j monitors
/// all`)? A port name must match exactly; `desc:X` matches a monitor whose
/// description starts with X, as in Hyprland's monitor rules.
pub fn key_matches(key: &str, m: &Value) -> bool {
    match key.strip_prefix("desc:").map(str::trim) {
        Some(d) => !d.is_empty() && m["description"].as_str().is_some_and(|s| s.starts_with(d)),
        None => m["name"].as_str() == Some(key),
    }
}

/// Output name → the config key that names it, for the monitors in `all`.
/// A port key wins over a `desc:` key for the same monitor; between `desc:`
/// keys, the longest (most specific) wins. Keys naming nothing are dropped.
pub fn resolve<'a>(keys: impl IntoIterator<Item = &'a String>, all: &[Value]) -> HashMap<String, String> {
    let keys: Vec<&String> = keys.into_iter().collect();
    let mut out = HashMap::new();
    for m in all {
        let Some(name) = m["name"].as_str() else { continue };
        let best = keys.iter().filter(|k| key_matches(k, m))
            .max_by_key(|k| (!k.starts_with("desc:"), k.len()));
        if let Some(k) = best {
            out.insert(name.to_string(), (*k).clone());
        }
    }
    out
}

/// Connected capture outputs: output name → (its `theos.mirrors` key, config).
pub fn capture_outputs(all: &[Value]) -> HashMap<String, (String, Value)> {
    let cfg = configured_mirrors();
    resolve(cfg.keys(), all).into_iter().map(|(out, key)| {
        let c = cfg[&key].clone();
        (out, (key, c))
    }).collect()
}

/// `hyprctl -j monitors all` (mirrored and disabled outputs included).
pub fn monitors_all() -> Vec<Value> {
    hypr(&["monitors", "all"]).ok().and_then(|m| m.as_array().cloned()).unwrap_or_default()
}

/// Default roles for n monitors (ordered left→right).
pub fn default_roles(n: usize) -> Vec<&'static str> {
    match n {
        0 => vec![],
        1 => vec!["all"],
        2 => vec!["mindhands", "desk"],
        3 => vec!["mind", "hands", "desk"],
        _ => {
            let mut v = vec!["mind", "hands", "desk"];
            v.extend(std::iter::repeat_n("vitals", n - 3));
            v
        }
    }
}

/// Plan the layout. `outputs` must be sorted left→right.
///
/// An override pins that output's role (from /etc/theos-monitors.json or
/// the Displays panel), if the role exists for this many monitors; the
/// roles left over go to the other outputs, left to right. So pinning DESK
/// on the left of two screens moves MIND·HANDS to the right one, and never
/// leaves two screens with the same role.
pub fn plan(outputs: &[String], overrides: &HashMap<String, String>) -> Vec<Slot> {
    let is_mirror = |o: &String| overrides.get(o).is_some_and(|r| r == "mirror" || r == "memory");
    let real: Vec<&String> = outputs.iter().filter(|o| !is_mirror(o)).collect();
    let mut left: Vec<&str> = default_roles(real.len());
    let mut pinned: HashMap<&String, String> = HashMap::new();
    for o in &real {
        if let Some(r) = overrides.get(*o) {
            if let Some(i) = left.iter().position(|d| d == r) {
                left.remove(i);
                pinned.insert(*o, r.clone());
            }
        }
    }
    let mut rest = left.into_iter();
    let mut extra_vitals = 0;
    real.into_iter()
        .map(|o| {
            let role = pinned.get(o).cloned().unwrap_or_else(|| rest.next().unwrap_or("vitals").to_string());
            let workspace = match role.as_str() {
                "hands" => 2,
                "desk" => 3,
                "vitals" => {
                    extra_vitals += 1;
                    3 + extra_vitals
                }
                _ => 1, // mind, mindhands, all
            };
            Slot { output: o.clone(), role, workspace }
        })
        .chain(outputs.iter().filter(|o| is_mirror(o)).map(|o| {
            let memory = overrides.get(o).is_some_and(|r| r == "memory");
            Slot { output: o.clone(), role: if memory { "memory" } else { "mirror" }.into(), workspace: if memory { MEMORY_WS } else { 0 } }
        }))
        .collect()
}

fn roles_file() -> std::path::PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    std::path::Path::new(&base).join("theos-roles.json")
}

pub fn current_roles() -> Option<HashMap<String, String>> {
    serde_json::from_str(&std::fs::read_to_string(roles_file()).ok()?).ok()
}

/// Role overrides by output name, for the monitors in `all`.
fn overrides(all: &[Value]) -> HashMap<String, String> {
    let raw: HashMap<String, String> = std::fs::read_to_string(crate::paths::monitors_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let caps = capture_outputs(all);
    let shows = capture_shows();
    let o = resolve(raw.keys(), all).into_iter().map(|(out, key)| (out, raw[&key].clone())).collect();
    merge_overrides(o, &caps, super::displays::saved_roles(), &shows)
}

/// Combine the role overrides (already by output name) with the capture
/// outputs, the Displays panel's saved roles and its capture choices.
fn merge_overrides(
    mut o: HashMap<String, String>,
    caps: &HashMap<String, (String, Value)>,
    saved: impl IntoIterator<Item = (String, String)>,
    shows: &HashMap<String, String>,
) -> HashMap<String, String> {
    // Every connected capture output is a mirror, whatever key named it.
    for out in caps.keys() {
        o.insert(out.clone(), "mirror".into());
    }
    // Roles chosen in the Displays panel win, except over a configured mirror.
    for (out, role) in saved {
        if o.get(&out).map(String::as_str) != Some("mirror") {
            o.insert(out, role);
        }
    }
    // A capture output set to show the MEMORY page.
    for (out, (key, _)) in caps {
        if capture_show(shows, key, out) == "memory" {
            o.insert(out.clone(), "memory".into());
        }
    }
    o
}

fn outputs_left_to_right() -> Result<Vec<String>> {
    let mut m: Vec<Value> = hypr(&["monitors"])?.as_array().cloned().unwrap_or_default();
    m.sort_by_key(|x| (x["x"].as_i64().unwrap_or(0), x["y"].as_i64().unwrap_or(0)));
    Ok(m.iter().filter_map(|x| x["name"].as_str().map(String::from)).collect())
}

/// Hyprland monitor rule for a mirror output: its configured source when
/// that's connected, else the first real output, so the capture card keeps
/// showing the cockpit instead of becoming an empty extra screen (seen
/// 2026-12-02 when the LG dropped off after a suspend). None if there's
/// nothing to mirror.
pub fn mirror_rule(output: &str, cfg: &Value, real: &[String]) -> Option<String> {
    let want = cfg["source"].as_str();
    let source = want.filter(|s| real.iter().any(|r| r == s)).or_else(|| real.first().map(String::as_str))?;
    let mode = cfg["mode"].as_str().unwrap_or("preferred");
    Some(format!("{output},{mode},auto,1,mirror,{source}"))
}

/// Hyprland monitor rule for a capture output showing the MEMORY page: its
/// own screen at `FAR_X`, out of the mouse's reach.
pub fn memory_rule(output: &str, cfg: &Value) -> String {
    format!("{output},{},{FAR_X}x0,1", cfg["mode"].as_str().unwrap_or("preferred"))
}

fn mirrors() -> Value {
    std::fs::read_to_string(crate::paths::mirrors_file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null)
}

fn cockpit_url(role: &str) -> String {
    format!("http://{}/?role={role}", crate::paths::http_addr())
}

fn spawn_browser(role: &str) -> Option<Child> {
    let browser = std::env::var("THEOS_BROWSER").unwrap_or_else(|_| "chromium".into());
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    Command::new(browser)
        .arg(format!("--app={}", cockpit_url(role)))
        .arg(format!("--user-data-dir={runtime}/theos-cockpit-{role}"))
        .args(["--no-first-run", "--no-default-browser-check", "--noerrdialogs", "--disable-infobars",
               "--disable-session-crashed-bubble", "--autoplay-policy=no-user-gesture-required",
               "--ozone-platform=wayland", "--disable-features=Translate"])
        .spawn()
        .ok()
}

/// A foot window that waits for a tmux session to exist, then attaches —
/// used for both the resident brain and the one-shot resume-prompt
/// (different tmux sockets, different `app_id` so window-matching by class
/// — e.g. `theos win close theos-brain` — can't confuse the two).
fn attach_terminal(app_id: &str, sock: &str, sess: &str, waiting_message: &str) -> Option<Child> {
    let term = std::env::var("THEOS_TERMINAL").unwrap_or_else(|_| "foot".into());
    Command::new(term).args([&format!("--app-id={app_id}"), "--font=monospace:size=12", "--", "sh", "-c", &attach_script(sock, sess, waiting_message)]).spawn().ok()
}

/// Wait for a live Claude and attach: the expected one first, else the
/// other (brain <-> resume), since either may be the live Claude. Polls
/// with the shell's builtin `[ -S ]` so that waiting doesn't exec a failing
/// `tmux has-session` every second (each showed up on HANDS as a failed
/// tmux, which looked like something killing tmux).
pub fn attach_script(sock: &str, sess: &str, waiting_message: &str) -> String {
    let other = if sock == "brain" { "resume" } else { "brain" };
    format!(
        "printf '\\033]2;TheOS\\007'; echo {waiting_message:?}; d=\"${{TMUX_TMPDIR:-/tmp}}/tmux-$(id -u)\"; \
         while :; do \
           for s in {sock}:{sess} {other}:{other}; do \
             k=${{s%%:*}}; n=${{s#*:}}; \
             if [ -S \"$d/$k\" ] && tmux -L \"$k\" has-session -t \"$n\" 2>/dev/null; then exec tmux -L \"$k\" attach -t \"$n\"; fi; \
           done; sleep 2; \
         done"
    )
}

/// A Claude terminal window (brain or resume) already on screen, e.g. one
/// a hand-off opened, which this session doesn't own as a child.
fn claude_window_exists() -> bool {
    hypr(&["clients"]).ok().and_then(|c| c.as_array().cloned()).is_some_and(|c| {
        c.iter().any(|w| matches!(w["class"].as_str(), Some("theos-brain" | "theos-resume")))
    })
}

fn spawn_ghost(output: &str) -> Option<Child> {
    Command::new(std::env::var("THEOS_GHOST").unwrap_or_else(|_| "theos-ghost".into())).args(["--output", output]).spawn().ok()
}

/// Wait for a window owned by `pid` to appear, then place it.
///
/// 90 s, not 20: on a cold boot from a slow disk the first Chromium cockpit
/// page took longer than 20 s to map (2026-12-02, 2026-12-04), was never
/// placed, and landed on workspace 2, hiding the Claude terminal on 1.
fn place(pid: u32, workspace: u32, fullscreen: bool) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        let found = hypr(&["clients"])
            .ok()
            .and_then(|c| c.as_array().cloned())
            .is_some_and(|c| c.iter().any(|w| w["pid"].as_u64() == Some(pid as u64)));
        if found {
            let sel = format!("pid:{pid}");
            let _ = dispatch(&["movetoworkspacesilent", &format!("{workspace},{sel}")]);
            if fullscreen {
                let _ = dispatch(&["focuswindow", &sel]);
                let _ = dispatch(&["fullscreen", "0"]);
            }
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    emit(Event::new("sys.warn").title("session").text(format!("window for pid {pid} never appeared")));
}

/// Which long-running Claude Code instance owns the main terminal window
/// this boot: the resident brain (the default), or — for the one boot
/// after `theos resume-arm` — the resume/start-fresh prompt instead. Never
/// both; see `run()`.
struct MainTerminal {
    app_id: &'static str,
    sock: &'static str,
    sess: &'static str,
    waiting_message: &'static str,
}
const BRAIN_TERMINAL: MainTerminal = MainTerminal { app_id: "theos-brain", sock: "brain", sess: "brain", waiting_message: "Waiting for the brain…" };
const RESUME_TERMINAL: MainTerminal = MainTerminal { app_id: "theos-resume", sock: "resume", sess: "resume", waiting_message: "Waiting…" };

struct Session {
    main: MainTerminal,
    terminal: Option<Child>,
    cockpits: Vec<Child>,
    ghosts: Vec<Child>,
}

impl Session {
    fn apply(&mut self) -> Result<Vec<Slot>> {
        // Positions saved from the Displays panel win over the nix pins.
        super::displays::apply_saved();

        // Capture outputs first. Re-point each connected one at its source
        // (or a connected fallback if the source is gone), or make it its own
        // screen for the MEMORY page. This has to come before planning: a
        // mirrored output isn't listed in `monitors` (only `monitors all`),
        // so the plan can't see a capture output until it stops mirroring.
        let all = monitors_all();
        let ov = overrides(&all);
        let caps = capture_outputs(&all);
        let mut real_all: Vec<&Value> = all.iter()
            .filter(|m| m["name"].as_str().is_some_and(|n| !caps.contains_key(n)) && m["disabled"].as_bool() != Some(true))
            .collect();
        real_all.sort_by_key(|m| (m["x"].as_i64().unwrap_or(0), m["y"].as_i64().unwrap_or(0)));
        let real: Vec<String> = real_all.iter().filter_map(|m| m["name"].as_str().map(String::from)).collect();
        let mut capture_changed = false;
        for m in all.iter() {
            let Some(out) = m["name"].as_str() else { continue };
            let Some((_, cfg)) = caps.get(out) else { continue };
            let memory = ov.get(out).map(String::as_str) == Some("memory");
            let mirroring = !matches!(m["mirrorOf"].as_str(), None | Some("none") | Some(""));
            capture_changed |= memory == mirroring;
            let rule = if memory { Some(memory_rule(out, cfg)) } else { mirror_rule(out, cfg, &real) };
            if let Some(rule) = rule {
                let _ = super::run_cmd("hyprctl", &["keyword", "monitor", &rule]);
            }
        }
        if capture_changed {
            std::thread::sleep(Duration::from_millis(800)); // let the output come up / go away
        }

        let outs = outputs_left_to_right()?;
        let slots = plan(&outs, &ov);
        let roles: HashMap<_, _> = slots.iter().map(|s| (s.output.clone(), s.role.clone())).collect();
        let _ = std::fs::write(roles_file(), serde_json::to_string(&roles)?);

        // The MEMORY workspace only persists while a capture output shows it.
        if !slots.iter().any(|s| s.role == "memory") {
            let _ = super::run_cmd("hyprctl", &["keyword", "workspace", &format!("{MEMORY_WS}, persistent:false")]);
        }

        // Bind workspaces to monitors.
        for s in slots.iter().filter(|s| s.role != "mirror") {
            let _ = super::run_cmd("hyprctl", &["keyword", "workspace", &format!("{}, monitor:{}, default:true, persistent:true", s.workspace, s.output)]);
            let _ = dispatch(&["moveworkspacetomonitor", &s.workspace.to_string(), &s.output]);
            if s.role == "all" {
                let _ = super::run_cmd("hyprctl", &["keyword", "workspace", &format!("3, monitor:{}, persistent:true", s.output)]);
            }
        }

        // Relaunch cockpit pages and overlays for the new plan.
        for mut c in self.cockpits.drain(..).chain(self.ghosts.drain(..)) {
            let _ = c.kill();
            let _ = c.wait();
        }
        if self.terminal.as_mut().is_none_or(|t| t.try_wait().ok().flatten().is_some()) && !claude_window_exists() {
            self.terminal = attach_terminal(self.main.app_id, self.main.sock, self.main.sess, self.main.waiting_message);
            if let Some(t) = &self.terminal {
                place(t.id(), 1, false);
            }
        }
        for s in &slots {
            let page = match s.role.as_str() {
                "desk" | "mirror" => None,
                r => Some(r),
            };
            if let Some(role) = page {
                if let Some(c) = spawn_browser(role) {
                    // Pages sharing workspace 1 with the terminal tile beside it.
                    place(c.id(), s.workspace, !matches!(role, "mind" | "mindhands" | "all"));
                    self.cockpits.push(c);
                }
            }
            if matches!(s.role.as_str(), "desk" | "all") {
                if let Some(g) = spawn_ghost(&s.output) {
                    self.ghosts.push(g);
                }
            }
        }

        // Hand the humans the desk.
        if let Some(d) = slots.iter().find(|s| s.role == "desk" || s.role == "all") {
            let _ = dispatch(&["focusmonitor", &d.output]);
            let _ = dispatch(&["workspace", if d.role == "all" { "1" } else { "3" }]);
        }
        emit(Event::new("sys.session").title("cockpit layout")
            .text(slots.iter().map(|s| format!("{}={}", s.output, s.role.to_uppercase())).collect::<Vec<_>>().join("  "))
            .data(json!(roles)));
        Ok(slots)
    }
}

/// Running `theos session` processes (exact argv, never a shell that merely
/// mentions it, which is how `pkill -f` once killed Claude's own shell).
fn session_pids(proc_root: &std::path::Path, me: u32) -> Vec<u32> {
    let mut v: Vec<u32> = std::fs::read_dir(proc_root).into_iter().flatten().flatten().filter_map(|e| {
        let pid: u32 = e.file_name().to_str()?.parse().ok()?;
        let raw = std::fs::read(e.path().join("cmdline")).ok()?;
        let argv: Vec<&[u8]> = raw.split(|b| *b == 0).filter(|a| !a.is_empty()).collect();
        let is_theos = argv.first().is_some_and(|a0| a0.rsplit(|b| *b == b'/').next() == Some(b"theos".as_slice()));
        (pid != me && is_theos && argv.len() == 2 && argv[1] == b"session").then_some(pid)
    }).collect();
    v.sort();
    v
}

/// Direct children of `parent`, with their command names.
fn children(proc_root: &std::path::Path, parent: u32) -> Vec<(u32, String)> {
    std::fs::read_dir(proc_root).into_iter().flatten().flatten().filter_map(|e| {
        let pid: u32 = e.file_name().to_str()?.parse().ok()?;
        let stat = std::fs::read_to_string(e.path().join("stat")).ok()?;
        // pid (comm) state ppid …; comm may contain spaces, so split after the last ')'.
        let (head, rest) = stat.rsplit_once(')')?;
        let comm = head.split_once('(')?.1.to_string();
        let ppid: u32 = rest.split_whitespace().nth(1)?.parse().ok()?;
        (ppid == parent).then_some((pid, comm))
    }).collect()
}

pub fn restart() -> Out {
    let root = std::path::Path::new("/proc");
    let old = session_pids(root, std::process::id());
    let mut stopped = vec![];
    for s in &old {
        // Cockpit pages and the ghost overlay; not the foot terminal Claude
        // may be attached through (the new session won't spawn a second one
        // while a Claude window exists).
        for (pid, comm) in children(root, *s) {
            if comm != "foot" {
                unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                stopped.push(json!({"pid": pid, "comm": comm}));
            }
        }
        unsafe { libc::kill(*s as i32, libc::SIGTERM) };
    }
    std::thread::sleep(Duration::from_secs(2));
    dispatch(&["exec", "theos session"])?;
    emit(Event::new("act.session").title("cockpit restarted").text(format!("replaced session {old:?}; stopped {} cockpit process(es)", stopped.len())));
    Ok(json!({"ok": true, "old_sessions": old, "stopped": stopped}))
}

/// `systemctl --user is-active` for one unit: "active", "activating", "inactive"…
fn unit_state(unit: &str) -> String {
    Command::new("systemctl").args(["--user", "is-active", unit]).output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// True for a unit that is running or on its way there.
fn unit_running(state: &str) -> bool {
    matches!(state, "active" | "activating" | "reloading")
}

/// Which Claude to start, if any: `None` while either one is running or
/// starting, else the armed resume prompt or the resident brain.
fn claude_to_start(brain: &str, resume: &str, armed: bool) -> Option<&'static str> {
    if unit_running(brain) || unit_running(resume) {
        None
    } else if armed {
        Some("theos-resume-prompt.service")
    } else {
        Some("theos-brain.service")
    }
}

/// Start the one Claude for this boot: the prompt armed by `theos resume-arm`
/// (one boot only — its script consumes the arm file the moment it runs) or
/// the resident brain. Never both, and never a second one beside a Claude
/// that is already running or starting. Run at login by
/// theos-claude.service, so Claude starts on a headless boot too (Hyprland
/// holds its exec-once, and so `theos session`, until a monitor appears),
/// and again by `theos session`; a lock keeps the two from racing.
/// Returns whether the resume prompt is the live Claude.
pub fn start_claude() -> bool {
    use std::os::fd::AsRawFd;
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(format!("{dir}/theos-claude-start.lock"));
    // Held until return; `systemctl start` blocks until the forking unit is up.
    let _lock = lock.inspect(|f| unsafe {
        libc::flock(f.as_raw_fd(), libc::LOCK_EX);
    });
    let (brain, resume) = (unit_state("theos-brain.service"), unit_state("theos-resume-prompt.service"));
    let armed = crate::paths::resume_arm_file().exists();
    match claude_to_start(&brain, &resume, armed) {
        Some(unit) => {
            let _ = super::run_cmd("systemctl", &["--user", "start", unit]);
            unit == "theos-resume-prompt.service"
        }
        None => unit_running(&resume),
    }
}

pub fn run(plan_only: bool) -> Out {
    if plan_only {
        let outs = outputs_left_to_right()?;
        let slots = plan(&outs, &overrides(&monitors_all()));
        return Ok(json!(slots.iter().map(|s| json!({"output": s.output, "role": s.role, "workspace": s.workspace})).collect::<Vec<_>>()));
    }
    // Wait for the compositor and the daemon.
    for _ in 0..60 {
        if hypr(&["monitors"]).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    // Usually already started at login by theos-claude.service; this covers
    // a session started without it (and is a no-op when Claude is running).
    let armed = start_claude();
    let mut s = Session { main: if armed { RESUME_TERMINAL } else { BRAIN_TERMINAL }, terminal: None, cockpits: vec![], ghosts: vec![] };
    s.apply()?;
    std::thread::spawn(super::night::listen);

    // Re-layout on hotplug, and when the Displays panel saves a new layout.
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let panel_tx = tx.clone();
    std::thread::spawn(move || super::displays::listen(panel_tx));
    std::thread::spawn(move || {
        let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").unwrap_or_default();
        let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_default();
        let sock = format!("{runtime}/hypr/{sig}/.socket2.sock");
        loop {
            let Ok(stream) = std::os::unix::net::UnixStream::connect(&sock) else {
                std::thread::sleep(Duration::from_secs(5));
                continue;
            };
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                if line.starts_with("monitoradded>>") || line.starts_with("monitorremoved>>") {
                    std::thread::sleep(Duration::from_millis(1500)); // let the burst settle
                    let _ = tx.send(());
                }
            }
        }
    });
    while rx.recv().is_ok() {
        while rx.try_recv().is_ok() {} // coalesce a burst
        if let Err(e) = s.apply() {
            emit(Event::new("sys.warn").title("session").text(format!("re-layout failed: {e:#}")));
        }
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {

    #[test]
    fn starts_exactly_one_claude() {
        assert_eq!(claude_to_start("inactive", "inactive", false), Some("theos-brain.service"));
        assert_eq!(claude_to_start("inactive", "inactive", true), Some("theos-resume-prompt.service"));
        assert_eq!(claude_to_start("failed", "inactive", false), Some("theos-brain.service"));
        // Already running or starting: never a second one, armed or not.
        for (b, r) in [("active", "inactive"), ("activating", "inactive"), ("inactive", "active"), ("inactive", "activating")] {
            assert_eq!(claude_to_start(b, r, true), None, "{b}/{r}");
            assert_eq!(claude_to_start(b, r, false), None, "{b}/{r}");
        }
    }

    use super::*;

    fn names(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("DP-{i}")).collect()
    }

    #[test]
    fn roles_by_count() {
        let r = |n| plan(&names(n), &HashMap::new()).into_iter().map(|s| (s.role, s.workspace)).collect::<Vec<_>>();
        assert_eq!(r(1), vec![("all".into(), 1)]);
        assert_eq!(r(2), vec![("mindhands".into(), 1), ("desk".into(), 3)]);
        assert_eq!(r(3), vec![("mind".into(), 1), ("hands".into(), 2), ("desk".into(), 3)]);
        assert_eq!(r(5)[3..], [("vitals".into(), 4), ("vitals".into(), 5)]);
    }

    #[test]
    fn overrides_apply() {
        let o = HashMap::from([("DP-0".to_string(), "desk".to_string()), ("DP-2".to_string(), "mind".to_string())]);
        let p = plan(&names(3), &o);
        assert_eq!(p[0].role, "desk");
        assert_eq!(p[0].workspace, 3);
        assert_eq!(p[2].role, "mind");
    }

    #[test]
    fn pinned_roles_never_duplicate() {
        let p = |o: &[(&str, &str)], n| {
            let o: HashMap<String, String> = o.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
            plan(&names(n), &o).into_iter().map(|s| s.role).collect::<Vec<_>>()
        };
        // Two screens, DESK pinned on the left: MIND·HANDS goes right.
        assert_eq!(p(&[("DP-0", "desk")], 2), vec!["desk", "mindhands"]);
        // Three screens, MIND pinned on the right.
        assert_eq!(p(&[("DP-2", "mind")], 3), vec!["hands", "desk", "mind"]);
        // A role that doesn't exist for this count (e.g. after a monitor left) is ignored.
        assert_eq!(p(&[("DP-0", "hands")], 2), vec!["mindhands", "desk"]);
        // Two pins of the same role: only the first counts.
        assert_eq!(p(&[("DP-0", "desk"), ("DP-1", "desk")], 2), vec!["desk", "mindhands"]);
    }

    #[test]
    fn attach_script_waits_quietly_and_falls_back() {
        let s = attach_script("brain", "brain", "Waiting…");
        assert!(s.contains("for s in brain:brain resume:resume"), "{s}");
        assert!(s.contains("[ -S "), "{s}");
        assert!(!s.contains("until tmux"), "{s}");
        // The script must be valid sh.
        let ok = std::process::Command::new("sh").args(["-n", "-c", &s]).status().unwrap().success();
        assert!(ok, "{s}");
    }

    #[test]
    fn finds_only_exact_session_processes() {
        let d = tempfile::tempdir().unwrap();
        for (pid, argv, stat) in [
            ("100", "theos\0session\0", "100 (theos) S 1 0"),
            ("101", "/run/current-system/sw/bin/bash\0-c\0kill theos session\0", "101 (bash) S 1 0"),
            ("102", "theos\0session\0--plan\0", "102 (theos) S 1 0"),
            ("103", "chromium\0--app=x\0", "103 (chromium) S 100 0"),
            ("104", "foot\0", "104 (foot) S 100 0"),
            ("105", "/nix/store/x/bin/theos\0session\0", "105 (theos) S 1 0"),
        ] {
            std::fs::create_dir(d.path().join(pid)).unwrap();
            std::fs::write(d.path().join(pid).join("cmdline"), argv).unwrap();
            std::fs::write(d.path().join(pid).join("stat"), stat).unwrap();
        }
        assert_eq!(session_pids(d.path(), 105), vec![100]);
        let mut c = children(d.path(), 100);
        c.sort();
        assert_eq!(c, vec![(103, "chromium".to_string()), (104, "foot".to_string())]);
    }

    fn mons() -> Vec<Value> {
        vec![
            json!({"name": "DP-4", "description": "Acme Displays AD27 SN0001"}),
            json!({"name": "DP-5", "description": "Acme Displays AD24 SN0002"}),
            json!({"name": "HDMI-A-1", "description": "Elgato Systems LLC HD60 X"}),
        ]
    }

    #[test]
    fn keys_name_a_port_or_a_device() {
        let m = &mons()[2];
        assert!(key_matches("HDMI-A-1", m));
        assert!(!key_matches("HDMI-A-2", m));
        assert!(key_matches("desc:Elgato Systems LLC HD60 X", m));
        assert!(key_matches("desc: Elgato Systems LLC", m)); // a prefix, trimmed, as Hyprland does
        assert!(!key_matches("desc:Acme Displays AD27", m));
        assert!(!key_matches("desc:", m));
        assert!(!key_matches("desc:HD60 X", m)); // the start of the description, not any part
    }

    #[test]
    fn resolve_prefers_port_then_the_most_specific_device() {
        let k = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let keys = k(&["desc:Elgato", "desc:Elgato Systems LLC HD60 X", "DP-4", "desc:Acme Displays AD27", "HDMI-A-9"]);
        let r = resolve(&keys, &mons());
        assert_eq!(r["HDMI-A-1"], "desc:Elgato Systems LLC HD60 X");
        assert_eq!(r["DP-4"], "DP-4");
        assert!(!r.contains_key("DP-5"));
        assert_eq!(r.len(), 2); // HDMI-A-9 isn't connected
    }

    #[test]
    fn device_keyed_capture_output_follows_the_device() {
        // The Elgato moved from HDMI-A-2 to HDMI-A-1 (2026-12-07); keyed by
        // device it's still a mirror and still shows what the panel chose.
        let caps = HashMap::from([("HDMI-A-1".to_string(), ("desc:Elgato Systems LLC HD60 X".to_string(), json!({"source": "DP-4"})))]);
        let saved = vec![("DP-4".to_string(), "mindhands".to_string()), ("HDMI-A-1".to_string(), "hands".to_string())];
        let o = merge_overrides(HashMap::new(), &caps, saved.clone(), &HashMap::new());
        assert_eq!(o["HDMI-A-1"], "mirror"); // a saved role can't take a capture output
        assert_eq!(o["DP-4"], "mindhands");
        let shows = HashMap::from([("desc:Elgato Systems LLC HD60 X".to_string(), "memory".to_string())]);
        assert_eq!(merge_overrides(HashMap::new(), &caps, saved, &shows)["HDMI-A-1"], "memory");
        // A choice saved by port before keys could be devices still counts.
        let old = HashMap::from([("HDMI-A-1".to_string(), "memory".to_string())]);
        assert_eq!(capture_show(&old, "desc:Elgato Systems LLC HD60 X", "HDMI-A-1"), "memory");
        assert_eq!(capture_show(&HashMap::new(), "desc:Elgato Systems LLC HD60 X", "HDMI-A-1"), "mirror");
    }

    #[test]
    fn mirror_falls_back_when_source_missing() {
        let cfg = json!({"source": "DP-4", "mode": "1920x1080@60"});
        let both = vec!["DP-4".to_string(), "DP-5".to_string()];
        assert_eq!(mirror_rule("HDMI-A-2", &cfg, &both).unwrap(), "HDMI-A-2,1920x1080@60,auto,1,mirror,DP-4");
        let lg_gone = vec!["DP-5".to_string()];
        assert_eq!(mirror_rule("HDMI-A-2", &cfg, &lg_gone).unwrap(), "HDMI-A-2,1920x1080@60,auto,1,mirror,DP-5");
        assert!(mirror_rule("HDMI-A-2", &cfg, &[]).is_none());
        assert_eq!(mirror_rule("HDMI-A-2", &Value::Null, &lg_gone).unwrap(), "HDMI-A-2,preferred,auto,1,mirror,DP-5");
    }

    #[test]
    fn mirror_outputs_dont_take_roles() {
        // Capture card left of two real monitors: they still get the 2-monitor layout.
        let outs: Vec<String> = ["HDMI-A-2", "DP-4", "DP-5"].map(String::from).to_vec();
        let o = HashMap::from([("HDMI-A-2".to_string(), "mirror".to_string())]);
        let r: Vec<_> = plan(&outs, &o).into_iter().map(|s| (s.output, s.role)).collect();
        assert_eq!(r, vec![("DP-4".into(), "mindhands".into()), ("DP-5".into(), "desk".into()), ("HDMI-A-2".into(), "mirror".into())]);
    }

    #[test]
    fn capture_output_can_show_memory() {
        // Placed far to the right (as memory_rule does): still no role from the count.
        let outs: Vec<String> = ["DP-5", "DP-4", "HDMI-A-2"].map(String::from).to_vec();
        let o = HashMap::from([("HDMI-A-2".to_string(), "memory".to_string())]);
        let r: Vec<_> = plan(&outs, &o).into_iter().map(|s| (s.output, s.role, s.workspace)).collect();
        assert_eq!(r, vec![
            ("DP-5".into(), "mindhands".into(), 1),
            ("DP-4".into(), "desk".into(), 3),
            ("HDMI-A-2".into(), "memory".into(), MEMORY_WS),
        ]);
        let cfg = json!({"source": "DP-4", "mode": "1920x1080@60"});
        assert_eq!(memory_rule("HDMI-A-2", &cfg), "HDMI-A-2,1920x1080@60,20000x0,1");
    }
}
