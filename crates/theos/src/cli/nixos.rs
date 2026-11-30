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
    /// Build and activate the flake (default /etc/theos#rig).
    Switch {
        #[arg(long, default_value = "/etc/theos#rig")]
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
            let before = crate::probe::nixos_generation();
            let verb = if boot { "boot" } else { "switch" };
            emit(Event::new("act.gen").title("REBUILDING SYSTEM").text(format!("nixos-rebuild {verb} --flake {flake}")));
            let (ok, tail) = stream("rebuild", "nixos-rebuild", &[verb, "--flake", &flake])?;
            let after = crate::probe::nixos_generation();
            emit(Event::new("act.gen").title(if ok { "system rebuilt" } else { "REBUILD FAILED" })
                .text(format!("generation {before:?} → {after:?}")).data(json!({"ok": ok})));
            Ok(json!({"ok": ok, "from": before, "to": after, "tail": tail}))
        }
        GenCmd::Rollback => {
            let before = crate::probe::nixos_generation();
            let (ok, tail) = stream("rollback", "nixos-rebuild", &["switch", "--rollback"])?;
            let after = crate::probe::nixos_generation();
            emit(Event::new("act.gen").title("ROLLBACK").text(format!("generation {before:?} → {after:?}")).data(json!({"ok": ok})));
            Ok(json!({"ok": ok, "from": before, "to": after, "tail": tail}))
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
