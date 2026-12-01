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
                extents = json!({"x": x, "y": y, "w": w, "h": h, "coord_type": "screen"});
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
    emit(Event::new("act.ui.tree").title("accessibility tree").text(format!("{app}: {} nodes", out.len())));
    Ok(json!({"app": app, "count": out.len(), "truncated": truncated, "nodes": out}))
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

