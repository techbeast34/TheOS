//! Kernel sensors via eBPF. theosd runs `bpftrace` with the script below and
//! turns each line into a `kernel.*` event.
//!
//! Builds can exec thousands of processes a second, so events are
//! rate-limited; overflow is summarized as `kernel.dropped`.

use super::Hub;
use crate::event::Event;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

// Tracepoints only (no kprobes): stable across kernel versions and available
// even on kernels built without kprobe support.
pub const SCRIPT: &str = r#"
tracepoint:sched:sched_process_exec {
  printf("{\"k\":\"exec\",\"pid\":%d,\"ppid\":%d,\"uid\":%d,\"comm\":\"%s\",\"file\":\"%s\"}\n",
         pid, curtask->real_parent->tgid, uid, comm, str(args.filename));
}
tracepoint:sched:sched_process_exit /pid == tid/ {
  printf("{\"k\":\"exit\",\"pid\":%d,\"comm\":\"%s\",\"code\":%d}\n", pid, comm, curtask->exit_code >> 8);
}
tracepoint:sock:inet_sock_set_state /args.newstate == 2 && args.protocol == 6/ {
  if (args.family == 2) {
    printf("{\"k\":\"connect\",\"pid\":%d,\"comm\":\"%s\",\"addr\":\"%s\",\"port\":%d}\n",
           pid, comm, ntop(args.daddr), args.dport);
  } else {
    printf("{\"k\":\"connect\",\"pid\":%d,\"comm\":\"%s\",\"addr\":\"%s\",\"port\":%d}\n",
           pid, comm, ntop(args.daddr_v6), args.dport);
  }
}
tracepoint:oom:mark_victim {
  printf("{\"k\":\"oom\",\"pid\":%d,\"comm\":\"?\"}\n", args.pid);
}
"#;

/// Fallback when the full script can't load (e.g. a missing tracepoint).
pub const SCRIPT_MINIMAL: &str = r#"
tracepoint:sched:sched_process_exec {
  printf("{\"k\":\"exec\",\"pid\":%d,\"ppid\":%d,\"uid\":%d,\"comm\":\"%s\",\"file\":\"%s\"}\n",
         pid, curtask->real_parent->tgid, uid, comm, str(args.filename));
}
"#;

/// Max kernel events per second that make it onto the bus.
const RATE: u32 = 40;

pub fn to_event(line: &str) -> Option<Event> {
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    let k = v.get("k")?.as_str()?;
    let comm = v.get("comm").and_then(|c| c.as_str()).unwrap_or("?");
    let (title, text) = match k {
        "exec" => ("exec", format!("{} ← {}", v.get("file").and_then(|f| f.as_str()).unwrap_or(comm), v["ppid"])),
        "exit" => {
            let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
            if code == 0 {
                return None; // successful exits are noise; failures are interesting
            }
            ("exit", format!("{comm} exited {code}"))
        }
        "connect" => ("connect", format!("{comm} → {}:{}", v["addr"].as_str().unwrap_or("?"), v["port"])),
        "oom" => {
            let pid = v["pid"].as_i64().unwrap_or(0);
            let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).map(|s| s.trim().to_string()).unwrap_or_else(|_| comm.to_string());
            ("OOM KILL", format!("kernel killed {name} (pid {pid}) — out of memory"))
        }
        _ => return None,
    };
    Some(Event::new(format!("kernel.{k}")).title(title).text(text).data(v))
}

pub async fn run(hub: Arc<Hub>) {
    if std::env::var_os("THEOS_NO_KERNEL").is_some() {
        return;
    }
    let bin = std::env::var("THEOS_BPFTRACE").unwrap_or_else(|_| "bpftrace".into());
    let mut script = SCRIPT;
    loop {
        let started = Instant::now();
        let child = Command::new(&bin)
            .args(["-B", "line", "-q", "-e", script])
            .env("BPFTRACE_STRLEN", "200")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                hub.emit(Event::new("sys.warn").title("kernel sensors off").text(format!("could not start bpftrace: {e}")));
                return;
            }
        };
        let what = if script == SCRIPT { "eBPF: exec, exit≠0, tcp connect, OOM" } else { "eBPF (minimal): exec only" };
        hub.emit(Event::new("sys.kernel").title("kernel sensors starting").text(what));
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut window = Instant::now();
        let (mut sent, mut dropped) = (0u32, 0u64);
        while let Ok(Some(line)) = lines.next_line().await {
            if window.elapsed() >= Duration::from_secs(1) {
                if dropped > 0 {
                    hub.emit(Event::new("kernel.dropped").text(format!("+{dropped} kernel events (rate-limited)")).data(json!({"count": dropped})));
                }
                window = Instant::now();
                sent = 0;
                dropped = 0;
            }
            let Some(ev) = to_event(&line) else { continue };
            // OOM kills always get through.
            if sent < RATE || ev.kind == "kernel.oom" {
                sent += 1;
                hub.emit(ev);
            } else {
                dropped += 1;
            }
        }
        let status = child.wait().await;
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            use tokio::io::AsyncReadExt;
            let _ = e.read_to_string(&mut err).await;
        }
        let err: String = err.lines().filter(|l| !l.starts_with("WARNING")).collect::<Vec<_>>().join("\n");
        hub.emit(Event::new("sys.warn").title("kernel sensors stopped")
            .text(format!("bpftrace exited ({status:?}): {}", crate::event::clip(err.trim(), 600))));
        // Failed to load at all? Fall back to the minimal script.
        if started.elapsed() < Duration::from_secs(15) && script == SCRIPT {
            script = SCRIPT_MINIMAL;
            continue;
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lines() {
        let e = to_event(r#"{"k":"exec","pid":10,"ppid":1,"uid":1000,"comm":"ls","file":"/run/current-system/sw/bin/ls"}"#).unwrap();
        assert_eq!(e.kind, "kernel.exec");
        assert!(e.text.contains("/bin/ls"));
        assert!(to_event(r#"{"k":"exit","pid":1,"comm":"x","code":0}"#).is_none());
        assert_eq!(to_event(r#"{"k":"exit","pid":1,"comm":"x","code":2}"#).unwrap().text, "x exited 2");
        assert!(to_event(r#"{"k":"connect","pid":1,"comm":"curl","addr":"1.2.3.4","port":443}"#).unwrap().text.ends_with("1.2.3.4:443"));
        assert!(to_event("garbage").is_none());
        assert!(to_event(r#"{"k":"exec","comm":"bad"quote"}"#).is_none());
    }
}
