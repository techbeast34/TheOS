//! The `/eyes` websocket to the host: one request in, one answer out. Also
//! decides "connected": the window loads the cockpit once this link is up.

use crate::{eyes, pin, Config, Ui};
use futures_util::{SinkExt, StreamExt};
use proto::{EyesReq, EyesResp};
use std::time::Duration;
use tao::event_loop::EventLoopProxy;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::Connector;

const RETRY: Duration = Duration::from_secs(5);

/// Runs forever on its own thread: connect, serve, and retry every 5 s.
pub fn run(config: Config, proxy: EventLoopProxy<Ui>) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
    rt.block_on(async {
        loop {
            let _ = session(&config, &proxy).await;
            let _ = proxy.send_event(Ui::Disconnected);
            tokio::time::sleep(RETRY).await;
        }
    });
}

async fn session(config: &Config, proxy: &EventLoopProxy<Ui>) -> anyhow::Result<()> {
    let mut req = format!("wss://{}/eyes", config.base()).into_client_request()?;
    req.headers_mut().insert("Authorization", format!("Bearer {}", config.key).parse()?);
    let tls = Connector::Rustls(pin::client_config(&config.fingerprint)?);
    let connect = tokio_tungstenite::connect_async_tls_with_config(req, None, false, Some(tls));
    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(10), connect).await??;
    let _ = proxy.send_event(Ui::Connected);
    while let Some(msg) = ws.next().await {
        let Message::Text(text) = msg? else { continue };
        let resp = match serde_json::from_str::<EyesReq>(&text) {
            Ok(req) => {
                // Every request reads the screen or its UI: the tray goes red.
                let _ = proxy.send_event(Ui::CaptureStart);
                let r = tokio::task::spawn_blocking(move || eyes::answer(req)).await
                    .unwrap_or_else(|e| EyesResp::Err(format!("eyes task failed: {e}")));
                let _ = proxy.send_event(Ui::CaptureEnd);
                r
            }
            Err(e) => EyesResp::Err(format!("bad request: {e}")),
        };
        ws.send(Message::Text(serde_json::to_string(&resp)?.into())).await?;
    }
    Ok(())
}
