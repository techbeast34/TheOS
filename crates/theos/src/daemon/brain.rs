//! Pausing the brain. Claude Code runs in the systemd user unit
//! `theos-brain.service`; freezing that unit's cgroup stops Claude *and*
//! every command it started, instantly, without killing anything.

use super::Hub;
use crate::event::Event;
use anyhow::{bail, Context, Result};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

/// Find the cgroup directory of the brain unit.
pub fn cgroup() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("THEOS_BRAIN_CGROUP") {
        return Some(PathBuf::from(p));
    }
    find(Path::new("/sys/fs/cgroup/user.slice"), &crate::paths::brain_unit(), 0)
}

fn find(dir: &Path, name: &str, depth: u32) -> Option<PathBuf> {
    if depth > 6 {
        return None;
    }
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        if e.file_name() == name {
            return Some(e.path());
        }
        if let Some(p) = find(&e.path(), name, depth + 1) {
            return Some(p);
        }
    }
    None
}

/// op: "pause" | "resume" | "toggle". Returns the new paused state.
pub fn set_paused(hub: &Hub, op: &str, uid: Option<u32>) -> Result<bool> {
    let want = match op {
        "pause" => true,
        "resume" => false,
        _ => !hub.paused.load(Ordering::Relaxed),
    };
    let note = match cgroup() {
        Some(dir) => {
            std::fs::write(dir.join("cgroup.freeze"), if want { "1" } else { "0" })
                .with_context(|| format!("writing {}/cgroup.freeze", dir.display()))?;
            format!("cgroup {}", dir.display())
        }
        None if std::env::var_os("THEOS_DEV").is_some() => "dev mode: no brain cgroup, display only".to_string(),
        None => bail!("brain cgroup ({}) not found — is the brain running?", crate::paths::brain_unit()),
    };
    hub.paused.store(want, Ordering::Relaxed);
    let mut ev = Event::new(if want { "human.pause" } else { "human.resume" })
        .title(if want { "Brain paused" } else { "Brain resumed" })
        .text(if want {
            "Claude is frozen mid-thought. Nothing it started is running. Press Super+Escape to resume."
        } else {
            "Claude is running again."
        })
        .data(json!({"via": note}));
    ev.uid = uid;
    hub.emit(ev);
    Ok(want)
}
