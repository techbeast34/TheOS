//! Pausing the brain. Claude Code runs in the systemd user unit
//! `theos-brain.service`; freezing that unit's cgroup stops Claude *and*
//! every command it started, instantly, without killing anything.

use super::Hub;
#[cfg_attr(test, allow(unused_imports))]
use crate::event::Event;
use anyhow::{bail, Context, Result};
#[cfg_attr(test, allow(unused_imports))]
use serde_json::json;
use std::path::{Path, PathBuf};
#[cfg_attr(test, allow(unused_imports))]
use std::sync::atomic::Ordering;

/// Find the cgroup directory of the brain unit.
pub fn cgroup() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("THEOS_BRAIN_CGROUP") {
        return Some(PathBuf::from(p));
    }
    // The resident brain, or on a resume-arm boot the resume session instead.
    [crate::paths::brain_unit(), "theos-resume-prompt.service".to_string()]
        .iter()
        .find_map(|u| find(Path::new("/sys/fs/cgroup/user.slice"), u, 0))
}

/// Whether Claude itself (the tmux pane process) lives inside `cgroup()`,
/// i.e. whether freezing that cgroup actually freezes Claude. tmux built
/// with systemd support moves every pane into its own `tmux-spawn-*.scope`,
/// which silently defeats the pause key; brain.nix builds tmux without it.
pub fn contained() -> Result<String> {
    let dir = cgroup().context("no brain cgroup")?;
    let rel = format!("/{}", dir.strip_prefix("/sys/fs/cgroup")?.display());
    let (sock, sess) = crate::paths::brain_tmux();
    let out = std::process::Command::new("tmux").args(["-L", &sock, "list-panes", "-s", "-t", &sess, "-F", "#{pane_pid}"]).output()?;
    let mut n = 0;
    for pid in String::from_utf8_lossy(&out.stdout).split_whitespace() {
        let cg = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
        let cg = cg.trim().trim_start_matches("0::");
        if !cg.starts_with(&rel) {
            bail!("pane pid {pid} is in {cg}, outside {rel}: the pause key would not freeze it");
        }
        n += 1;
    }
    if n == 0 {
        bail!("no panes in tmux -L {sock} session {sess}");
    }
    Ok(format!("{n} pane(s) inside {rel}"))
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
    // A test that reached this would freeze the live brain's cgroup, and itself with it.
    #[cfg(test)]
    {
        let _ = (hub, op, uid);
        bail!("set_paused is disabled in tests (use Hub::set_pause_backend)");
    }
    #[cfg(not(test))]
    set_paused_real(hub, op, uid)
}

#[cfg(not(test))]
fn set_paused_real(hub: &Hub, op: &str, uid: Option<u32>) -> Result<bool> {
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
