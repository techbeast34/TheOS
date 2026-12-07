//! The cockpit's Displays panel: humans drag the monitors into the layout
//! that matches their desk.
//!
//! The panel (cockpit.js) talks over the bus. theosd turns its WebSocket
//! messages into `human.displays` events, and the listener here (inside
//! `theos session`, which has Hyprland's environment) acts on them and
//! answers with `sys.displays` events:
//!
//! - `query`: list monitors with logical size, position and role.
//! - `apply`: move the monitors live, then start a 15-second countdown. If
//!   nobody presses Keep, the old positions come back, so a layout that
//!   leaves the cockpit somewhere nobody can see it undoes itself.
//! - `keep`: save to `paths::layout_file()` and re-plan the cockpit roles
//!   (they follow left-to-right order).
//! - `revert`: undo the pending apply now.
//! - `identify`: show each monitor's name on it in big letters for a few seconds.
//! - `capture`: choose what a capture output (`theos.mirrors`) shows: a copy
//!   of its source ("mirror") or the MEMORY page ("memory"). Capture outputs
//!   are never part of the drag-and-drop layout, whichever they show. The
//!   choice is saved under the output's `theos.mirrors` key, so for a key
//!   naming a device (`desc:…`) it follows the device to any port.
//! - `open`: (Super+P) the cockpit opens the panel; nothing to do here.
//!
//! The saved layout overrides the boot-time positions from `theos.outputs`
//! (nix): `apply_saved()` runs at the start of every cockpit re-layout.

use super::desktop::hypr;
use super::Out;
use crate::client::emit;
use crate::event::Event;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const CONFIRM_S: u64 = 15;

/// Output name → top-left corner in the layout.
pub type Layout = BTreeMap<String, (i64, i64)>;
/// Output name → pinned cockpit role (outputs left out get roles left to right).
pub type Roles = BTreeMap<String, String>;

/// A real (non-mirror) monitor as Hyprland reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct Mon {
    pub name: String,
    pub description: String,
    /// Size in layout coordinates (after scale and rotation).
    pub w: i64,
    pub h: i64,
    pub x: i64,
    pub y: i64,
    /// What `hyprctl keyword monitor` needs to keep everything but the position.
    pub mode: String,
    pub scale: f64,
    pub transform: i64,
}

/// `capture`: outputs configured as capture outputs. One that isn't mirroring
/// right now (it shows the MEMORY page) still goes in the second list.
pub fn parse_monitors(all: &Value, capture: &[String]) -> (Vec<Mon>, Vec<Value>) {
    let mut real = vec![];
    let mut mirrors = vec![];
    // mirrorOf is a monitor id ("1"), not a name.
    let name_of = |id: &str| all.as_array().into_iter().flatten()
        .find(|m| m["id"].as_i64().map(|i| i.to_string()).as_deref() == Some(id))
        .and_then(|m| m["name"].as_str()).unwrap_or(id).to_string();
    for m in all.as_array().into_iter().flatten() {
        let name = m["name"].as_str().unwrap_or_default().to_string();
        let mirror_of = m["mirrorOf"].as_str().unwrap_or("none");
        if m["disabled"].as_bool() == Some(true) {
            continue;
        }
        if mirror_of != "none" && !mirror_of.is_empty() {
            mirrors.push(json!({"name": name, "description": m["description"], "mirror_of": name_of(mirror_of)}));
            continue;
        }
        if capture.contains(&name) {
            mirrors.push(json!({"name": name, "description": m["description"], "mirror_of": null}));
            continue;
        }
        let scale = m["scale"].as_f64().unwrap_or(1.0).max(0.1);
        let transform = m["transform"].as_i64().unwrap_or(0);
        let (pw, ph) = (m["width"].as_i64().unwrap_or(0), m["height"].as_i64().unwrap_or(0));
        let (pw, ph) = if transform % 2 == 1 { (ph, pw) } else { (pw, ph) };
        real.push(Mon {
            description: m["description"].as_str().unwrap_or_default().to_string(),
            w: (pw as f64 / scale).round() as i64,
            h: (ph as f64 / scale).round() as i64,
            x: m["x"].as_i64().unwrap_or(0),
            y: m["y"].as_i64().unwrap_or(0),
            mode: format!("{}x{}@{:.3}", m["width"].as_i64().unwrap_or(0), m["height"].as_i64().unwrap_or(0), m["refreshRate"].as_f64().unwrap_or(60.0)),
            scale,
            transform,
            name,
        });
    }
    (real, mirrors)
}

/// Check a proposed layout and shift it so its top-left is 0,0. Every real
/// monitor must be placed, none may overlap, and they must form one
/// connected block (edge to edge): a gap would strand the mouse.
pub fn check(layout: &Layout, mons: &[Mon]) -> Result<Layout> {
    for m in mons {
        if !layout.contains_key(&m.name) {
            bail!("{} has no position", m.name);
        }
    }
    let rect = |n: &str| -> Result<(i64, i64, i64, i64)> {
        let m = mons.iter().find(|m| m.name == n).with_context(|| format!("unknown monitor {n}"))?;
        let (x, y) = layout[n];
        Ok((x, y, x + m.w, y + m.h))
    };
    let names: Vec<&String> = layout.keys().collect();
    let rects: Vec<(i64, i64, i64, i64)> = names.iter().map(|n| rect(n)).collect::<Result<_>>()?;
    for i in 0..rects.len() {
        for j in i + 1..rects.len() {
            let (a, b) = (rects[i], rects[j]);
            if a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3 {
                bail!("{} and {} overlap", names[i], names[j]);
            }
        }
    }
    // Touching = sharing an edge segment of positive length.
    let touch = |a: (i64, i64, i64, i64), b: (i64, i64, i64, i64)| {
        let vert = (a.2 == b.0 || b.2 == a.0) && a.1.max(b.1) < a.3.min(b.3);
        let horiz = (a.3 == b.1 || b.3 == a.1) && a.0.max(b.0) < a.2.min(b.2);
        vert || horiz
    };
    let mut seen = vec![false; rects.len()];
    let mut stack = vec![0];
    while let Some(i) = stack.pop() {
        if std::mem::replace(&mut seen[i], true) {
            continue;
        }
        stack.extend((0..rects.len()).filter(|&j| !seen[j] && touch(rects[i], rects[j])));
    }
    if let Some(i) = seen.iter().position(|s| !s) {
        bail!("{} doesn't touch the others: place it edge to edge", names[i]);
    }
    let (mx, my) = (layout.values().map(|p| p.0).min().unwrap_or(0), layout.values().map(|p| p.1).min().unwrap_or(0));
    Ok(layout.iter().map(|(n, (x, y))| (n.clone(), (x - mx, y - my))).collect())
}

pub fn rule(m: &Mon, x: i64, y: i64) -> String {
    let mut r = format!("{},{},{}x{},{}", m.name, m.mode, x, y, m.scale);
    if m.transform != 0 {
        r.push_str(&format!(",transform,{}", m.transform));
    }
    r
}

fn current() -> Result<(Vec<Mon>, Vec<Value>)> {
    let all = hypr(&["monitors", "all"])?;
    let capture: Vec<String> = super::session::capture_outputs(all.as_array().map(Vec::as_slice).unwrap_or_default()).into_keys().collect();
    Ok(parse_monitors(&all, &capture))
}

/// What a capture output can show.
pub const CAPTURE_CHOICES: [&str; 2] = ["mirror", "memory"];

/// Record what capture output `output` shows, under its `theos.mirrors` key.
/// Only connected capture outputs.
fn set_capture(output: &str, show: &str) -> Result<()> {
    let caps = super::session::capture_outputs(&super::session::monitors_all());
    let Some((key, _)) = caps.get(output) else {
        bail!("{output} isn't a capture output");
    };
    if !CAPTURE_CHOICES.contains(&show) {
        bail!("a capture output can't show {show:?}");
    }
    let path = crate::paths::capture_file();
    let mut v: serde_json::Map<String, Value> = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    // A choice saved by port would shadow nothing but confuse a reader.
    if key != output {
        v.remove(output);
    }
    v.insert(key.clone(), json!(show));
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&path, serde_json::to_vec_pretty(&v)?)?;
    Ok(())
}

/// Capture outputs as the panel shows them: what each shows and its source.
fn capture_list(mirrors: &[Value]) -> Vec<Value> {
    let caps = super::session::capture_outputs(&super::session::monitors_all());
    let shows = super::session::capture_shows();
    mirrors.iter().map(|m| {
        let name = m["name"].as_str().unwrap_or_default();
        let mut m = m.clone();
        let cap = caps.get(name);
        m["shows"] = json!(cap.map_or("mirror", |(k, _)| super::session::capture_show(&shows, k, name)));
        m["source"] = cap.map(|(_, c)| c["source"].clone()).unwrap_or(Value::Null);
        // Which `theos.mirrors` key made it a capture output (a port or `desc:…`).
        m["configured_as"] = cap.map(|(k, _)| json!(k)).unwrap_or(Value::Null);
        m
    }).collect()
}

/// Move monitors whose position differs. Returns how many moved.
fn set_positions(mons: &[Mon], layout: &Layout) -> usize {
    let mut moved = 0;
    for m in mons {
        if let Some(&(x, y)) = layout.get(&m.name) {
            if (x, y) != (m.x, m.y) && super::run_cmd("hyprctl", &["keyword", "monitor", &rule(m, x, y)]).is_ok() {
                moved += 1;
            }
        }
    }
    moved
}

pub fn saved() -> Layout {
    let v: Value = std::fs::read(crate::paths::layout_file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    v.as_object().into_iter().flatten()
        .filter_map(|(n, p)| Some((n.clone(), (p["x"].as_i64()?, p["y"].as_i64()?))))
        .collect()
}

pub fn saved_roles() -> Roles {
    let v: Value = std::fs::read(crate::paths::layout_file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    v.as_object().into_iter().flatten()
        .filter_map(|(n, p)| Some((n.clone(), p["role"].as_str()?.to_string())))
        .collect()
}

/// Roles a human may pin for `n` monitors, and the pins parsed from the panel
/// ("auto" or missing = not pinned). Each role at most once.
pub fn check_roles(d: &Value, mons: &[Mon]) -> Result<Roles> {
    let allowed = super::session::default_roles(mons.len());
    let mut out = Roles::new();
    for (n, r) in d.as_object().into_iter().flatten() {
        let Some(r) = r.as_str().filter(|r| *r != "auto") else { continue };
        if !mons.iter().any(|m| &m.name == n) {
            bail!("unknown monitor {n}");
        }
        if !allowed.contains(&r) {
            bail!("{r} isn't a role with {} monitor(s)", mons.len());
        }
        if r != "vitals" && out.values().any(|v| v == r) {
            bail!("two screens can't both be {}", r.to_uppercase());
        }
        out.insert(n.clone(), r.to_string());
    }
    Ok(out)
}

fn save(layout: &Layout, roles: &Roles) -> Result<()> {
    let path = crate::paths::layout_file();
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let v: serde_json::Map<String, Value> = layout.iter().map(|(n, (x, y))| {
        let mut e = json!({"x": x, "y": y});
        if let Some(r) = roles.get(n) {
            e["role"] = json!(r);
        }
        (n.clone(), e)
    }).collect();
    std::fs::write(&path, serde_json::to_vec_pretty(&v)?)?;
    Ok(())
}

/// Re-assert the saved layout for the monitors it covers, if it's still a
/// valid arrangement of what's connected now (a monitor may have gone).
/// Called at the start of every cockpit re-layout.
pub fn apply_saved() {
    let s = saved();
    let Ok((mons, _)) = current() else { return };
    let covered: Vec<Mon> = mons.into_iter().filter(|m| s.contains_key(&m.name)).collect();
    if covered.is_empty() {
        return;
    }
    let sub: Layout = covered.iter().map(|m| (m.name.clone(), s[&m.name])).collect();
    if let Ok(ok) = check(&sub, &covered) {
        if set_positions(&covered, &ok) > 0 {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

fn report(pending: Option<u64>, note: &str) {
    let roles = super::session::current_roles().unwrap_or_default();
    let (mons, mirrors) = current().unwrap_or_default();
    let pins = saved_roles();
    let list: Vec<Value> = mons.iter().map(|m| json!({
        "name": m.name, "description": m.description, "w": m.w, "h": m.h, "x": m.x, "y": m.y,
        "mode": m.mode, "role": roles.get(&m.name), "pinned": pins.get(&m.name),
    })).collect();
    let choices = super::session::default_roles(mons.len());
    let text = if note.is_empty() {
        mons.iter().map(|m| format!("{} at {},{}", m.name, m.x, m.y)).collect::<Vec<_>>().join(", ")
    } else {
        note.to_string()
    };
    emit(Event::new("sys.displays").title("Displays").text(text)
        .data(json!({"monitors": list, "mirrors": capture_list(&mirrors), "capture_choices": CAPTURE_CHOICES, "role_choices": choices, "pending_s": pending, "note": note})));
}

fn identify(mons: &[Mon]) {
    let ghost = std::env::var("THEOS_GHOST").unwrap_or_else(|_| "theos-ghost".into());
    for m in mons {
        let label = format!("{}\n{}", m.name, m.description);
        let _ = std::process::Command::new(&ghost).args(["--output", &m.name, "--identify", &label]).spawn();
    }
}

struct Pending {
    id: u64,
    previous: Layout,
    next: Layout,
    roles: Roles,
}

/// Run inside `theos session`. `relayout` asks the session to re-plan the
/// cockpit (after Keep).
pub fn listen(relayout: Sender<()>) {
    let pending: Arc<Mutex<Option<Pending>>> = Arc::new(Mutex::new(None));
    let mut counter = 0u64;
    loop {
        if let Ok(mut bus) = crate::client::Bus::connect() {
            if bus.call(&json!({"op": "subscribe", "kinds": ["human.displays"], "telemetry": false}), None).is_ok() {
                while let Ok(Some(v)) = bus.recv() {
                    if v["kind"] != "human.displays" {
                        continue;
                    }
                    counter += 1;
                    if let Err(e) = handle(&v["data"], &pending, counter, &relayout) {
                        report(None, &format!("{e:#}"));
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

fn revert(p: Pending) {
    if let Ok((mons, _)) = current() {
        set_positions(&mons, &p.previous);
    }
}

fn handle(d: &Value, pending: &Arc<Mutex<Option<Pending>>>, id: u64, relayout: &Sender<()>) -> Result<()> {
    let op = d["op"].as_str().unwrap_or("");
    match op {
        "query" | "open" => report(pending.lock().unwrap().as_ref().map(|_| CONFIRM_S), ""),
        "identify" => {
            identify(&current()?.0);
        }
        "capture" => {
            let (out, show) = (d["output"].as_str().unwrap_or(""), d["show"].as_str().unwrap_or(""));
            set_capture(out, show)?;
            let _ = relayout.send(());
            std::thread::sleep(Duration::from_millis(2500));
            let what = if show == "memory" { "the live RAM map" } else { "a copy of its screen" };
            report(pending.lock().unwrap().as_ref().map(|_| CONFIRM_S), &format!("Saved. {out} now shows {what}."));
        }
        "apply" => {
            let (mons, _) = current()?;
            let want: Layout = d["layout"].as_object().context("no layout")?.iter()
                .map(|(n, p)| Ok((n.clone(), (p["x"].as_i64().context("x")?, p["y"].as_i64().context("y")?))))
                .collect::<Result<_>>()?;
            let next = check(&want, &mons)?;
            let roles = check_roles(&d["roles"], &mons)?;
            let unmoved = mons.iter().all(|m| next.get(&m.name) == Some(&(m.x, m.y)));
            if unmoved && pending.lock().unwrap().is_none() {
                // Only roles changed: nothing on screen can get lost, so no countdown.
                save(&next, &roles)?;
                let _ = relayout.send(());
                std::thread::sleep(Duration::from_millis(1500));
                report(None, "Saved. The cockpit moved to the screens you chose.");
                return Ok(());
            }
            // A second Apply during the countdown keeps the original layout to go back to.
            let previous = pending.lock().unwrap().take().map(|p| p.previous)
                .unwrap_or_else(|| mons.iter().map(|m| (m.name.clone(), (m.x, m.y))).collect());
            set_positions(&mons, &next);
            *pending.lock().unwrap() = Some(Pending { id, previous, next, roles });
            std::thread::sleep(Duration::from_millis(300));
            report(Some(CONFIRM_S), &format!("Applied. Keep this layout? Reverting in {CONFIRM_S} s unless someone presses Keep."));
            let p = Arc::clone(pending);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(CONFIRM_S));
                let mut g = p.lock().unwrap();
                if g.as_ref().is_some_and(|x| x.id == id) {
                    revert(g.take().unwrap());
                    drop(g);
                    std::thread::sleep(Duration::from_millis(300));
                    report(None, "Nobody pressed Keep, so the previous layout is back.");
                }
            });
        }
        "keep" => {
            let p = pending.lock().unwrap().take().context("nothing to keep (the countdown ran out?)")?;
            save(&p.next, &p.roles)?;
            let _ = relayout.send(());
            std::thread::sleep(Duration::from_millis(1500));
            report(None, "Saved.");
        }
        "revert" => {
            if let Some(p) = pending.lock().unwrap().take() {
                revert(p);
                std::thread::sleep(Duration::from_millis(300));
            }
            report(None, "Reverted.");
        }
        other => bail!("unknown displays op {other:?}"),
    }
    Ok(())
}

/// `theos displays`: the monitors as the panel sees them, plus the saved layout.
pub fn list() -> Out {
    let (mons, mirrors) = current()?;
    let roles = super::session::current_roles().unwrap_or_default();
    let v: Vec<Value> = mons.iter().map(|m| json!({"name": m.name, "description": m.description, "x": m.x, "y": m.y, "w": m.w, "h": m.h, "role": roles.get(&m.name)})).collect();
    let pins = saved_roles();
    let saved: BTreeMap<String, Value> = saved().into_iter().map(|(n, (x, y))| (n.clone(), json!({"x": x, "y": y, "role": pins.get(&n)}))).collect();
    Ok(json!({"monitors": v, "mirrors": capture_list(&mirrors), "saved": saved, "saved_file": crate::paths::layout_file()}))
}

/// `theos displays open` (Super+P): ask the cockpit to open the panel.
pub fn open() -> Out {
    emit(Event::new("human.displays").title("Displays").text("open").data(json!({"op": "open"})));
    Ok(json!({"ok": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(name: &str, w: i64, h: i64) -> Mon {
        Mon { name: name.into(), description: String::new(), w, h, x: 0, y: 0, mode: "preferred".into(), scale: 1.0, transform: 0 }
    }
    fn lay(v: &[(&str, i64, i64)]) -> Layout {
        v.iter().map(|(n, x, y)| (n.to_string(), (*x, *y))).collect()
    }

    #[test]
    fn side_by_side_and_normalized() {
        let ms = [mon("A", 2560, 1440), mon("B", 1920, 1080)];
        let out = check(&lay(&[("A", 1920, 100), ("B", 0, 300)]), &ms).unwrap();
        assert_eq!(out, lay(&[("A", 1920, 0), ("B", 0, 200)]));
    }

    #[test]
    fn rejects_overlap_gap_and_missing() {
        let ms = [mon("A", 2560, 1440), mon("B", 1920, 1080)];
        assert!(check(&lay(&[("A", 0, 0), ("B", 2000, 0)]), &ms).unwrap_err().to_string().contains("overlap"));
        assert!(check(&lay(&[("A", 0, 0), ("B", 2600, 0)]), &ms).unwrap_err().to_string().contains("touch"));
        assert!(check(&lay(&[("A", 0, 0)]), &ms).unwrap_err().to_string().contains("no position"));
        // Corner-to-corner only is not touching.
        assert!(check(&lay(&[("A", 0, 0), ("B", 2560, 1440)]), &ms).is_err());
        // Stacked vertically is fine.
        assert!(check(&lay(&[("A", 0, 0), ("B", 300, 1440)]), &ms).is_ok());
    }

    #[test]
    fn role_pins() {
        let ms = [mon("A", 10, 10), mon("B", 10, 10)];
        assert_eq!(check_roles(&json!({"A": "desk", "B": "auto"}), &ms).unwrap(), Roles::from([("A".into(), "desk".into())]));
        assert!(check_roles(&json!({"A": "desk", "B": "desk"}), &ms).is_err());
        assert!(check_roles(&json!({"A": "hands"}), &ms).is_err()); // no HANDS with 2 screens
        assert!(check_roles(&Value::Null, &ms).unwrap().is_empty());
    }

    #[test]
    fn parses_hyprctl_and_skips_mirrors() {
        let all = json!([
            {"id": 1, "name": "DP-4", "description": "LG", "width": 2560, "height": 1440, "refreshRate": 143.97, "x": 0, "y": 0, "scale": 1.0, "transform": 0, "mirrorOf": "none", "disabled": false},
            {"name": "DP-5", "description": "Lenovo", "width": 1920, "height": 1080, "refreshRate": 60.0, "x": 2560, "y": 0, "scale": 1.25, "transform": 1, "mirrorOf": "none", "disabled": false},
            {"name": "HDMI-A-2", "description": "Elgato", "width": 1920, "height": 1080, "refreshRate": 60.0, "x": 0, "y": 0, "scale": 1.0, "transform": 0, "mirrorOf": "1", "disabled": false}
        ]);
        let (real, mirrors) = parse_monitors(&all, &[]);
        assert_eq!(real.len(), 2);
        assert_eq!(mirrors[0]["mirror_of"], "DP-4");
        assert_eq!((real[1].w, real[1].h), (864, 1536)); // rotated, scaled
        assert_eq!(rule(&real[0], 1920, 0), "DP-4,2560x1440@143.970,1920x0,1");
        assert_eq!(rule(&real[1], 0, 0), "DP-5,1920x1080@60.000,0x0,1.25,transform,1");
    }

    #[test]
    fn capture_output_showing_memory_stays_out_of_the_layout() {
        let all = json!([
            {"id": 1, "name": "DP-4", "description": "LG", "width": 2560, "height": 1440, "refreshRate": 240.0, "x": 0, "y": 0, "scale": 1.0, "transform": 0, "mirrorOf": "none", "disabled": false},
            {"id": 2, "name": "HDMI-A-2", "description": "Elgato", "width": 1920, "height": 1080, "refreshRate": 60.0, "x": 20000, "y": 0, "scale": 1.0, "transform": 0, "mirrorOf": "none", "disabled": false}
        ]);
        let (real, mirrors) = parse_monitors(&all, &["HDMI-A-2".to_string()]);
        assert_eq!(real.len(), 1);
        assert_eq!(mirrors[0]["name"], "HDMI-A-2");
        assert!(mirrors[0]["mirror_of"].is_null());
        // Without the capture list it would be a real monitor (and break the layout check).
        assert_eq!(parse_monitors(&all, &[]).0.len(), 2);
    }
}
