//! The bus: JSON-lines requests over a Unix socket.
//!
//! Ops: emit, subscribe, ask, answer, history, state, pause, resume, toggle, human_input.

use super::Hub;
use crate::event::Event;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

pub async fn serve(hub: Arc<Hub>) -> Result<()> {
    let path = crate::paths::socket();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;
    restrict_socket(&path);
    loop {
        let (stream, _) = listener.accept().await?;
        let hub = hub.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(hub, stream).await {
                eprintln!("theosd: client error: {e:#}");
            }
        });
    }
}

/// Socket is 0660 and owned by group `theos` (members: claude, human), when
/// that group exists. Otherwise it stays as created (dev mode).
fn restrict_socket(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let group = std::env::var("THEOS_GROUP").unwrap_or_else(|_| "theos".into());
    let gid = std::fs::read_to_string("/etc/group").ok().and_then(|g| {
        g.lines().find_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f.first() == Some(&group.as_str())).then(|| f.get(2)?.parse::<u32>().ok()).flatten()
        })
    });
    if let Some(gid) = gid {
        if let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) {
            unsafe { libc::chown(c.as_ptr(), u32::MAX, gid) };
        }
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660));
    }
}

async fn handle(hub: Arc<Hub>, stream: UnixStream) -> Result<()> {
    let uid = stream.peer_cred().ok().map(|c| c.uid());
    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                write(&mut w, &json!({"ok": false, "error": format!("bad json: {e}")})).await?;
                continue;
            }
        };
        let op = req.get("op").and_then(|v| v.as_str()).unwrap_or("");
        let reply = match op {
            "emit" => match serde_json::from_value::<Event>(req.get("event").cloned().unwrap_or_default()) {
                Ok(mut ev) => {
                    ev.uid = uid;
                    ev.id = 0;
                    ev.ts.clear();
                    if let Some(p) = ev.data.get("transcript_path").and_then(|v| v.as_str()) {
                        hub.watch_transcript(p);
                    }
                    let ev = hub.emit(ev);
                    json!({"ok": true, "id": ev.id})
                }
                Err(e) => json!({"ok": false, "error": format!("bad event: {e}")}),
            },
            "subscribe" => {
                let kinds = strings(&req, "kinds");
                let with_telemetry = req.get("telemetry").and_then(|v| v.as_bool()).unwrap_or(false);
                write(&mut w, &json!({"ok": true})).await?;
                return stream_events(hub, w, kinds, with_telemetry).await;
            }
            "ask" => {
                let q = req.get("question").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let timeout = req.get("timeout").and_then(|v| v.as_f64()).filter(|t| *t > 0.0).map(Duration::from_secs_f64);
                match hub.ask(q, strings(&req, "choices"), uid, timeout).await {
                    Ok(a) => json!({"ok": true, "answer": a["answer"], "by": a["by"], "ask_id": a["ask_id"]}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                }
            }
            "answer" => {
                let id = req.get("ask_id").and_then(|v| v.as_u64()).unwrap_or(0);
                let a = req.get("answer").and_then(|v| v.as_str()).unwrap_or("");
                let by = format!("terminal (uid {})", uid.map(|u| u.to_string()).unwrap_or("?".into()));
                match hub.answer(id, a, &by, uid) {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                }
            }
            "history" => {
                let n = req.get("n").and_then(|v| v.as_u64()).unwrap_or(50) as usize;
                json!({"ok": true, "events": hub.history(n, &strings(&req, "kinds"))})
            }
            "human" => {
                // How long since a human touched the real mouse or keyboard (`theos input` checks this).
                let last = hub.last_human_ms.load(std::sync::atomic::Ordering::Relaxed);
                let idle = if last == 0 { None } else { Some(super::humaninput::now_ms().saturating_sub(last)) };
                json!({"ok": true, "idle_ms": idle})
            }
            // A relay (theos-usbrelay) saw a human type on a device it owns.
            "human_input" => {
                let source = req.get("source").and_then(|v| v.as_str()).unwrap_or("unknown");
                super::humaninput::note_human(&hub, source);
                json!({"ok": true})
            }
            // Read-only on purpose: only a human (cockpit button) sets presence.
            "presence" => {
                let mut p = hub.presence();
                p["ok"] = json!(true);
                p
            }
            "state" => {
                let mut s = hub.state();
                s["ok"] = json!(true);
                s
            }
            "pause" | "resume" | "toggle" => match super::brain::set_paused(&hub, op, uid) {
                Ok(p) => json!({"ok": true, "paused": p}),
                Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
            },
            other => json!({"ok": false, "error": format!("unknown op {other:?}")}),
        };
        write(&mut w, &reply).await?;
    }
    Ok(())
}

fn strings(req: &Value, key: &str) -> Vec<String> {
    req.get(key)
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

async fn write(w: &mut tokio::net::unix::OwnedWriteHalf, v: &Value) -> Result<()> {
    let mut buf = serde_json::to_vec(v)?;
    buf.push(b'\n');
    w.write_all(&buf).await?;
    Ok(())
}

async fn stream_events(hub: Arc<Hub>, mut w: tokio::net::unix::OwnedWriteHalf, kinds: Vec<String>, with_telemetry: bool) -> Result<()> {
    let mut rx = hub.events.subscribe();
    let mut trx = hub.telemetry.subscribe();
    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Ok(ev) if ev.matches(&kinds) => write(&mut w, &serde_json::to_value(&*ev)?).await?,
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    write(&mut w, &json!({"kind": "sys.lagged", "text": format!("dropped {n} events")})).await?
                }
                Err(_) => return Ok(()),
            },
            r = trx.changed(), if with_telemetry => {
                if r.is_err() { return Ok(()); }
                let t = trx.borrow_and_update().clone();
                write(&mut w, &json!({"kind": "telemetry", "data": *t})).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[tokio::test]
    async fn human_input_op_updates_last_human() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().to_path_buf());
        let (a, b) = UnixStream::pair().unwrap();
        let h = tokio::spawn(handle(hub.clone(), b));
        let (r, mut w) = a.into_split();
        w.write_all(b"{\"op\":\"human_input\",\"source\":\"usbrelay:kbd\"}\n").await.unwrap();
        let mut line = String::new();
        BufReader::new(r).read_line(&mut line).await.unwrap();
        assert!(line.contains("\"ok\":true"), "{line}");
        assert!(hub.last_human_ms.load(Ordering::Relaxed) > 0);
        drop(w);
        let _ = h.await;
    }
}
