//! Where things live. Every path can be overridden by an environment variable
//! so the whole stack can run unprivileged for development and tests.

use std::path::PathBuf;

fn env_or(var: &str, default: &str) -> String {
    std::env::var(var).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

/// The daemon's event-bus socket.
pub fn socket() -> PathBuf {
    env_or("THEOS_SOCK", "/run/theos/bus.sock").into()
}

/// Screenshots of the Windows VM (RAM-backed, group theos-vm).
pub fn vm_shots_dir() -> PathBuf {
    env_or("THEOS_VM_SHOTS", "/run/theos/vm/shots").into()
}

/// Daemon state: journal, screenshots.
pub fn state_dir() -> PathBuf {
    env_or("THEOS_STATE", "/var/lib/theos").into()
}

pub fn journal_dir() -> PathBuf {
    state_dir().join("journal")
}

/// Cockpit HTTP listen address. Loopback only: the cockpit can answer
/// `theos ask` questions, so it must never be reachable from the network.
pub fn http_addr() -> String {
    env_or("THEOS_HTTP", "127.0.0.1:7700")
}

/// Per-output monitor role overrides, written by the NixOS module.
///
/// Deliberately *not* under /etc/theos: that directory is the flake, a git
/// repository Claude owns, and a NixOS-managed file placed inside it would
/// be rewritten on every `nixos-rebuild switch`, leaving stray build
/// artifacts in the repo's working tree.
pub fn mirrors_file() -> PathBuf {
    env_or("THEOS_MIRRORS_FILE", "/etc/theos-mirrors.json").into()
}

/// What each capture-card output shows: {"HDMI-A-2": "memory"} (missing =
/// "mirror", the copy configured in `theos.mirrors`). Set from the Displays panel.
pub fn capture_file() -> PathBuf {
    let home = env_or("HOME", "/home/claude");
    env_or("THEOS_CAPTURE_FILE", &format!("{home}/.config/theos/capture.json")).into()
}

pub fn monitors_file() -> PathBuf {
    env_or("THEOS_MONITORS_FILE", "/etc/theos-monitors.json").into()
}

/// Name of the systemd unit whose cgroup holds the brain (Claude Code).
pub fn brain_unit() -> String {
    env_or("THEOS_BRAIN_UNIT", "theos-brain.service")
}

/// tmux socket name (`tmux -L`) and session holding the brain.
/// The tmux (socket, session) of the live Claude: the resident brain, or,
/// on a boot where `theos resume-arm` replaced it, the resume session.
pub fn brain_tmux() -> (String, String) {
    if let (Ok(s), Ok(n)) = (std::env::var("THEOS_TMUX_SOCKET"), std::env::var("THEOS_TMUX_SESSION")) {
        return (s, n);
    }
    let live = |sock: &str| std::process::Command::new("tmux").args(["-L", sock, "has-session", "-t", sock])
        .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
        .status().is_ok_and(|s| s.success());
    if !live("brain") && live("resume") {
        return ("resume".into(), "resume".into());
    }
    ("brain".into(), "brain".into())
}

/// Where `theos resume-arm` leaves a session id for `theos session` to find
/// on the next boot. Consumed (deleted) by `brain/resume-prompt.sh` the
/// moment it runs — a hit here means "not yet consumed this boot."
pub fn resume_arm_file() -> PathBuf {
    let home = env_or("HOME", "/home/claude");
    env_or("THEOS_RESUME_ARM_FILE", &format!("{home}/.config/theos/resume-next")).into()
}

/// Pending `theos wake` wake-ups, one JSON file each, so they can be re-armed
/// after a reboot (systemd's transient timers don't survive one).
pub fn wakes_dir() -> PathBuf {
    let home = env_or("HOME", "/home/claude");
    let state = env_or("XDG_STATE_HOME", &format!("{home}/.local/state"));
    env_or("THEOS_WAKES_DIR", &format!("{state}/theos/wakes")).into()
}

/// Monitor positions saved from the cockpit's Displays panel. Overrides the
/// boot-time positions from `theos.outputs` (see cli/displays.rs).
pub fn layout_file() -> PathBuf {
    let home = env_or("HOME", "/home/claude");
    env_or("THEOS_LAYOUT_FILE", &format!("{home}/.config/theos/layout.json")).into()
}
