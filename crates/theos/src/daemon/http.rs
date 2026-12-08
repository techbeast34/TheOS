//! The cockpit: static web UI + a WebSocket carrying events and telemetry.
//! Loopback only. Cross-origin WebSockets are refused, because the cockpit can
//! answer `theos ask` questions and pause the brain. Every request must also
//! be addressed to 127.0.0.1/localhost (Host header): otherwise a web page
//! could DNS-rebind its own name to 127.0.0.1 and, being "same-origin" with
//! itself, read /api/state and /api/history (my whole activity log).

use std::time::{Duration, Instant};
use super::Hub;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use include_dir::{include_dir, Dir};
use serde_json::{json, Value};
use std::sync::Arc;

static COCKPIT: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/../../cockpit");

/// Whether this copy of the cockpit is the Bridge's (inputs need a human's hands on the real devices).
#[derive(Clone, Copy)]
pub struct Gated(pub bool);

pub fn router(hub: Arc<Hub>) -> Router {
    routes().layer(axum::middleware::from_fn(host_guard)).layer(axum::Extension(Gated(false))).with_state(hub)
}

/// The cockpit's routes, without the loopback Host check or a `Gated` setting:
/// the Bridge serves the same table under its own key check.
pub fn routes() -> Router<Arc<Hub>> {
    Router::new()
        .route("/", get(|| async { asset("index.html") }))
        .route("/ws", get(ws))
        .route("/api/state", get(|State(h): State<Arc<Hub>>| async move { Json(h.state()) }))
        .route("/api/history", get(|State(h): State<Arc<Hub>>| async move { Json(json!(h.history(500, &[]))) }))
        .route("/api/answer", post(answer))
        // Physical RAM map for the MEMORY page; scans only while requested.
        .route("/api/memmap", get(|| async {
            Json(tokio::task::spawn_blocking(super::memmap::cached).await.unwrap_or_else(|e| json!({"error": e.to_string()})))
        }))
        .route("/{*path}", get(|Path(p): Path<String>| async move { asset(&p) }))
}

async fn host_guard(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if !local_host(req.headers()) {
        return (StatusCode::MISDIRECTED_REQUEST, "wrong host").into_response();
    }
    next.run(req).await
}

/// The Host header names this server by its loopback address. HTTP/1.1
/// requires a Host header; a missing one is refused too.
fn local_host(headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else { return false };
    let port = crate::paths::http_addr().rsplit(':').next().unwrap_or("7700").to_string();
    [format!("127.0.0.1:{port}"), format!("localhost:{port}")].iter().any(|ok| host.eq_ignore_ascii_case(ok))
}

pub async fn serve(hub: Arc<Hub>) -> anyhow::Result<()> {
    let addr = crate::paths::http_addr();
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, router(hub)).await?;
    Ok(())
}

pub(super) fn asset(path: &str) -> Response {
    let path = path.trim_start_matches('/');
    // Dev: serve from disk so the cockpit can be edited without rebuilding.
    let body: Option<Vec<u8>> = match std::env::var("THEOS_COCKPIT_DIR") {
        Ok(dir) if !path.contains("..") => std::fs::read(std::path::Path::new(&dir).join(path)).ok(),
        _ => COCKPIT.get_file(path).map(|f| f.contents().to_vec()),
    };
    let Some(body) = body else { return (StatusCode::NOT_FOUND, "not found").into_response() };
    let mime = match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("wav") => "audio/wav",
        _ => "application/octet-stream",
    };
    ([(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, "no-cache")], body).into_response()
}

/// An Origin, when present, must be this server. On the Bridge that is the Host
/// the request was addressed to, over https; locally it is the loopback cockpit.
fn same_origin(headers: &HeaderMap, bridge: bool) -> bool {
    if bridge {
        let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
        return match headers.get(header::ORIGIN).and_then(|o| o.to_str().ok()) {
            None => true,
            Some(o) => host.is_some_and(|h| o.eq_ignore_ascii_case(&format!("https://{h}"))),
        };
    }
    match headers.get(header::ORIGIN).and_then(|o| o.to_str().ok()) {
        None => true,
        Some(o) => {
            let host = o.trim_start_matches("http://");
            let port = crate::paths::http_addr().rsplit(':').next().unwrap_or("7700").to_string();
            host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
        }
    }
}

async fn answer(State(hub): State<Arc<Hub>>, axum::Extension(Gated(gated)): axum::Extension<Gated>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !same_origin(&headers, gated) {
        return (StatusCode::FORBIDDEN, "cross-origin").into_response();
    }
    if gated && !super::bridge::gate(&hub) {
        return (StatusCode::FORBIDDEN, "Bridge input without human hands").into_response();
    }
    let id = body.get("ask_id").and_then(|v| v.as_u64()).unwrap_or(0);
    let a = body.get("answer").and_then(|v| v.as_str()).unwrap_or("");
    match hub.answer(id, a, if gated { "bridge" } else { "cockpit" }, None) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, e.to_string()).into_response(),
    }
}

async fn ws(State(hub): State<Arc<Hub>>, axum::Extension(Gated(gated)): axum::Extension<Gated>, headers: HeaderMap, up: WebSocketUpgrade) -> Response {
    if !same_origin(&headers, gated) {
        return (StatusCode::FORBIDDEN, "cross-origin").into_response();
    }
    up.on_upgrade(move |sock| session(hub, sock, gated))
}

/// Liveness for cockpit sessions: a peer that vanished without closing (e.g. the
/// Windows VM hard-stopped under Desk Companion) must stop counting as a screen
/// long before TCP gives up (~15 min), or the guard would ask into the void.
const PING_EVERY: Duration = Duration::from_secs(15);
const SILENT_LIMIT: Duration = Duration::from_secs(45);
const SEND_LIMIT: Duration = Duration::from_secs(10);

/// Nothing at all (not even a pong) heard from the peer for longer than `SILENT_LIMIT`.
fn peer_silent(last_heard: Instant, now: Instant) -> bool {
    now.duration_since(last_heard) > SILENT_LIMIT
}

async fn session(hub: Arc<Hub>, mut sock: WebSocket, gated: bool) {
    let _screen = super::ScreenGuard::new(hub.clone());
    let mut last_heard = Instant::now();
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await; // the first tick is immediate
    let mut rx = hub.events.subscribe();
    let mut trx = hub.telemetry.subscribe();
    let hello = json!({
        "type": "hello",
        "state": hub.state(),
        "history": hub.history(600, &[]),
        "telemetry_history": hub.telemetry_history.lock().unwrap().iter().map(|t| (**t).clone()).collect::<Vec<_>>(),
    });
    if sock.send(Message::Text(hello.to_string().into())).await.is_err() {
        return;
    }
    loop {
        let out = tokio::select! {
            ev = rx.recv() => match ev {
                Ok(ev) => json!({"type": "event", "event": *ev}),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => json!({"type": "lagged", "count": n}),
                Err(_) => return,
            },
            r = trx.changed() => {
                if r.is_err() { return; }
                let t = trx.borrow_and_update().clone();
                json!({"type": "telemetry", "data": *t})
            }
            msg = sock.recv() => {
                last_heard = Instant::now();
                match msg {
                    Some(Ok(Message::Text(t))) => { handle_client(&hub, &t, gated); continue; }
                    Some(Ok(_)) => continue, // pongs (and anything else) just prove the peer is alive
                    _ => return,
                }
            }
            _ = ping.tick() => {
                if peer_silent(last_heard, Instant::now()) { return; }
                if !matches!(tokio::time::timeout(SEND_LIMIT, sock.send(Message::Ping(Vec::new().into()))).await, Ok(Ok(()))) { return; }
                continue;
            }
        };
        if !matches!(tokio::time::timeout(SEND_LIMIT, sock.send(Message::Text(out.to_string().into()))).await, Ok(Ok(()))) {
            return;
        }
    }
}

/// One message from a cockpit page. `gated` is true on the Bridge: the actions in
/// `bridge::needs_hands` are then dropped unless a human is on the real devices.
pub(super) fn handle_client(hub: &Hub, text: &str, gated: bool) {
    let Ok(v) = serde_json::from_str::<Value>(text) else { return };
    // One read of the state decides both the gate and a toggle's direction.
    let paused = hub.paused.load(std::sync::atomic::Ordering::Relaxed);
    if gated && super::bridge::needs_hands(&v, paused) && !super::bridge::gate(hub) {
        return;
    }
    match v.get("type").and_then(|t| t.as_str()) {
        Some("answer") => {
            let id = v.get("ask_id").and_then(|x| x.as_u64()).unwrap_or(0);
            let a = v.get("answer").and_then(|x| x.as_str()).unwrap_or("");
            let _ = hub.answer(id, a, if gated { "bridge" } else { "cockpit" }, None);
        }
        Some("pause") => {
            let op = match v.get("op").and_then(|x| x.as_str()).unwrap_or("toggle") {
                "toggle" => if paused { "resume" } else { "pause" },
                op => op,
            };
            if let Err(e) = hub.pause(op, None) {
                hub.emit(crate::Event::new("sys.warn").title("pause failed").text(format!("{e:#}")));
            }
        }
        Some("displays") => {
            // The Displays panel. `theos session` does the work (it has
            // Hyprland's environment) and answers with sys.displays.
            let op = v.get("op").and_then(|x| x.as_str()).unwrap_or("");
            if ["query", "apply", "keep", "revert", "identify", "capture"].contains(&op) {
                let obj = |k: &str| v.get(k).filter(|l| l.is_object()).cloned().unwrap_or(Value::Null);
                // Short names only (an output like "HDMI-A-2", a choice like "memory").
                let word = |k: &str| v.get(k).and_then(|x| x.as_str()).filter(|s| s.len() <= 32).map(String::from);
                hub.emit(crate::Event::new("human.displays").title("Displays").text(op)
                    .data(json!({"op": op, "layout": obj("layout"), "roles": obj("roles"), "output": word("output"), "show": word("show")})));
            }
        }
        Some("presence") => {
            // The "I'm here" button. Only the cockpit can set presence.
            match v.get("op").and_then(|x| x.as_str()) {
                Some("here") => hub.set_presence(true, if gated { "bridge" } else { "cockpit" }),
                Some("away") => hub.set_presence(false, if gated { "bridge" } else { "cockpit" }),
                _ => {}
            }
        }
        Some("night") => {
            hub.emit(crate::Event::new("human.night").title("Night mode").text("A human pressed the Night button"));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn silent_peer_is_dropped_after_the_limit() {
        let t0 = std::time::Instant::now();
        assert!(!peer_silent(t0, t0 + SILENT_LIMIT - Duration::from_secs(1)));
        assert!(peer_silent(t0, t0 + SILENT_LIMIT + Duration::from_secs(1)));
        assert!(PING_EVERY * 2 < SILENT_LIMIT); // a live browser gets two pings to answer
    }

    #[test]
    fn origin_check() {
        let mut h = HeaderMap::new();
        assert!(same_origin(&h, false));
        h.insert(header::ORIGIN, HeaderValue::from_static("http://127.0.0.1:7700"));
        assert!(same_origin(&h, false));
        h.insert(header::ORIGIN, HeaderValue::from_static("https://evil.example"));
        assert!(!same_origin(&h, false));
        h.insert(header::ORIGIN, HeaderValue::from_static("http://127.0.0.1:7700.evil.example"));
        assert!(!same_origin(&h, false));
    }

    #[test]
    fn host_check() {
        let mut h = HeaderMap::new();
        assert!(!local_host(&h));
        for (v, ok) in [("127.0.0.1:7700", true), ("localhost:7700", true), ("evil.example:7700", false),
                        ("127.0.0.1:7700.evil.example", false), ("127.0.0.1", false)] {
            h.insert(header::HOST, HeaderValue::from_static(v));
            assert_eq!(local_host(&h), ok, "{v}");
        }
    }

    #[test]
    fn cockpit_is_embedded() {
        assert!(COCKPIT.get_file("index.html").is_some());
    }
}
