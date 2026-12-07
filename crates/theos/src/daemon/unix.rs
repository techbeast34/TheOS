//! The bus: JSON-lines requests over a Unix socket.
//!
//! Ops: emit, subscribe, ask, answer, history, state, pause, resume, toggle, human_input, vm_eyes.

use super::Hub;
use crate::event::Event;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use std::io::Write;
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
            "human_input" => human_input_op(&hub, req.get("source").and_then(|v| v.as_str()).unwrap_or("unknown"), uid),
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
            "pause" | "resume" | "toggle" => match hub.pause(op, uid) {
                Ok(p) => json!({"ok": true, "paused": p}),
                Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
            },
            // Ask the Windows Bridge app something (shot, ui tree, invoke, cursor).
            "vm_eyes" => vm_eyes(&hub, &req, &crate::paths::vm_shots_dir(), uid).await,
            other => json!({"ok": false, "error": format!("unknown op {other:?}")}),
        };
        write(&mut w, &reply).await?;
    }
    Ok(())
}

/// `human_input`. A `usbrelay:` source unlocks Bridge actions (R15), so only the relays
/// (systemd services, uid 0) may claim one: the peer's credentials decide, not the text.
fn human_input_op(hub: &Hub, source: &str, uid: Option<u32>) -> Value {
    if source.starts_with("usbrelay:") && uid != Some(0) {
        return json!({"ok": false, "error": "usbrelay human input is accepted only from root (the relays)"});
    }
    super::humaninput::note_human(hub, source);
    json!({"ok": true})
}

/// Host-side deadline for one Bridge request: just above the guest app's own 30 s.
pub const EYES_TIMEOUT: Duration = Duration::from_secs(35);
/// Shots kept in the (RAM-backed) shots directory.
const KEEP_SHOTS: usize = 20;

/// `{"op":"vm_eyes","req":<EyesReq>}`. PNG bytes never ride the bus: they are written to
/// `shots` (0640, group theos-vm) and the reply carries `path`. Everything else comes back as
/// `resp` (the EyesResp JSON); a guest `Err` is `ok:false`.
async fn vm_eyes(hub: &Hub, req: &Value, shots: &std::path::Path, uid: Option<u32>) -> Value {
    use theos_bridge_proto::{EyesReq, EyesResp};
    let eyes_req: EyesReq = match serde_json::from_value(req.get("req").cloned().unwrap_or_default()) {
        Ok(r) => r,
        Err(e) => return json!({"ok": false, "error": format!("bad eyes request: {e}")}),
    };
    let (kind, what) = match &eyes_req {
        EyesReq::Shot { scale } => ("shot", format!("screenshot at {scale}")),
        EyesReq::UiTree { max_depth } => ("ui", format!("UI tree, depth {max_depth}")),
        EyesReq::Invoke { path, action } => ("invoke", format!("{action} {path}")),
        EyesReq::Cursor => ("cursor", String::new()),
        EyesReq::Foreground => ("foreground", String::new()),
    };
    let resp = match hub.eyes_request(eyes_req, EYES_TIMEOUT).await {
        Ok(r) => r,
        Err(e) => {
            note_eyes(hub, kind, &what, uid, Some(&e.to_string()));
            return json!({"ok": false, "error": e.to_string()});
        }
    };
    note_eyes(hub, kind, &what, uid, if let EyesResp::Err(e) = &resp { Some(e) } else { None });
    match resp {
        EyesResp::Png { png, origin, size, scale } => {
            let geo = json!({"origin": origin, "size": size, "scale": scale});
            match save_shot(shots, &png, &geo) {
                Ok(path) => json!({"ok": true, "path": path, "bytes": png.len(), "origin": origin, "size": size, "scale": scale}),
                Err(e) => json!({"ok": false, "error": format!("saving screenshot: {e:#}")}),
            }
        }
        EyesResp::Err(e) => json!({"ok": false, "error": e}),
        other => json!({"ok": true, "resp": other}),
    }
}

/// Show a Bridge request on HANDS (not the cursor/foreground polls), with the error when it failed.
fn note_eyes(hub: &Hub, kind: &str, what: &str, uid: Option<u32>, err: Option<&str>) {
    if kind == "cursor" || kind == "foreground" {
        return;
    }
    let text = match err {
        Some(e) => format!("{what}: failed: {e}"),
        None => what.to_string(),
    };
    let mut ev = Event::new(format!("act.vm.{kind}")).title(format!("vm {kind}")).text(text).data(json!({"error": err}));
    ev.uid = uid;
    hub.emit(ev);
}

/// Writes `<ms>.png` and, next to it, `<ms>.json` with the geometry (`origin`, `size`,
/// `scale`, `png`) that `theos input --vm click --image` uses to map image points.
fn save_shot(dir: &std::path::Path, png: &[u8], geo: &Value) -> Result<std::path::PathBuf> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    std::fs::create_dir_all(dir)?;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o750));
    let gid = group_id("theos-vm");
    if let Some(gid) = gid {
        if let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) {
            unsafe { libc::chown(c.as_ptr(), u32::MAX, gid) };
        }
    }
    let path = dir.join(format!("{}.png", super::humaninput::now_ms()));
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o640).open(&path)?;
    f.write_all(png)?;
    let mut meta = geo.clone();
    meta["png"] = json!(path);
    let meta_path = path.with_extension("json");
    let mut m = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o640).open(&meta_path)?;
    m.write_all(serde_json::to_string(&meta)?.as_bytes())?;
    if let Some(gid) = gid {
        for p in [&path, &meta_path] {
            if let Ok(c) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) {
                unsafe { libc::chown(c.as_ptr(), u32::MAX, gid) };
            }
        }
    }
    // Keep only the newest few: this directory lives in RAM.
    let mut all: Vec<_> = std::fs::read_dir(dir)?.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|x| x == "png")).collect();
    all.sort_by_key(|p| p.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0));
    for old in all.iter().take(all.len().saturating_sub(KEEP_SHOTS)) {
        let _ = std::fs::remove_file(old);
        let _ = std::fs::remove_file(old.with_extension("json"));
    }
    Ok(path)
}

fn group_id(group: &str) -> Option<u32> {
    std::fs::read_to_string("/etc/group").ok()?.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.first() == Some(&group)).then(|| f.get(2)?.parse::<u32>().ok()).flatten()
    })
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

    #[test]
    fn human_input_op_updates_last_human_only_from_root_for_relays() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().to_path_buf());
        // A relay source from a non-root peer is refused: only the relays (root) may say a human is on the VM's devices.
        let v = human_input_op(&hub, "usbrelay:kbd", Some(1000));
        assert_eq!(v["ok"], false, "{v}");
        assert_eq!(human_input_op(&hub, "usbrelay:kbd", None)["ok"], false);
        assert_eq!(hub.last_human_ms.load(Ordering::Relaxed), 0);
        assert_eq!(hub.last_relay_human_ms.load(Ordering::Relaxed), 0);
        assert_eq!(human_input_op(&hub, "usbrelay:kbd", Some(0))["ok"], true);
        assert!(hub.last_human_ms.load(Ordering::Relaxed) > 0);
        assert!(hub.last_relay_human_ms.load(Ordering::Relaxed) > 0);
    }

    #[tokio::test]
    async fn human_input_over_the_socket_checks_the_peer() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().to_path_buf());
        let v = call(&hub, r#"{"op":"human_input","source":"usbrelay:kbd"}"#).await;
        let root = unsafe { libc::geteuid() } == 0;
        assert_eq!(v["ok"], root, "{v}");
    }

    async fn call(hub: &Arc<Hub>, line: &str) -> Value {
        let (a, b) = UnixStream::pair().unwrap();
        let h = tokio::spawn(handle(hub.clone(), b));
        let (r, mut w) = a.into_split();
        w.write_all(format!("{line}\n").as_bytes()).await.unwrap();
        let mut out = String::new();
        BufReader::new(r).read_line(&mut out).await.unwrap();
        drop(w);
        let _ = h.await;
        serde_json::from_str(&out).unwrap()
    }

    #[tokio::test]
    async fn shot_without_bridge_errors() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().to_path_buf());
        let v = call(&hub, r#"{"op":"vm_eyes","req":{"type":"shot","scale":0.5}}"#).await;
        assert_eq!(v["ok"], false);
        assert_eq!(v["error"], "Bridge not connected");
        let evs = hub.history(10, &["act.vm.shot".into()]);
        assert!(evs.len() == 1 && evs[0].text.contains("failed: Bridge not connected"), "{evs:?}");
        let v = call(&hub, r#"{"op":"vm_eyes","req":{"type":"nope"}}"#).await;
        assert_eq!(v["ok"], false, "{v}");
    }

    /// A fake Bridge: answers each request on the link with `answer(req)`.
    fn fake_bridge(hub: &Arc<Hub>, answer: impl Fn(theos_bridge_proto::EyesReq) -> theos_bridge_proto::EyesResp + Send + 'static) {
        use theos_bridge_proto::{EyesReply, EyesRequest};
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let link = super::super::bridge::EyesLink::new(tx);
        *hub.eyes.lock().unwrap() = Some(link.clone());
        tokio::spawn(async move {
            while let Some(axum::extract::ws::Message::Text(t)) = rx.recv().await {
                let r: EyesRequest = serde_json::from_str(t.as_str()).unwrap();
                let reply = serde_json::to_string(&EyesReply { id: r.id, resp: answer(r.req) }).unwrap();
                link.on_frame(&reply);
            }
        });
    }

    #[tokio::test]
    async fn shot_goes_to_a_file_not_the_bus() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().join("j"));
        fake_bridge(&hub, |_| theos_bridge_proto::EyesResp::Png { png: vec![0x89, b'P', b'N', b'G'], origin: [-1920, -40], size: [4480, 1480], scale: 0.25 });
        let shots = dir.path().join("shots");
        let v = vm_eyes(&hub, &json!({"req": {"type": "shot", "scale": 0.5}}), &shots, Some(1000)).await;
        assert_eq!(v["ok"], true, "{v}");
        let p = std::path::PathBuf::from(v["path"].as_str().unwrap());
        assert!(p.starts_with(&shots));
        assert_eq!(std::fs::read(&p).unwrap(), [0x89, b'P', b'N', b'G']);
        // The geometry to turn an image point into a click point: in the reply and next to the PNG.
        assert_eq!((v["origin"].clone(), v["size"].clone(), v["scale"].clone()), (json!([-1920, -40]), json!([4480, 1480]), json!(0.25)));
        let meta: Value = serde_json::from_slice(&std::fs::read(p.with_extension("json")).unwrap()).unwrap();
        assert_eq!((meta["origin"].clone(), meta["scale"].clone(), meta["png"].clone()), (json!([-1920, -40]), json!(0.25), json!(p)));
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o640);
        assert!(!v.to_string().contains("iVBOR"), "no image data on the bus");
        assert!(hub.history(10, &["act.vm.shot".into()]).len() == 1);
    }

    #[tokio::test]
    async fn guest_errors_and_trees_pass_through() {
        use theos_bridge_proto::{EyesReq, EyesResp};
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().join("j"));
        fake_bridge(&hub, |r| match r {
            EyesReq::UiTree { .. } => EyesResp::Tree(json!({"name": "Desktop"})),
            EyesReq::Cursor => EyesResp::Cursor { x: 5, y: 6 },
            EyesReq::Foreground => EyesResp::Foreground { exe: "notepad.exe".into() },
            _ => EyesResp::Err("busy".into()),
        });
        let s = dir.path().join("s");
        assert_eq!(vm_eyes(&hub, &json!({"req": {"type": "ui_tree", "max_depth": 2}}), &s, None).await["resp"]["data"]["name"], "Desktop");
        assert_eq!(vm_eyes(&hub, &json!({"req": {"type": "cursor"}}), &s, None).await["resp"]["data"], json!({"x": 5, "y": 6}));
        assert!(hub.history(10, &["act.vm.cursor".into()]).is_empty(), "cursor polling is not noise on HANDS");
        assert_eq!(vm_eyes(&hub, &json!({"req": {"type": "foreground"}}), &s, None).await["resp"]["data"]["exe"], "notepad.exe");
        assert!(hub.history(10, &["act.vm.foreground".into()]).is_empty(), "foreground polling is not noise either");
        let v = vm_eyes(&hub, &json!({"req": {"type": "invoke", "path": "0", "action": "invoke"}}), &s, None).await;
        assert_eq!((v["ok"].clone(), v["error"].clone()), (json!(false), json!("busy")));
    }
}
