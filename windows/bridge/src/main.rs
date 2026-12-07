//! Desk Companion: the Windows side of the Bridge.
//!
//! * A window showing the host's cockpit and terminal (`https://<host>:<port>/bridge`,
//!   loaded with the Bearer key; the page's websockets then use the session cookie).
//! * A tray icon: grey when not connected, green when connected, red while the
//!   host is looking at the screen (at least 3 s, with a notification).
//! * The `/eyes` websocket: answers screenshot, UI Automation and cursor requests.
//!
//! Both connections pin the host's self-signed certificate by its SHA-256.
//! Settings come from `%ProgramData%\DeskCompanion\config.json`, written by the
//! installer. Without that file, or without a reachable host (bare metal), the
//! app idles and says "Not connected".

#![windows_subsystem = "windows"]

mod eyes;
mod link;
mod pin;
mod tray;

use deskcompanion::{next_wake, page_for, Page};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
use tao::window::{Icon, WindowBuilder};
use tray::State;

const TITLE: &str = "Desk Companion";
/// The capture indicator stays red at least this long.
const RED_MIN: Duration = Duration::from_secs(3);

const IDLE_HTML: &str = r#"<!doctype html><meta charset="utf-8"><title>Desk Companion</title>
<body style="margin:0;height:100vh;display:grid;place-items:center;background:#16181d;color:#9aa0aa;font:16px system-ui,sans-serif">
<p>Not connected</p></body>"#;

#[derive(Clone, serde::Deserialize)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub key: String,
    /// SHA-256 of the host certificate's DER, hex (colons and case ignored).
    pub fingerprint: String,
}

impl Config {
    fn load() -> Option<Config> {
        let dir = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
        let path = std::path::Path::new(&dir).join("DeskCompanion").join("config.json");
        let mut c: Config = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        c.fingerprint = deskcompanion::normalize(&c.fingerprint);
        Some(c)
    }

    pub fn base(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// From the `/eyes` thread to the window thread.
#[derive(Debug)]
pub enum Ui {
    Connected,
    Disconnected,
    /// A capture wants to start; answer whether the icon is showing red.
    CaptureStart(tokio::sync::oneshot::Sender<bool>),
    CaptureEnd,
    /// Explorer restarted: the tray icon must be added again.
    TaskbarCreated,
}

fn main() {
    if let Err(e) = run() {
        tray::fatal(&format!("{e:#}"));
    }
}

fn run() -> anyhow::Result<()> {
    let config = Config::load();
    let event_loop = EventLoopBuilder::<Ui>::with_user_event().build();
    let window = WindowBuilder::new()
        .with_title(TITLE)
        .with_window_classname("DeskCompanion")
        .with_inner_size(tao::dpi::LogicalSize::new(1100.0, 750.0))
        .with_window_icon(Icon::from_rgba(tray::dot_rgba(State::Connected.color(), 32), 32, 32).ok())
        .build(&event_loop)?;
    // WebView2's default data folder is next to the exe, which a user can't write in Program Files.
    let data = std::env::var_os("LOCALAPPDATA").map(|d| std::path::PathBuf::from(d).join("DeskCompanion"));
    let mut context = wry::WebContext::new(data);
    let webview = wry::WebViewBuilder::new_with_web_context(&mut context).with_html(IDLE_HTML).build(&window)?;
    if let Some(c) = &config {
        // Before any navigation to the host: decides every certificate error.
        pin::install(&webview, c.fingerprint.clone())?;
    }
    let indicator = Arc::new(AtomicBool::new(false));
    let tray = tray::Tray::new(window.hwnd(), indicator.clone())?;
    let proxy = event_loop.create_proxy();
    tray::watch_taskbar(window.hwnd(), Box::new(move || {
        let _ = proxy.send_event(Ui::TaskbarCreated);
    }));

    if let Some(c) = config.clone() {
        let proxy = event_loop.create_proxy();
        std::thread::spawn(move || link::run(c, proxy, indicator));
    }

    let mut connected = false;
    let mut capturing = false;
    let mut red_until: Option<Instant> = None;
    event_loop.run(move |event, _, flow| {
        match event {
            Event::UserEvent(link @ (Ui::Connected | Ui::Disconnected)) => {
                let now = matches!(link, Ui::Connected);
                match (page_for(connected, now), &config) {
                    (Some(Page::Cockpit), Some(c)) => {
                        let mut h = wry::http::HeaderMap::new();
                        if let Ok(v) = format!("Bearer {}", c.key).parse() {
                            h.insert(wry::http::header::AUTHORIZATION, v);
                        }
                        let _ = webview.load_url_with_headers(&format!("https://{}/bridge", c.base()), h);
                    }
                    (Some(Page::Idle), _) => {
                        let _ = webview.load_html(IDLE_HTML);
                    }
                    _ => {}
                }
                connected = now;
            }
            Event::UserEvent(Ui::TaskbarCreated) => tray.taskbar_created(),
            Event::UserEvent(Ui::CaptureStart(ack)) => {
                capturing = true;
                // R19: the notification once per burst (when the icon turns red).
                let red = if red_until.is_none() { tray.notify_capture() } else { tray.set(State::Capturing) };
                red_until = Some(Instant::now() + RED_MIN);
                let _ = ack.send(red);
            }
            Event::UserEvent(Ui::CaptureEnd) => capturing = false,
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                tray.remove();
                *flow = ControlFlow::Exit;
                return;
            }
            Event::LoopDestroyed => {
                tray.remove();
                return;
            }
            _ => {}
        }
        if red_until.is_some_and(|t| !capturing && Instant::now() >= t) {
            red_until = None;
        }
        let state = match (red_until, connected) {
            (Some(_), _) => State::Capturing,
            (None, true) => State::Connected,
            (None, false) => State::Idle,
        };
        tray.set(state);
        // While the icon is missing (Explorer not back yet, or an add failed),
        // wake every 5 s: the `set` above then tries NIM_ADD again.
        *flow = match next_wake(Instant::now(), red_until, tray.is_shown()) {
            Some(t) => ControlFlow::WaitUntil(t),
            None => ControlFlow::Wait,
        };
    });
}
