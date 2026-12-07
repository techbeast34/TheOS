//! The desktop: monitors, screenshots, input injection, windows.
//!
//! Tools: Hyprland's `hyprctl` (JSON IPC), `grim` (screenshots), `ydotool`
//! (uinput keyboard/mouse). Every input action is reported to the bus so the
//! ghost overlay can show the humans where Claude clicked and what it typed.

use super::{run_cmd, Out};
use crate::client::emit;
use crate::event::Event;
use anyhow::{anyhow, bail, Result};
use clap::Subcommand;
use serde_json::{json, Value};

#[derive(Subcommand)]
pub enum ScreenCmd {
    /// Monitors: name, resolution, position, role.
    List,
    /// Screenshot to a PNG. Read the returned path to see it.
    Shot {
        /// One monitor by name (default: all monitors as one image).
        #[arg(short, long)]
        output: Option<String>,
        /// Region "X,Y WxH" in global layout coordinates.
        #[arg(short, long)]
        region: Option<String>,
        /// Scale factor (0.5 halves the size: cheaper to look at).
        #[arg(short, long)]
        scale: Option<f64>,
    },
}

#[derive(Subcommand)]
pub enum InputCmd {
    /// Type text.
    Type { text: Vec<String> },
    /// Press a key combo, e.g. ctrl+shift+t, super+1, enter, f5.
    Key { combo: String },
    /// Move the pointer to global layout coordinates.
    Move { x: i32, y: i32 },
    /// Click at coordinates (or where the pointer is).
    Click {
        x: Option<i32>,
        y: Option<i32>,
        #[arg(short, long, default_value = "left", value_parser = ["left", "right", "middle"])]
        button: String,
        #[arg(short, long)]
        double: bool,
        /// With --vm: X Y are pixels of the last `theos vm shot` PNG (mapped through its origin and scale).
        #[arg(long)]
        image: bool,
    },
    /// Scroll (positive = down).
    Scroll { amount: i32 },
}

#[derive(Subcommand)]
pub enum WinCmd {
    /// All windows.
    List,
    /// Focus a window by address (0x…), class or title substring.
    Focus { query: String },
    /// Close a window.
    Close { query: String },
    /// Launch a program, optionally on a workspace.
    Launch {
        #[arg(short, long)]
        workspace: Option<String>,
        /// Everything after this is the command, flags and all (no `--` needed).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// Any Hyprland dispatcher, e.g. `theos win dispatch movewindow mon:DP-2`.
    Dispatch { args: Vec<String> },
}

// ───────────────────────────── screen ─────────────────────────────

pub fn hypr(args: &[&str]) -> Result<Value> {
    let mut a = vec!["-j"];
    a.extend_from_slice(args);
    Ok(serde_json::from_str(&run_cmd("hyprctl", &a)?)?)
}

/// Quote one argument for POSIX `sh`, leaving plain words untouched.
pub fn sh_quote(a: &str) -> String {
    let plain = !a.is_empty() && a.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c));
    if plain { a.to_string() } else { format!("'{}'", a.replace('\'', r"'\''")) }
}

pub fn dispatch(args: &[&str]) -> Result<String> {
    let mut a = vec!["dispatch"];
    a.extend_from_slice(args);
    let out = run_cmd("hyprctl", &a)?;
    if out.trim() != "ok" && !out.trim().is_empty() {
        bail!("hyprctl dispatch {}: {}", args.join(" "), out.trim());
    }
    Ok(out)
}

pub fn monitors() -> Result<Vec<Value>> {
    let v = hypr(&["monitors"])?;
    let roles = super::session::current_roles().unwrap_or_default();
    Ok(v.as_array()
        .ok_or_else(|| anyhow!("unexpected hyprctl output"))?
        .iter()
        .map(|m| {
            let name = m["name"].as_str().unwrap_or("");
            json!({
                "name": name, "description": m["description"],
                "width": m["width"], "height": m["height"], "refresh": m["refreshRate"],
                "x": m["x"], "y": m["y"], "scale": m["scale"], "focused": m["focused"],
                "workspace": m["activeWorkspace"]["id"],
                "role": roles.get(name),
            })
        })
        .collect())
}

fn shots_dir() -> std::path::PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    std::path::Path::new(&base).join("theos-shots")
}

pub fn screen(cmd: ScreenCmd) -> Out {
    match cmd {
        ScreenCmd::List => Ok(json!({"monitors": monitors()?})),
        ScreenCmd::Shot { output, region, scale } => {
            let dir = shots_dir();
            std::fs::create_dir_all(&dir)?;
            let stamp = chrono::Local::now().format("%H%M%S%.3f");
            let tag = output.clone().unwrap_or_else(|| if region.is_some() { "region".into() } else { "all".into() });
            let path = dir.join(format!("shot-{stamp}-{tag}.png"));
            let mut args: Vec<String> = vec![];
            if let Some(o) = &output {
                args.extend(["-o".into(), o.clone()]);
            }
            if let Some(r) = &region {
                args.extend(["-g".into(), r.clone()]);
            }
            if let Some(s) = scale {
                args.extend(["-s".into(), s.to_string()]);
            }
            args.push(path.display().to_string());
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            run_cmd("grim", &a)?;
            let bytes = std::fs::metadata(&path)?.len();
            emit(Event::new("act.screen").title("screenshot").text(format!("{tag} → {}", path.display()))
                .data(json!({"path": path, "output": output, "region": region})));
            Ok(json!({"ok": true, "path": path, "bytes": bytes}))
        }
    }
}

// ───────────────────────────── input ─────────────────────────────

/// Linux input-event keycodes for the keys an agent actually needs.
pub fn keycode(name: &str) -> Option<u16> {
    let n = name.to_lowercase();
    let letters = "qwertyuiop\0\0\0\0asdfghjkl\0\0\0\0\0zxcvbnm";
    if n.len() == 1 {
        let c = n.chars().next()?;
        if let Some(i) = letters.find(c).filter(|_| c.is_ascii_lowercase()) {
            return Some(16 + i as u16);
        }
        if c.is_ascii_digit() {
            return Some(if c == '0' { 11 } else { c as u16 - '1' as u16 + 2 });
        }
    }
    if let Some(f) = n.strip_prefix('f').and_then(|d| d.parse::<u16>().ok()) {
        return match f {
            1..=10 => Some(58 + f),
            11 => Some(87),
            12 => Some(88),
            _ => None,
        };
    }
    Some(match n.as_str() {
        "esc" | "escape" => 1,
        "minus" | "-" => 12,
        "equal" | "=" => 13,
        "backspace" => 14,
        "tab" => 15,
        "[" => 26,
        "]" => 27,
        "enter" | "return" => 28,
        "ctrl" | "control" => 29,
        ";" => 39,
        "'" => 40,
        "`" => 41,
        "shift" => 42,
        "\\" => 43,
        "," => 51,
        "." => 52,
        "/" => 53,
        "alt" => 56,
        "space" => 57,
        "capslock" => 58,
        "print" | "printscreen" => 99,
        "altgr" => 100,
        "home" => 102,
        "up" => 103,
        "pageup" => 104,
        "left" => 105,
        "right" => 106,
        "end" => 107,
        "down" => 108,
        "pagedown" => 109,
        "insert" => 110,
        "delete" | "del" => 111,
        "super" | "meta" | "win" | "cmd" => 125,
        _ => return None,
    })
}

/// "ctrl+shift+t" → ydotool args: press all in order, release in reverse.
pub fn combo_args(combo: &str) -> Result<Vec<String>> {
    let codes: Vec<u16> = combo
        .split('+')
        .filter(|s| !s.is_empty())
        .map(|k| keycode(k).ok_or_else(|| anyhow!("unknown key {k:?}")))
        .collect::<Result<_>>()?;
    if codes.is_empty() {
        bail!("empty key combo");
    }
    let mut a: Vec<String> = codes.iter().map(|c| format!("{c}:1")).collect();
    a.extend(codes.iter().rev().map(|c| format!("{c}:0")));
    Ok(a)
}

fn ydotool(args: &[&str]) -> Result<String> {
    run_cmd("ydotool", args)
}

fn cursor() -> Option<(i64, i64)> {
    let v = hypr(&["cursorpos"]).ok()?;
    Some((v["x"].as_i64()?, v["y"].as_i64()?))
}

/// A human touched the real mouse or keyboard this recently: Claude's input stops.
pub const HUMAN_GRACE_MS: u64 = 3000;

/// Refuse to inject input while a human is driving, so Claude never fights a person
/// for the pointer. If theosd can't be reached, input still works (fail open).
fn human_check(action: &str) -> Result<()> {
    let idle = crate::client::Bus::connect()
        .and_then(|mut b| b.call(&json!({"op": "human"}), Some(std::time::Duration::from_millis(500))))
        .ok()
        .and_then(|v| v["idle_ms"].as_u64());
    if let Some(ms) = idle.filter(|ms| *ms < HUMAN_GRACE_MS) {
        emit(Event::new("act.input.blocked").title("input stopped")
            .text(format!("{action}: a human is using the mouse or keyboard"))
            .data(json!({"action": action, "human_idle_ms": ms})));
        bail!("a human is using the mouse or keyboard right now ({:.1}s ago), so `theos input {action}` stopped instead of fighting them. Let them drive: wait for them, or ask them to do the step.", ms as f64 / 1000.0);
    }
    Ok(())
}

pub fn input(cmd: InputCmd) -> Out {
    human_check(match &cmd {
        InputCmd::Type { .. } => "type",
        InputCmd::Key { .. } => "key",
        InputCmd::Move { .. } => "move",
        InputCmd::Click { .. } => "click",
        InputCmd::Scroll { .. } => "scroll",
    })?;
    let (title, text, data) = match cmd {
        InputCmd::Type { text } => {
            let t = text.join(" ");
            ydotool(&["type", "--key-delay", "4", "--", &t])?;
            ("type", t.clone(), json!({"action": "type", "text": t}))
        }
        InputCmd::Key { combo } => {
            let a = combo_args(&combo)?;
            let mut args = vec!["key"];
            args.extend(a.iter().map(String::as_str));
            ydotool(&args)?;
            ("key", combo.clone(), json!({"action": "key", "combo": combo}))
        }
        InputCmd::Move { x, y } => {
            dispatch(&["movecursor", &x.to_string(), &y.to_string()])?;
            ("move", format!("{x},{y}"), json!({"action": "move", "x": x, "y": y}))
        }
        InputCmd::Click { x, y, button, double, image } => {
            anyhow::ensure!(!image, "--image maps a `theos vm shot` pixel: use it with --vm");
            if let (Some(x), Some(y)) = (x, y) {
                dispatch(&["movecursor", &x.to_string(), &y.to_string()])?;
            }
            let code = match button.as_str() { "right" => "0xC1", "middle" => "0xC2", _ => "0xC0" };
            if double {
                ydotool(&["click", "--repeat", "2", "--next-delay", "60", code])?;
            } else {
                ydotool(&["click", code])?;
            }
            let (cx, cy) = cursor().unwrap_or((x.unwrap_or(0) as i64, y.unwrap_or(0) as i64));
            ("click", format!("{button}{} @ {cx},{cy}", if double { "×2" } else { "" }),
             json!({"action": "click", "x": cx, "y": cy, "button": button, "double": double}))
        }
        InputCmd::Scroll { amount } => {
            ydotool(&["mousemove", "--wheel", "-x", "0", "-y", &(-amount).to_string()])?;
            ("scroll", amount.to_string(), json!({"action": "scroll", "amount": amount}))
        }
    };
    emit(Event::new(format!("act.input.{title}")).title(title).text(text).data(data));
    Ok(json!({"ok": true}))
}

// ───────────────────────────── windows ─────────────────────────────

pub fn clients() -> Result<Vec<Value>> {
    let v = hypr(&["clients"])?;
    Ok(v.as_array().cloned().unwrap_or_default())
}

/// Resolve a query to a window address.
pub fn find_window(q: &str) -> Result<String> {
    if q.starts_with("0x") {
        return Ok(q.to_string());
    }
    let ql = q.to_lowercase();
    clients()?
        .iter()
        .find(|c| {
            ["class", "title", "initialClass", "initialTitle"]
                .iter()
                .any(|k| c[*k].as_str().is_some_and(|s| s.to_lowercase().contains(&ql)))
        })
        .and_then(|c| c["address"].as_str().map(String::from))
        .ok_or_else(|| anyhow!("no window matches {q:?}"))
}

pub fn win(cmd: WinCmd) -> Out {
    match cmd {
        WinCmd::List => {
            let w: Vec<Value> = clients()?
                .iter()
                .map(|c| json!({
                    "address": c["address"], "class": c["class"], "title": c["title"], "pid": c["pid"],
                    "workspace": c["workspace"]["name"], "monitor": c["monitor"],
                    "at": c["at"], "size": c["size"], "floating": c["floating"], "fullscreen": c["fullscreen"],
                }))
                .collect();
            Ok(json!({"windows": w}))
        }
        WinCmd::Focus { query } => {
            let a = find_window(&query)?;
            dispatch(&["focuswindow", &format!("address:{a}")])?;
            emit(Event::new("act.win").title("focus").text(&query).data(json!({"address": a})));
            Ok(json!({"ok": true, "address": a}))
        }
        WinCmd::Close { query } => {
            let a = find_window(&query)?;
            dispatch(&["closewindow", &format!("address:{a}")])?;
            emit(Event::new("act.win").title("close").text(&query).data(json!({"address": a})));
            Ok(json!({"ok": true, "address": a}))
        }
        WinCmd::Launch { workspace, cmd } => {
            if cmd.is_empty() {
                bail!("nothing to launch");
            }
            // Hyprland's exec re-parses this string with `sh -c`, so quote each
            // argument; a bare join(" ") split embedded `sh -c '…'` scripts apart.
            let c = cmd.iter().map(|a| sh_quote(a)).collect::<Vec<_>>().join(" ");
            let full = match &workspace {
                Some(w) => format!("[workspace {w}] {c}"),
                None => c.clone(),
            };
            dispatch(&["exec", &full])?;
            emit(Event::new("act.win").title("launch").text(&c).data(json!({"workspace": workspace})));
            Ok(json!({"ok": true}))
        }
        WinCmd::Dispatch { args } => {
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            let out = dispatch(&a)?;
            emit(Event::new("act.win").title("dispatch").text(args.join(" ")));
            Ok(json!({"ok": true, "output": out.trim()}))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sh_quote_round_trips_through_sh() {
        let args = ["foot", "--app-id=x", "sh", "-c", "printf \"x\"; exec foo 'bar'", "", "a b"];
        let line = args.iter().map(|a| sh_quote(a)).collect::<Vec<_>>().join(" ");
        let out = std::process::Command::new("sh").args(["-c", &format!("for a in {line}; do printf '%s\\0' \"$a\"; done")]).output().unwrap();
        let got: Vec<String> = String::from_utf8(out.stdout).unwrap().split('\0').map(String::from).collect();
        assert_eq!(&got[..args.len()], &args.map(String::from)[..]);
    }

    #[test]
    fn keycodes() {
        assert_eq!(keycode("q"), Some(16));
        assert_eq!(keycode("a"), Some(30));
        assert_eq!(keycode("z"), Some(44));
        assert_eq!(keycode("m"), Some(50));
        assert_eq!(keycode("l"), Some(38));
        assert_eq!(keycode("1"), Some(2));
        assert_eq!(keycode("0"), Some(11));
        assert_eq!(keycode("F1"), Some(59));
        assert_eq!(keycode("f12"), Some(88));
        assert_eq!(keycode("Enter"), Some(28));
        assert_eq!(keycode("nope"), None);
    }

    #[test]
    fn combos() {
        assert_eq!(combo_args("ctrl+shift+t").unwrap(), ["29:1", "42:1", "20:1", "20:0", "42:0", "29:0"]);
        assert!(combo_args("ctrl+wat").is_err());
    }
}
