//! The `/eyes` websocket to the host. Requests carry an id that the reply
//! echoes. One request runs at a time (a second gets `Err("busy")`); a request
//! gets `Err("timed out")` after 30 s. Frames keep being read while a request
//! runs, so a host that closes is noticed at once, and a ping every 20 s with
//! no pong for 40 s drops a dead link. Also decides "connected": the window
//! shows the cockpit while this link is up.

use crate::{eyes, pin, Config, Ui};
use deskcompanion::{capture_ack, pong_overdue, precheck, PING_EVERY, REQUEST_TIMEOUT};
use futures_util::{SinkExt, StreamExt};
use proto::{request_id, EyesReply, EyesRequest, EyesResp};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tao::event_loop::EventLoopProxy;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::Connector;

const RETRY: Duration = Duration::from_secs(5);
/// How long to wait for the UI thread to confirm the icon is red.
const ACK_TIMEOUT: Duration = Duration::from_secs(2);

/// Held for the life of one capture: marks the worker busy, and on any exit
/// (a normal return, a refusal, or a panic unwinding the blocking task)
/// clears that and lets the tray leave red.
struct CaptureGuard {
    busy: Arc<AtomicBool>,
    proxy: EventLoopProxy<Ui>,
}

impl CaptureGuard {
    fn new(busy: &Arc<AtomicBool>, proxy: &EventLoopProxy<Ui>) -> CaptureGuard {
        busy.store(true, Ordering::SeqCst);
        CaptureGuard { busy: busy.clone(), proxy: proxy.clone() }
    }
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::SeqCst);
        let _ = self.proxy.send_event(Ui::CaptureEnd);
    }
}

/// Runs forever on its own thread: connect, serve, and retry every 5 s.
/// `indicator` is true while the tray icon is on the taskbar (set by the UI thread).
pub fn run(config: Config, proxy: EventLoopProxy<Ui>, indicator: Arc<AtomicBool>) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
    // True while a capture runs on the blocking pool, even past its timeout.
    let worker_busy = Arc::new(AtomicBool::new(false));
    rt.block_on(async {
        loop {
            let _ = session(&config, &proxy, &indicator, &worker_busy).await;
            let _ = proxy.send_event(Ui::Disconnected);
            tokio::time::sleep(RETRY).await;
        }
    });
}

type Job = Pin<Box<dyn Future<Output = (u64, EyesResp)> + Send>>;

fn reply(id: u64, resp: EyesResp) -> anyhow::Result<Message> {
    Ok(Message::Text(serde_json::to_string(&EyesReply { id, resp })?.into()))
}

async fn session(config: &Config, proxy: &EventLoopProxy<Ui>, indicator: &AtomicBool, worker_busy: &Arc<AtomicBool>) -> anyhow::Result<()> {
    let mut req = format!("wss://{}/eyes", config.base()).into_client_request()?;
    req.headers_mut().insert("Authorization", format!("Bearer {}", config.key).parse()?);
    let tls = Connector::Rustls(pin::client_config(&config.fingerprint)?);
    let connect = tokio_tungstenite::connect_async_tls_with_config(req, None, false, Some(tls));
    let (ws, _) = tokio::time::timeout(Duration::from_secs(10), connect).await??;
    let (mut tx, mut rx) = ws.split();
    let _ = proxy.send_event(Ui::Connected);

    let mut job: Option<Job> = None;
    let mut ping = tokio::time::interval(PING_EVERY);
    let mut last_pong = Instant::now();
    loop {
        tokio::select! {
            msg = rx.next() => match msg {
                None => return Ok(()),
                Some(msg) => match msg? {
                    Message::Text(text) => {
                        let id = request_id(&text);
                        let req = match serde_json::from_str::<EyesRequest>(&text) {
                            Ok(r) => r.req,
                            Err(e) => { tx.send(reply(id, EyesResp::Err(format!("bad request: {e}")))?).await?; continue; }
                        };
                        let busy = job.is_some() || worker_busy.load(Ordering::SeqCst);
                        if let Some(resp) = precheck(&req, busy, indicator.load(Ordering::SeqCst)) {
                            tx.send(reply(id, resp)?).await?;
                            continue;
                        }
                        // Every request reads the screen or its UI: the tray goes red
                        // first, and the capture runs only once the UI thread confirms
                        // the icon is showing red (R18).
                        let guard = CaptureGuard::new(worker_busy, proxy);
                        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                        let _ = proxy.send_event(Ui::CaptureStart(ack_tx));
                        job = Some(Box::pin(async move {
                            let ack = tokio::time::timeout(ACK_TIMEOUT, ack_rx).await.ok().and_then(|r| r.ok());
                            if let Some(refused) = capture_ack(ack) {
                                drop(guard);
                                return (id, refused);
                            }
                            let work = tokio::task::spawn_blocking(move || {
                                let _guard = guard;
                                eyes::answer(req)
                            });
                            let resp = match tokio::time::timeout(REQUEST_TIMEOUT, work).await {
                                Ok(Ok(r)) => r,
                                Ok(Err(e)) => EyesResp::Err(format!("eyes task failed: {e}")),
                                Err(_) => EyesResp::Err("timed out".into()),
                            };
                            (id, resp)
                        }));
                    }
                    Message::Pong(_) => last_pong = Instant::now(),
                    Message::Close(_) => return Ok(()),
                    _ => {}
                },
            },
            (id, resp) = async { job.as_mut().unwrap().await }, if job.is_some() => {
                job = None;
                tx.send(reply(id, resp)?).await?;
            }
            _ = ping.tick() => {
                if pong_overdue(last_pong.elapsed()) {
                    anyhow::bail!("no pong from the host");
                }
                tx.send(Message::Ping(Vec::new().into())).await?;
            }
        }
    }
}
