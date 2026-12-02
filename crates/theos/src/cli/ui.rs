//! Reading (and driving) GUI apps as structured text via AT-SPI, instead of
//! screenshots and guessed coordinates.
//!
//! Only apps that implement the AT-SPI accessibility interfaces show up here
//! — most GTK and Qt apps do; Chromium can if its own accessibility is
//! triggered; Wine/Proton games generally don't. For everything else,
//! `theos screen shot` + `theos input click` is still the fallback.
//!
//! Coordinates from AT-SPI's "Screen" coord type are not guaranteed to be
//! Hyprland's global layout coordinates under Wayland (a pure-Wayland client
//! doesn't know its own position on screen) — `tree` reports both what
//! AT-SPI returned and the owning window's position from Hyprland, so the
//! caller can tell whether they already line up or need combining.

use super::Out;
use crate::client::emit;
use crate::event::Event;
use anyhow::{bail, Context, Result};
use atspi::proxy::accessible::AccessibleProxy;
use atspi::proxy::proxy_ext::ProxyExt;
use atspi::{AccessibilityConnection, CoordType};
use clap::Subcommand;
use serde_json::{json, Value};
use std::collections::VecDeque;
use atspi::zbus::Connection;

#[derive(Subcommand)]
pub enum UiCmd {
    /// Applications currently registered with the accessibility bus.
    Apps,
    /// An application's accessible-object tree, as a flat list of nodes.
    Tree {
        /// Bus name from `theos ui apps` (a unique name like ":1.87", or an
        /// app's well-known name if it has one).
        app: String,
        #[arg(long, default_value_t = 8)]
        depth: usize,
        #[arg(long, default_value_t = 500)]
        max: usize,
    },
    /// Invoke an accessible action (e.g. "click", "press") directly, no
    /// synthetic input needed.
    Invoke {
        app: String,
        /// Object path from `theos ui tree`.
        path: String,
        /// Action name (from the node's `actions` list) or a 0-based index.
        action: String,
    },
}

async fn connect() -> Result<AccessibilityConnection> {
    atspi::connection::set_session_accessibility(true)
        .await
        .context("telling apps accessibility is wanted (org.a11y.Status IsEnabled)")?;
    AccessibilityConnection::new()
        .await
        .context("connecting to the AT-SPI bus (is at-spi2-core installed and dbus running?)")
}

/// Build a proxy from a plain (bus name, object path) pair, tied only to
/// `conn`'s lifetime — unlike `ObjectRefExt::as_accessible_proxy`, whose
/// result borrows from the `ObjectRef` itself, which doesn't outlive a
/// single loop iteration when walking a tree breadth-first.
async fn resolve<'c>(conn: &'c Connection, destination: String, path: String) -> Result<AccessibleProxy<'c>> {
    Ok(AccessibleProxy::builder(conn)
        .destination(destination)?
        .path(path)?
        .cache_properties(atspi::zbus::proxy::CacheProperties::No)
        .build()
        .await?)
}

/// (bus name, object path) of a child, cheaply cloned out of its `ObjectRef`.
fn ref_key(r: &atspi::ObjectRefOwned) -> Option<(String, String)> {
    Some((r.name_as_str()?.to_string(), r.path_as_str().to_string()))
}

pub fn run(cmd: UiCmd) -> Out {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        match cmd {
            UiCmd::Apps => apps().await,
            UiCmd::Tree { app, depth, max } => tree(&app, depth, max).await,
            UiCmd::Invoke { app, path, action } => invoke(&app, &path, &action).await,
        }
    })
}

/// For `theos doctor`: can we reach the AT-SPI bus at all, and how many
/// applications are on it right now. Doesn't fail just because 0 apps are
/// registered — that's normal if nothing accessible is currently open.
pub async fn doctor_check() -> Result<usize> {
    let a11y = connect().await?;
    let root = a11y.root_accessible_on_registry().await.context("reading the registry root")?;
    Ok(root.get_children().await.context("listing registered applications")?.len())
}

async fn apps() -> Out {
    let a11y = connect().await?;
    let root = a11y.root_accessible_on_registry().await.context("reading the registry root")?;
    let children = root.get_children().await.context("listing registered applications")?;
    let mut out = vec![];
    for c in &children {
        let Some((bus_name, path)) = ref_key(c) else { continue };
        let Ok(p) = resolve(a11y.connection(), bus_name.clone(), path).await else { continue };
        out.push(json!({"bus_name": bus_name, "name": p.name().await.unwrap_or_default()}));
    }
    Ok(json!({"count": out.len(), "apps": out}))
}

/// One flattened accessible-object node.
async fn node_json(p: &AccessibleProxy<'_>, parent_path: &str, depth: usize) -> Value {
    let name = p.name().await.unwrap_or_default();
    let role_name = p.get_role_name().await.unwrap_or_default();
    let states: Vec<String> = p.get_state().await.map(|s| s.iter().map(|x| format!("{x:?}")).collect()).unwrap_or_default();
    let path = p.inner().path().as_str().to_string();

    let mut extents = Value::Null;
    let mut actions = Value::Null;
    if let Ok(proxies) = p.proxies().await {
        if let Ok(c) = proxies.component().await {
            if let Ok((x, y, w, h)) = c.get_extents(CoordType::Screen).await {
                extents = json!({"x": x, "y": y, "w": w, "h": h, "coord_type": "window-relative"});
            }
        }
        if let Ok(a) = proxies.action().await {
            if let Ok(names) = a.get_actions().await {
                actions = json!(names.iter().map(|a| a.name.clone()).collect::<Vec<_>>());
            }
        }
    }
    json!({
        "path": path, "parent": parent_path, "depth": depth,
        "role": role_name, "name": name, "states": states,
        "extents": extents, "actions": actions,
    })
}

async fn tree(app: &str, depth: usize, max: usize) -> Out {
    let a11y = connect().await?;
    let conn = a11y.connection();

    let mut out = vec![];
    // (bus name, object path, parent path, depth) — plain owned strings, so
    // nothing here is tied to a proxy's borrow and queuing across iterations
    // is just normal ownership, no lifetime gymnastics.
    let mut q: VecDeque<(String, String, String, usize)> = VecDeque::new();
    q.push_back((app.to_string(), "/org/a11y/atspi/accessible/root".to_string(), String::new(), 0));
    let mut truncated = false;
    while let Some((bus_name, path, parent_path, d)) = q.pop_front() {
        if out.len() >= max {
            truncated = true;
            break;
        }
        let p = match resolve(conn, bus_name.clone(), path.clone()).await {
            Ok(p) => p,
            Err(e) if d == 0 => {
                return Err(e).with_context(|| format!("no such application on the accessibility bus: {app:?} (see `theos ui apps`)"))
            }
            Err(_) => continue, // a descendant vanished mid-walk; skip it, not fatal
        };
        out.push(node_json(&p, &parent_path, d).await);
        if d >= depth {
            continue;
        }
        if let Ok(children) = p.get_children().await {
            for c in &children {
                if let Some((cbus, cpath)) = ref_key(c) {
                    q.push_back((cbus, cpath, path.clone(), d + 1));
                }
            }
        }
    }
    // AT-SPI extents are window-relative under Wayland. Find the app's
    // Hyprland window (by the bus connection's pid) and add its position,
    // so `global` can go straight to `theos input click`.
    let window = match atspi::zbus::fdo::DBusProxy::new(conn).await {
        Ok(dbus) => match atspi::zbus::names::BusName::try_from(app) {
            Ok(name) => dbus.get_connection_unix_process_id(name).await.ok(),
            Err(_) => None,
        },
        Err(_) => None,
    }
    .and_then(|pid| {
        let clients = super::desktop::hypr(&["clients"]).ok()?;
        let frame = out.iter().find(|n| n["role"] == "frame" || n["role"] == "window").map(|n| (n["extents"]["w"].as_i64(), n["extents"]["h"].as_i64()));
        pick_window(clients.as_array()?, pid, frame)
    });
    let reliable = window.as_ref().is_some_and(|w| coords_reliable(&out, w["size"][0].as_i64().unwrap_or(0), w["size"][1].as_i64().unwrap_or(0)));
    if let (Some(w), true) = (&window, reliable) {
        add_global(&mut out, w["at"][0].as_i64().unwrap_or(0), w["at"][1].as_i64().unwrap_or(0));
    }
    emit(Event::new("act.ui.tree").title("accessibility tree").text(format!("{app}: {} nodes", out.len())));
    Ok(json!({"app": app, "count": out.len(), "truncated": truncated,
              "coords": if reliable { json!({"reliable": true, "note": "nodes[].global is desktop-global; global.center can go to `theos input click`"}) }
                        else { json!({"reliable": false, "note": "this app's accessible positions are missing or implausible (GTK4 often reports bogus ones); use `invoke`, or a screenshot for positions"}) },
              "window": window.map(|w| json!({"address": w["address"], "at": w["at"], "size": w["size"], "workspace": w["workspace"]["name"]})),
              "nodes": out}))
}

/// The Hyprland window belonging to `pid`. With several, prefer the one
/// whose size matches the accessible frame's.
fn pick_window(clients: &[Value], pid: u32, frame: Option<(Option<i64>, Option<i64>)>) -> Option<Value> {
    let mine: Vec<&Value> = clients.iter().filter(|c| c["pid"].as_u64() == Some(pid as u64)).collect();
    if let Some((Some(w), Some(h))) = frame {
        if let Some(c) = mine.iter().find(|c| c["size"][0].as_i64() == Some(w) && c["size"][1].as_i64() == Some(h)) {
            return Some((*c).clone());
        }
    }
    mine.first().map(|c| (*c).clone())
}

/// Whether an app's window-relative extents can be trusted: most sized
/// nodes lie inside the window, and distinct widgets don't collapse onto
/// one rectangle (GTK4 pavucontrol reported all five tabs at 0,0 24x7).
fn coords_reliable(nodes: &[Value], win_w: i64, win_h: i64) -> bool {
    let rects: Vec<(i64, i64, i64, i64, String)> = nodes.iter().skip(1).filter_map(|n| {
        let e = &n["extents"];
        let r = (e["x"].as_i64()?, e["y"].as_i64()?, e["w"].as_i64()?, e["h"].as_i64()?);
        (r.2 > 0 && r.3 > 0 && !hidden_pos(r.0, r.1)).then(|| (r.0, r.1, r.2, r.3, n["name"].as_str().unwrap_or("").to_string()))
    }).collect();
    if rects.len() < 2 {
        return false;
    }
    let inside = rects.iter().filter(|r| r.0 >= 0 && r.1 >= 0 && r.0 + r.2 <= win_w && r.1 + r.3 <= win_h).count();
    let collisions = rects.iter().filter(|a| rects.iter().any(|b| (a.0, a.1, a.2, a.3) == (b.0, b.1, b.2, b.3) && !a.4.is_empty() && !b.4.is_empty() && a.4 != b.4)).count();
    inside * 10 >= rects.len() * 8 && collisions * 4 <= rects.len()
}

/// GTK3 reports unmapped widgets at i32::MIN.
fn hidden_pos(x: i64, y: i64) -> bool {
    x <= i32::MIN as i64 / 2 || y <= i32::MIN as i64 / 2
}

/// Add desktop-global coordinates (and a click point) next to each node's window-relative extents.
fn add_global(nodes: &mut [Value], wx: i64, wy: i64) {
    for n in nodes {
        let e = &n["extents"];
        if let (Some(x), Some(y), Some(w), Some(h)) = (e["x"].as_i64(), e["y"].as_i64(), e["w"].as_i64(), e["h"].as_i64()) {
            if hidden_pos(x, y) || w <= 0 || h <= 0 {
                continue;
            }
            n["global"] = json!({"x": x + wx, "y": y + wy, "w": w, "h": h, "center": [x + wx + w / 2, y + wy + h / 2]});
        }
    }
}

async fn invoke(app: &str, path: &str, action: &str) -> Out {
    let a11y = connect().await?;
    let conn = a11y.connection();
    let target = AccessibleProxy::builder(conn)
        .destination(app.to_owned())
        .context("not a valid bus name")?
        .path(path.to_owned())
        .context("not a valid object path")?
        .cache_properties(atspi::zbus::proxy::CacheProperties::No)
        .build()
        .await
        .with_context(|| format!("no such object: {app} {path}"))?;
    let actions = target.proxies().await?.action().await.context("this object has no Action interface")?;
    let names = actions.get_actions().await?;
    let index = match action.parse::<i32>() {
        Ok(i) => i,
        Err(_) => names
            .iter()
            .position(|a| a.name.eq_ignore_ascii_case(action))
            .map(|i| i as i32)
            .ok_or_else(|| anyhow::anyhow!("no action {action:?}; has: {:?}", names.iter().map(|a| &a.name).collect::<Vec<_>>()))?,
    };
    let ok = actions.do_action(index).await.context("DoAction")?;
    if !ok {
        bail!("the application refused the action (DoAction returned false)");
    }
    emit(Event::new("act.ui.invoke").title("UI action").text(format!("{app} {path}: {action}")).data(json!({"app": app, "path": path, "action": action})));
    Ok(json!({"ok": true}))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_window_by_pid_and_frame_size() {
        let c = vec![
            json!({"pid": 5, "at": [0, 0], "size": [100, 100], "address": "a"}),
            json!({"pid": 7, "at": [10, 10], "size": [300, 200], "address": "b"}),
            json!({"pid": 7, "at": [2560, 40], "size": [797, 210], "address": "c"}),
        ];
        assert_eq!(pick_window(&c, 7, Some((Some(797), Some(210)))).unwrap()["address"], "c");
        assert_eq!(pick_window(&c, 7, None).unwrap()["address"], "b");
        assert!(pick_window(&c, 9, None).is_none());
    }

    #[test]
    fn rejects_gtk4_style_bogus_extents() {
        let tab = |name: &str| json!({"name": name, "extents": {"x": 0, "y": 0, "w": 24, "h": 7}});
        let bogus = vec![json!({"name": "win"}), tab("Playback"), tab("Recording"), tab("Output"), tab("Input"),
                         json!({"name": "Page 2", "extents": {"x": 0, "y": 0, "w": 1600119392, "h": 30593}})];
        assert!(!coords_reliable(&bogus, 2544, 1424));
        let good = vec![json!({"name": "win"}),
            json!({"name": "Load config", "extents": {"x": 442, "y": 176, "w": 80, "h": 30}}),
            json!({"name": "Open crash report directory", "extents": {"x": 528, "y": 176, "w": 170, "h": 30}}),
            json!({"name": "Ok, close this", "extents": {"x": 704, "y": 176, "w": 89, "h": 30}})];
        assert!(coords_reliable(&good, 797, 210));
        // GTK3: hidden widgets at i32::MIN don't count against an otherwise sane tree.
        let mut gtk3 = good.clone();
        gtk3.push(json!({"name": "", "extents": {"x": -2147483648i64, "y": -2147483648i64, "w": 1266, "h": 1}}));
        gtk3.push(json!({"name": "", "extents": {"x": -2147483648i64, "y": -2147483648i64, "w": 1, "h": 34}}));
        assert!(coords_reliable(&gtk3, 797, 210));
        let mut g = gtk3.clone();
        add_global(&mut g, 100, 0);
        assert!(g[4].get("global").is_none());
        // A container and the named widget inside it legitimately share a rect.
        let mut nested = gtk3.clone();
        nested.push(json!({"name": "", "extents": {"x": 442, "y": 176, "w": 80, "h": 30}}));
        assert!(coords_reliable(&nested, 797, 210));
    }

    #[test]
    fn adds_global_click_points() {
        let mut n = vec![json!({"extents": {"x": 442, "y": 176, "w": 80, "h": 30}}), json!({"extents": null})];
        add_global(&mut n, 2560, 40);
        assert_eq!(n[0]["global"]["center"], json!([3042, 231]));
        assert!(n[1].get("global").is_none());
    }
}
