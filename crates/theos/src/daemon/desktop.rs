//! Desktop health: notice when Hyprland crashes or comes back in safe mode.
//!
//! On 2026-12-01 Hyprland aborted on resume from suspend, and start-hyprland
//! relaunched it with `--safe-mode`, without TheOS's config (no cockpit
//! roles or keybinds; hyprctl in Lua mode). Nobody (Claude included) knew
//! until a human said "the desktop bugged out". This watches for that and
//! puts it on the bus as a `sys.warn`, which the cockpit shows as an alarm.
//! Recovery is deliberate (`theos desktop recover`), never automatic:
//! restarting the compositor kills every app on the desktop, including a
//! Claude running in a desktop terminal.

use super::Hub;
use crate::event::Event;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Running Hyprland compositors: (pid, safe_mode).
pub fn hyprland_procs(proc_root: &Path) -> Vec<(u32, bool)> {
    let mut out = vec![];
    for e in std::fs::read_dir(proc_root).into_iter().flatten().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        let Ok(raw) = std::fs::read(e.path().join("cmdline")) else { continue };
        let args: Vec<String> = raw.split(|b| *b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
        let is_hypr = args.first().is_some_and(|a0| a0.rsplit('/').next() == Some("Hyprland"));
        if is_hypr {
            out.push((pid, args.iter().any(|a| a == "--safe-mode")));
        }
    }
    out.sort();
    out
}

/// Hyprland crash reports under every home directory.
pub fn crash_reports(home_root: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(home_root).into_iter().flatten().flatten()
        .flat_map(|h| std::fs::read_dir(h.path().join(".cache/hyprland")).into_iter().flatten().flatten())
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("hyprlandCrashReport")))
        .collect();
    v.sort();
    v
}

/// The signal line and the first frames after the crash handler.
pub fn crash_summary(report: &str) -> Value {
    let signal = report.lines().find(|l| l.contains("received signal")).map(|l| l.trim().to_string());
    let frames: Vec<String> = report.lines().map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("??") && l.contains('(') && !l.contains('|'))
        .skip_while(|l| !l.starts_with("handleUnrecoverableSignal"))
        .skip(1)
        .take(3)
        .map(|l| crate::event::clip(l, 120))
        .collect();
    json!({"signal": signal, "top_frames": frames})
}

pub async fn run(hub: Arc<Hub>) {
    let homes = PathBuf::from("/home");
    let mut seen: HashSet<PathBuf> = crash_reports(&homes).into_iter().collect();
    let mut warned_safe: Option<u32> = None;
    loop {
        tokio::time::sleep(Duration::from_secs(10)).await;
        for r in crash_reports(&homes) {
            if seen.insert(r.clone()) {
                let s = crash_summary(&std::fs::read_to_string(&r).unwrap_or_default());
                hub.emit(Event::new("sys.warn").title("Desktop crashed")
                    .text(format!("Hyprland crashed ({}). Report: {}", s["signal"].as_str().unwrap_or("unknown signal"), r.display()))
                    .data(json!({"report": r, "summary": s})));
            }
        }
        match hyprland_procs(Path::new("/proc")).into_iter().find(|(_, safe)| *safe) {
            Some((pid, _)) if warned_safe != Some(pid) => {
                warned_safe = Some(pid);
                hub.emit(Event::new("sys.warn").title("Desktop in safe mode")
                    .text("Hyprland restarted in safe mode after a crash: TheOS's layout and keys are not loaded. Claude: `theos desktop recover`.")
                    .data(json!({"pid": pid})));
            }
            Some(_) => {}
            None => warned_safe = None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_hyprland_and_safe_mode() {
        let d = tempfile::tempdir().unwrap();
        for (pid, argv) in [("10", "/nix/store/x-hyprland/bin/Hyprland\0--watchdog-fd\04\0--safe-mode\0"),
                            ("11", "start-hyprland\0"), ("12", "/bin/Hyprland\0"), ("self", "x\0")] {
            std::fs::create_dir(d.path().join(pid)).unwrap();
            std::fs::write(d.path().join(pid).join("cmdline"), argv).unwrap();
        }
        assert_eq!(hyprland_procs(d.path()), vec![(10, true), (12, false)]);
    }

    #[test]
    fn summarizes_a_real_report_shape() {
        let r = "Hyprland received signal 6(ABRT)\nBacktrace:\n\t# | /x/Hyprland(_Z12getBacktracev+0x5c) [0x1]\n\t\tgetBacktrace()\n\t\t??:?\n\t\tCrashReporter::createAndSaveCrash(int)\n\t\thandleUnrecoverableSignal(int)\n\t\tRender::GL::CHyprOpenGLImpl::begin(Foo)\n\t\tRender::IHyprRenderer::renderMonitor(Bar)\n";
        let s = crash_summary(r);
        assert_eq!(s["signal"], "Hyprland received signal 6(ABRT)");
        assert_eq!(s["top_frames"][0], "Render::GL::CHyprOpenGLImpl::begin(Foo)");
        assert_eq!(s["top_frames"].as_array().unwrap().len(), 2);
    }
}
