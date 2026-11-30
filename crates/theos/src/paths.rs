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

/// Config directory (monitor roles, etc.).
pub fn config_dir() -> PathBuf {
    env_or("THEOS_CONFIG", "/etc/theos").into()
}

/// Name of the systemd unit whose cgroup holds the brain (Claude Code).
pub fn brain_unit() -> String {
    env_or("THEOS_BRAIN_UNIT", "theos-brain.service")
}

/// tmux socket name (`tmux -L`) and session holding the brain.
pub fn brain_tmux() -> (String, String) {
    (env_or("THEOS_TMUX_SOCKET", "brain"), env_or("THEOS_TMUX_SESSION", "brain"))
}
