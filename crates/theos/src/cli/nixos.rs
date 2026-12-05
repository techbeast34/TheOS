//! Reconfiguring the machine, reversibly.
//!
//! The system is defined by the flake in /etc/theos. Changing the OS means
//! editing that flake and running `theos gen switch`; every switch is a new
//! generation that `theos gen rollback` (or the boot menu) can undo.

use super::{run_root, Out};
use crate::client::emit;
use crate::event::{clip, Event};
use anyhow::{bail, Result};
use clap::Subcommand;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

#[derive(Subcommand)]
pub enum GenCmd {
    /// All system generations, newest last.
    List,
    /// Build and activate the flake (default /etc/theos#HOST, HOST from /etc/theos-local/host, else rig).
    Switch {
        #[arg(long, default_value = "/etc/theos")]
        flake: String,
        /// Build only; activate on next boot.
        #[arg(long)]
        boot: bool,
    },
    /// Activate the previous generation.
    Rollback,
    /// Package-level diff between two generations (default: previous → current).
    Diff { from: Option<u64>, to: Option<u64> },
}

#[derive(Subcommand)]
pub enum SnapCmd {
    /// Snapshots of /home.
    List,
    /// Take a snapshot now.
    Create { label: Vec<String> },
}

const PROFILES: &str = "/nix/var/nix/profiles";

pub fn generations() -> Vec<(u64, std::time::SystemTime)> {
    let mut v: Vec<_> = std::fs::read_dir(PROFILES)
        .map(|d| {
            d.flatten()
                .filter_map(|e| {
                    let n = crate::probe::parse_generation(e.file_name().to_str()?)?;
                    Some((n, e.path().symlink_metadata().ok()?.modified().ok()?))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|g| g.0);
    v
}

/// Run a long command, streaming its output to the bus so the humans can
/// watch a rebuild scroll by. Returns (success, last lines).
fn stream(title: &str, prog: &str, args: &[&str]) -> Result<(bool, Vec<String>)> {
    let root = unsafe { libc::geteuid() } == 0;
    let mut c = if root { Command::new(prog) } else { let mut c = Command::new("sudo"); c.arg("-n").arg(prog); c };
    let mut child = c.args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    // nixos-rebuild talks on stderr; merge both.
    let err = child.stderr.take().unwrap();
    let errs = std::thread::spawn(move || BufReader::new(err).lines().map_while(Result::ok).collect::<Vec<_>>());
    let mut tail: Vec<String> = vec![];
    for line in BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
        tail.push(line);
    }
    let errs = errs.join().unwrap_or_default();
    for line in errs.iter().filter(|l| !l.trim().is_empty()) {
        emit(Event::new("act.gen.log").title(title).text(clip(line, 300)));
    }
    tail.extend(errs);
    let ok = child.wait()?.success();
    let skip = tail.len().saturating_sub(40);
    Ok((ok, tail.split_off(skip)))
}

/// check name → ok, from `theos doctor`.
fn health() -> std::collections::BTreeMap<String, bool> {
    super::system::doctor().ok()
        .and_then(|d| d["checks"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|c| Some((c["check"].as_str()?.to_string(), c["ok"].as_bool()?)))
        .collect()
}

/// Checks that were green before and red after.
pub fn regressions(before: &std::collections::BTreeMap<String, bool>, after: &std::collections::BTreeMap<String, bool>) -> Vec<String> {
    before.iter().filter(|(k, ok)| **ok && !after.get(*k).copied().unwrap_or(false)).map(|(k, _)| k.clone()).collect()
}

/// After a switch: give restarted services a moment, then compare health.
/// On 2026-12-01 a switch died mid-activation and left theosd stopped for
/// hours; nothing noticed, because nothing looked.
fn post_check(before: &std::collections::BTreeMap<String, bool>) -> Value {
    let mut after = health();
    for _ in 0..10 {
        if regressions(before, &after).is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
        after = health();
    }
    let r = regressions(before, &after);
    if !r.is_empty() {
        emit(Event::new("sys.warn").title("Update broke something")
            .text(format!("After the system update these checks went red: {}. Claude: `theos doctor`.", r.join(", "))));
    }
    json!({"ok": r.is_empty(), "regressions": r})
}

/// After any rebuild: flush the writes to the (USB flash) ESP, then make sure
/// every boot entry can still find its kernel. A rebuild that "succeeds" but
/// leaves the boot menu broken is only discovered at the next reboot.
fn boot_files_after_switch() -> Value {
    let _ = std::process::Command::new("sync").status();
    match crate::bootfiles::check_privileged(std::path::Path::new("/boot")) {
        Ok(v) => {
            if v["ok"] != true {
                emit(Event::new("sys.warn").title("Boot menu is broken")
                    .text(format!("The next reboot would fail. {}", crate::bootfiles::summary(&v))));
            }
            v
        }
        Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
    }
}

pub fn gen(cmd: GenCmd) -> Out {
    match cmd {
        GenCmd::List => {
            let cur = crate::probe::nixos_generation();
            let g: Vec<Value> = generations()
                .into_iter()
                .map(|(n, t)| json!({"generation": n, "current": Some(n) == cur,
                                     "created": chrono::DateTime::<chrono::Local>::from(t).to_rfc3339()}))
                .collect();
            Ok(json!({"current": cur, "generations": g}))
        }
        GenCmd::Switch { flake, boot } => {
            let flake = with_host(&flake, std::fs::read_to_string("/etc/theos-local/host").ok().as_deref());
            let health_before = (!boot).then(health);
            let before = crate::probe::nixos_generation();
            let verb = if boot { "boot" } else { "switch" };
            emit(Event::new("act.gen").title("REBUILDING SYSTEM").text(format!("nixos-rebuild {verb} --impure --flake {flake}")));
            // --impure: lets nix/modules/theos/local.nix read /etc/theos-local.
            let (ok, tail) = stream("rebuild", "nixos-rebuild", &[verb, "--impure", "--flake", &flake])?;
            let after = crate::probe::nixos_generation();
            emit(Event::new("act.gen").title(if ok { "system rebuilt" } else { "REBUILD FAILED" })
                .text(format!("generation {before:?} → {after:?}")).data(json!({"ok": ok})));
            let post = health_before.map(|b| post_check(&b));
            let boot = boot_files_after_switch();
            Ok(json!({"ok": ok, "from": before, "to": after, "health": post, "boot_files": boot, "tail": tail}))
        }
        GenCmd::Rollback => {
            let health_before = health();
            let before = crate::probe::nixos_generation();
            let (ok, tail) = stream("rollback", "nixos-rebuild", &["switch", "--rollback"])?;
            let after = crate::probe::nixos_generation();
            emit(Event::new("act.gen").title("ROLLBACK").text(format!("generation {before:?} → {after:?}")).data(json!({"ok": ok})));
            let post = post_check(&health_before);
            let boot = boot_files_after_switch();
            Ok(json!({"ok": ok, "from": before, "to": after, "health": post, "boot_files": boot, "tail": tail}))
        }
        GenCmd::Diff { from, to } => {
            let gens = generations();
            let cur = crate::probe::nixos_generation().or(gens.last().map(|g| g.0));
            let to = to.or(cur);
            let from = from.or_else(|| gens.iter().map(|g| g.0).filter(|g| Some(*g) < to).max());
            let (Some(f), Some(t)) = (from, to) else { bail!("need two generations to diff") };
            let out = super::run_cmd("nix", &["store", "diff-closures",
                &format!("{PROFILES}/system-{f}-link"), &format!("{PROFILES}/system-{t}-link")])?;
            Ok(json!({"from": f, "to": t, "changes": out.lines().collect::<Vec<_>>()}))
        }
    }
}

pub fn snap(cmd: SnapCmd) -> Out {
    match cmd {
        SnapCmd::List => {
            let out = run_root("snapper", &["--jsonout", "-c", "home", "list"])?;
            Ok(serde_json::from_str(&out)?)
        }
        SnapCmd::Create { label } => {
            let label = if label.is_empty() { "theos".to_string() } else { label.join(" ") };
            let n = run_root("snapper", &["-c", "home", "create", "-d", &label, "--print-number", "--cleanup-algorithm", "number"])?;
            emit(Event::new("act.snap").title("snapshot").text(format!("/home snapshot #{} — {label}", n.trim())));
            Ok(json!({"ok": true, "number": n.trim().parse::<u64>().ok(), "label": label}))
        }
    }
}

/// `/etc/theos` → `/etc/theos#HOST`: the host theos-install recorded, else the rig.
fn with_host(flake: &str, recorded: Option<&str>) -> String {
    if flake.contains('#') {
        return flake.to_string();
    }
    let host = recorded.map(str::trim).filter(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    format!("{flake}#{}", host.unwrap_or("rig"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_picks_the_installed_host() {
        assert_eq!(with_host("/etc/theos", None), "/etc/theos#rig");
        assert_eq!(with_host("/etc/theos", Some("generic\n")), "/etc/theos#generic");
        assert_eq!(with_host("/etc/theos", Some("bad host;rm")), "/etc/theos#rig");
        assert_eq!(with_host("/etc/theos#vm", Some("generic")), "/etc/theos#vm");
    }
    use std::collections::BTreeMap;

    #[test]
    fn regressions_are_green_to_red_only() {
        let b = BTreeMap::from([("theosd".to_string(), true), ("brain-session".to_string(), false), ("nvidia".to_string(), true)]);
        let a = BTreeMap::from([("theosd".to_string(), false), ("brain-session".to_string(), false)]);
        assert_eq!(regressions(&b, &a), vec!["nvidia".to_string(), "theosd".to_string()]);
        assert!(regressions(&b, &b).is_empty());
    }
}
