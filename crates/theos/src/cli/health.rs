//! `theos desktop status|recover`: see daemon/desktop.rs for why.

use super::{run_cmd, Out};
use crate::client::emit;
use crate::daemon::desktop::{crash_reports, crash_summary, hyprland_procs};
use crate::event::Event;
use anyhow::bail;
use clap::Subcommand;
use serde_json::json;
use std::path::Path;

#[derive(Subcommand)]
pub enum DesktopCmd {
    /// Is Hyprland running, and in safe mode? Latest crash report.
    Status,
    /// Restart the desktop (greetd autologin → Hyprland with TheOS's config).
    /// Kills every app on the desktop. Refuses to run from inside the
    /// desktop session (it would kill its own caller) unless --force.
    Recover {
        #[arg(long)]
        force: bool,
    },
}

pub fn run(cmd: DesktopCmd) -> Out {
    match cmd {
        DesktopCmd::Status => {
            let latest = crash_reports(Path::new("/home")).pop();
            Ok(json!({
                "hyprland": hyprland_procs(Path::new("/proc")).iter().map(|(pid, safe)| json!({"pid": pid, "safe_mode": safe})).collect::<Vec<_>>(),
                "latest_crash": latest.as_ref().map(|p| json!({
                    "report": p,
                    "summary": crash_summary(&std::fs::read_to_string(p).unwrap_or_default()),
                })),
            }))
        }
        DesktopCmd::Recover { force } => {
            let cg = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
            if in_desktop_session(&cg) && !force {
                bail!("refusing: this process is inside the desktop's login session ({}), \
                       so restarting the desktop would kill it. Run it from the brain/resume \
                       service, or pass --force if that's really intended", cg.trim());
            }
            emit(Event::new("act.desktop").title("restarting the desktop")
                .text("Restarting the desktop so it reloads TheOS's config. Windows on the desktop will close."));
            // greetd only autologins once per boot; it records that in this file.
            run_cmd("sudo", &["rm", "-f", "/run/greetd.run"])?;
            run_cmd("sudo", &["systemctl", "restart", "greetd.service"])?;
            Ok(json!({"ok": true, "note": "greetd restarted; Hyprland starts with TheOS's config, and `theos session` relays out the cockpit"}))
        }
    }
}

/// A login session scope (`session-N.scope`) is what greetd's restart tears down.
fn in_desktop_session(cgroup: &str) -> bool {
    cgroup.trim().split('/').any(|c| c.starts_with("session-") && c.ends_with(".scope"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_desktop_session_cgroup() {
        assert!(in_desktop_session("0::/user.slice/user-1000.slice/session-2.scope\n"));
        assert!(!in_desktop_session("0::/user.slice/user-1000.slice/user@1000.service/app.slice/theos-resume-prompt.service\n"));
    }
}
