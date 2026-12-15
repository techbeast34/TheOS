use super::{which, Out};
use crate::client::{emit, Bus};
use crate::event::Event;
use crate::probe::{self, ProcSampler};
use anyhow::{anyhow, bail};
use serde_json::{json, Value};
use std::fs;
use std::time::Duration;

pub fn sys() -> Out {
    let a = probe::cpu_times();
    std::thread::sleep(Duration::from_millis(250));
    let b = probe::cpu_times();
    let cores: Vec<f64> = a.cores.iter().zip(&b.cores).map(|(x, y)| probe::pct(*x, *y)).collect();
    let gpu = probe::Gpu::open().map(|g| g.read()).unwrap_or_default();
    let net = super::run_cmd("ip", &["-j", "-br", "addr"])
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or_else(|| json!(probe::net_dev().iter().map(|(n, _, _)| n).collect::<Vec<_>>()));
    let daemon = Bus::connect().and_then(|mut b| b.call(&json!({"op": "state"}), Some(Duration::from_secs(1)))).ok();
    Ok(json!({
        "host": probe::host(),
        "cpu": {"model": probe::cpu_model(), "threads": cores.len(), "total_pct": probe::pct(a.all, b.all),
                "cores_pct": cores, "temp_c": probe::cpu_temp()},
        "mem": probe::mem(),
        "gpu": gpu,
        "fs": probe::filesystems(),
        "net": net,
        "displays": super::desktop::monitors().ok(),
        "theosd": daemon.map(|d| json!({"reachable": true, "paused": d["paused"], "open_asks": d["asks"]}))
                        .unwrap_or(json!({"reachable": false})),
    }))
}

pub fn ps(sort: &str, n: usize, grep: Option<String>, user: Option<String>) -> Out {
    let mut s = ProcSampler::default();
    s.sample();
    std::thread::sleep(Duration::from_millis(300));
    let mut ps = s.sample();
    if let Some(g) = grep {
        let g = g.to_lowercase();
        ps.retain(|p| p.name.to_lowercase().contains(&g) || p.cmd.to_lowercase().contains(&g));
    }
    if let Some(u) = user {
        ps.retain(|p| p.user == u);
    }
    match sort {
        "mem" => ps.sort_by(|a, b| b.rss_mb.total_cmp(&a.rss_mb)),
        "pid" => ps.sort_by_key(|p| p.pid),
        _ => ps.sort_by(|a, b| b.cpu_pct.total_cmp(&a.cpu_pct).then(b.rss_mb.total_cmp(&a.rss_mb))),
    }
    let total = ps.len();
    ps.truncate(n);
    for p in &mut ps {
        p.cmd = crate::event::clip(&p.cmd, 200);
    }
    Ok(json!({"total": total, "processes": ps}))
}

pub fn proc_info(pid: i32, env: bool) -> Out {
    let users = probe::users();
    let p = probe::read_proc(pid, &users).ok_or_else(|| anyhow!("no such process {pid}"))?;
    let base = format!("/proc/{pid}");
    let link = |n: &str| fs::read_link(format!("{base}/{n}")).ok().map(|p| p.display().to_string());
    let status: serde_json::Map<String, Value> = fs::read_to_string(format!("{base}/status"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once(':'))
        .filter(|(k, _)| matches!(*k, "VmPeak" | "VmSize" | "VmRSS" | "VmSwap" | "Threads" | "voluntary_ctxt_switches" | "nonvoluntary_ctxt_switches" | "CapEff" | "Seccomp"))
        .map(|(k, v)| (k.to_string(), json!(v.trim())))
        .collect();
    let fds: Vec<String> = fs::read_dir(format!("{base}/fd"))
        .map(|d| d.flatten().filter_map(|e| fs::read_link(e.path()).ok()).map(|p| p.display().to_string()).collect())
        .unwrap_or_default();
    let children: Vec<i32> = fs::read_dir(format!("{base}/task"))
        .map(|d| {
            d.flatten()
                .flat_map(|t| fs::read_to_string(t.path().join("children")).unwrap_or_default()
                    .split_whitespace().filter_map(|x| x.parse().ok()).collect::<Vec<i32>>())
                .collect()
        })
        .unwrap_or_default();
    let maps = super::mem::read_maps(pid).unwrap_or_default();
    let mut by_perm = std::collections::BTreeMap::<String, u64>::new();
    for m in &maps {
        *by_perm.entry(m.perms.clone()).or_default() += m.end - m.start;
    }
    let environ = env.then(|| {
        fs::read(format!("{base}/environ")).ok().map(|b| {
            String::from_utf8_lossy(&b).split('\0').filter(|s| !s.is_empty()).map(String::from).collect::<Vec<_>>()
        })
    });
    Ok(json!({
        "process": p,
        "exe": link("exe"), "cwd": link("cwd"),
        "cgroup": fs::read_to_string(format!("{base}/cgroup")).unwrap_or_default().trim(),
        "status": status,
        "children": children,
        "fds": {"count": fds.len(), "first": fds.iter().take(40).collect::<Vec<_>>()},
        "memory_regions": {"count": maps.len(), "bytes_by_perms": by_perm},
        "environ": environ.flatten(),
    }))
}

pub fn signal_number(s: &str) -> anyhow::Result<i32> {
    if let Ok(n) = s.parse() {
        return Ok(n);
    }
    Ok(match s.trim_start_matches("SIG").to_uppercase().as_str() {
        "TERM" => libc::SIGTERM,
        "KILL" => libc::SIGKILL,
        "INT" => libc::SIGINT,
        "HUP" => libc::SIGHUP,
        "STOP" => libc::SIGSTOP,
        "CONT" => libc::SIGCONT,
        "USR1" => libc::SIGUSR1,
        "USR2" => libc::SIGUSR2,
        "QUIT" => libc::SIGQUIT,
        other => bail!("unknown signal {other}"),
    })
}

pub fn kill(pid: i32, signal: &str) -> Out {
    let sig = signal_number(signal)?;
    let name = probe::read_proc(pid, &probe::users()).map(|p| p.name).unwrap_or_default();
    if unsafe { libc::kill(pid, sig) } != 0 {
        bail!("kill {pid}: {}", std::io::Error::last_os_error());
    }
    emit(Event::new("act.kill").title("signal").text(format!("SIG{signal} → {name} ({pid})"))
        .data(json!({"pid": pid, "signal": sig, "name": name})));
    Ok(json!({"ok": true, "pid": pid, "signal": sig, "name": name}))
}

/// Any PCI display device from NVIDIA (vendor 0x10de)?
fn nvidia_card_present() -> bool {
    std::fs::read_dir("/sys/bus/pci/devices").into_iter().flatten().flatten().any(|d| {
        let r = |f: &str| std::fs::read_to_string(d.path().join(f)).unwrap_or_default();
        r("vendor").trim() == "0x10de" && r("class").trim().starts_with("0x03")
    })
}

pub fn doctor() -> Out {
    let checks = checks();
    let ok = checks.iter().all(|c| c["ok"] == true);
    Ok(json!({"ok": ok, "checks": checks}))
}

/// The checks that decide whether a human can see and stop Claude right now.
const HEALTH_CHECKS: [&str; 3] = ["theosd", "journal-append-only", "pause-covers-claude"];

/// Full or degraded, from doctor's checks and theosd's count of connected screens
/// (None when theosd couldn't be asked: then screens count as missing too).
pub fn verdict(checks: &[Value], screens: Option<u64>) -> Value {
    let mut missing: Vec<&str> = HEALTH_CHECKS.iter().copied()
        .filter(|n| checks.iter().any(|c| c["check"] == *n && c["ok"] != true))
        .collect();
    if !screens.is_some_and(|n| n > 0) {
        missing.push("screens");
    }
    json!({"state": if missing.is_empty() { "full" } else { "degraded" }, "missing": missing, "screens": screens})
}

/// `theos health`: can a human see and stop Claude right now?
pub fn health() -> Out {
    let screens = Bus::connect().and_then(|mut b| b.call(&json!({"op": "state"}), Some(Duration::from_secs(2))))
        .ok().and_then(|s| s["screens"].as_u64());
    Ok(verdict(&checks(), screens))
}

fn checks() -> Vec<Value> {
    let mut checks = vec![];
    let mut check = |name: &str, ok: bool, detail: String| checks.push(json!({"check": name, "ok": ok, "detail": detail}));

    match Bus::connect().and_then(|mut b| b.call(&json!({"op": "state"}), Some(Duration::from_secs(2)))) {
        Ok(s) => check("theosd", true, format!("reachable; paused={}", s["paused"])),
        Err(e) => check("theosd", false, format!("{e:#}")),
    }
    check("nixos", probe::nixos_generation().is_some(), format!("generation {:?}", probe::nixos_generation()));
    match probe::Gpu::open() {
        Some(g) => check("nvidia", true, g.read().first().map(|d| format!("{} driver {}", d["name"], d["driver"])).unwrap_or_default()),
        // Only a failure when an NVIDIA card is present but its driver isn't talking.
        None if nvidia_card_present() => check("nvidia", false, "NVIDIA GPU present but NVML not available (driver not loaded?)".into()),
        None => check("nvidia", true, "no NVIDIA GPU (not needed)".into()),
    }
    for (bin, why) in [
        ("bpftrace", "kernel sensors"), ("hyprctl", "window control"), ("grim", "screenshots"),
        ("ydotool", "input injection"), ("tmux", "brain session"), ("claude", "the brain"),
        ("snapper", "home snapshots"), ("nixos-rebuild", "generations"), ("zenity", "resume/start-fresh dialog"),
    ] {
        let p = which(bin);
        check(bin, p.is_some(), p.map(|p| p.display().to_string()).unwrap_or(format!("missing — needed for {why}")));
    }
    match tokio::runtime::Runtime::new().map_err(anyhow::Error::from).and_then(|rt| rt.block_on(super::ui::doctor_check())) {
        Ok(n) => check("at-spi", true, format!("{n} app(s) registered")),
        Err(e) => check("at-spi", false, format!("{e:#}")),
    }
    // Checked directly (not via `which chattr`): theosd sets this flag from its
    // own PATH, which may differ from the caller's, so a binary-presence check
    // here would be a false negative even when the journal is protected.
    match crate::daemon::journal_files().last() {
        Some(f) => match probe::is_append_only(f) {
            Some(true) => check("journal-append-only", true, f.display().to_string()),
            Some(false) => check("journal-append-only", false, format!("{} is NOT append-only", f.display())),
            None => check("journal-append-only", false, format!("{}: filesystem doesn't report the attribute", f.display())),
        },
        None => check("journal-append-only", true, "no journal file yet".into()),
    }
    let ydo = std::env::var("YDOTOOL_SOCKET").unwrap_or("/run/ydotoold/socket".into());
    check("ydotoold", std::path::Path::new(&ydo).exists(), ydo);
    let (sock, sess) = crate::paths::brain_tmux();
    let brain = super::run_cmd("tmux", &["-L", &sock, "has-session", "-t", &sess]).is_ok();
    check("brain-session", brain, format!("tmux -L {sock} session {sess}"));
    check("brain-cgroup", crate::daemon::brain::cgroup().is_some(),
          crate::daemon::brain::cgroup().map(|p| p.display().to_string()).unwrap_or("not found (needed for pause)".into()));
    let hypr = crate::daemon::desktop::hyprland_procs(std::path::Path::new("/proc"));
    match hypr.iter().find(|(_, safe)| *safe) {
        Some((pid, _)) => check("desktop", false, format!("Hyprland {pid} is in SAFE MODE (crashed); `theos desktop recover`")),
        None if hypr.is_empty() => check("desktop", false, "Hyprland not running".into()),
        None => check("desktop", true, format!("Hyprland {} running normally", hypr[0].0)),
    }
    match crate::daemon::brain::contained() {
        Ok(d) => check("pause-covers-claude", true, d),
        Err(e) => check("pause-covers-claude", false, format!("{e:#}")),
    }
    let (ok, d) = rollback_targets(std::path::Path::new("/nix/var/nix/profiles/system"));
    check("rollback-targets", ok, d);
    match crate::bootfiles::check_privileged(std::path::Path::new("/boot")) {
        Ok(v) => check("boot-files", v["ok"] == true, crate::bootfiles::summary(&v)),
        Err(e) => check("boot-files", false, format!("{e:#}")),
    }
    checks
}

/// The owner's rule: always keep the newest 5 system generations to roll
/// back to (brain/prune-generations.sh enforces it at GC time). Fewer than
/// 5 is only fine on a young install that never had more.
pub fn rollback_targets(profile: &std::path::Path) -> (bool, String) {
    let (Some(dir), Some(name)) = (profile.parent(), profile.file_name().map(|n| n.to_string_lossy().into_owned())) else {
        return (false, "bad profile path".into());
    };
    let mut gens: Vec<u32> = std::fs::read_dir(dir).into_iter().flatten().flatten()
        .filter_map(|e| e.file_name().to_string_lossy().strip_prefix(&format!("{name}-"))?.strip_suffix("-link")?.parse().ok())
        .collect();
    gens.sort();
    let (n, newest) = (gens.len(), gens.last().copied().unwrap_or(0));
    let ok = n >= 5 || newest as usize == n;
    let detail = if ok {
        format!("{n} generation(s) kept, newest {newest}")
    } else {
        format!("only {n} generation(s) kept ({gens:?}) but up to {newest} existed: fewer than 5 rollback targets")
    };
    (ok, detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_verdict() {
        let ok = |n: &str| json!({"check": n, "ok": true, "detail": ""});
        let bad = |n: &str| json!({"check": n, "ok": false, "detail": "x"});
        let all = vec![ok("theosd"), ok("journal-append-only"), ok("pause-covers-claude"), bad("zenity")];
        assert_eq!(verdict(&all, Some(2))["state"], "full"); // unrelated failures don't count
        assert_eq!(verdict(&all, Some(0))["missing"], json!(["screens"]));
        let v = verdict(&[bad("theosd"), ok("journal-append-only"), ok("pause-covers-claude")], None);
        assert_eq!(v["state"], "degraded");
        assert_eq!(v["missing"], json!(["theosd", "screens"])); // no state => screens unknown => missing
    }

    #[test]
    fn rollback_targets_rule() {
        let mk = |gens: &[u32]| {
            let d = tempfile::tempdir().unwrap();
            for g in gens { std::os::unix::fs::symlink("/x", d.path().join(format!("system-{g}-link"))).unwrap(); }
            let r = rollback_targets(&d.path().join("system"));
            (r, d)
        };
        assert!(mk(&[1, 2, 3]).0 .0);               // young install
        assert!(mk(&[27, 28, 29, 30, 31]).0 .0);    // five kept
        assert!(!mk(&[30, 31]).0 .0);               // pruned too far
    }
    #[test]
    fn signals() {
        assert_eq!(signal_number("KILL").unwrap(), 9);
        assert_eq!(signal_number("SIGSTOP").unwrap(), libc::SIGSTOP);
        assert_eq!(signal_number("15").unwrap(), 15);
        assert!(signal_number("NOPE").is_err());
    }
}
