//! Tail a Claude Code transcript (JSONL) and surface Claude's own words.
//!
//! Hooks show *what* Claude does; the transcript shows what it *says* and,
//! when available, its reasoning. Both go to the MIND monitor.

use super::Hub;
use crate::event::{clip, Event};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncSeekExt, BufReader};

/// Extract displayable events from one transcript line.
pub fn events_from_line(line: &str) -> Vec<Event> {
    let Ok(v) = serde_json::from_str::<Value>(line) else { return vec![] };
    if v.get("type").and_then(|t| t.as_str()) != Some("assistant") {
        return vec![];
    }
    let Some(items) = v.pointer("/message/content").and_then(|c| c.as_array()) else { return vec![] };
    items
        .iter()
        .filter_map(|it| {
            let (kind, body) = match it.get("type")?.as_str()? {
                "text" => ("brain.text", it.get("text")?.as_str()?),
                "thinking" => ("brain.thinking", it.get("thinking")?.as_str()?),
                _ => return None,
            };
            let body = body.trim();
            if body.is_empty() {
                return None;
            }
            Some(Event::new(kind).text(clip(body, 8000)).data(json!({"session": v.get("sessionId")})))
        })
        .collect()
}

pub async fn tail(hub: Arc<Hub>, path: PathBuf) {
    let Ok(mut f) = tokio::fs::File::open(&path).await else { return };
    // Start from the end: the hook that told us about this file fired after
    // the earlier lines were already relevant history, not news.
    let mut pos = f.seek(std::io::SeekFrom::End(0)).await.unwrap_or(0);
    let mut reader = BufReader::new(f);
    let mut buf = String::new();
    loop {
        buf.clear();
        match reader.read_line(&mut buf).await {
            Ok(0) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                // Detect truncation/rotation.
                if let Ok(m) = tokio::fs::metadata(&path).await {
                    if m.len() < pos {
                        return;
                    }
                }
            }
            Ok(n) if buf.ends_with('\n') => {
                pos += n as u64;
                for ev in events_from_line(&buf) {
                    hub.emit(ev);
                }
            }
            Ok(n) => {
                // Partial line: rewind and wait for the rest.
                let _ = reader.seek(std::io::SeekFrom::Current(-(n as i64))).await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_text_and_thinking() {
        let line = r#"{"type":"assistant","sessionId":"s1","message":{"content":[
            {"type":"thinking","thinking":"I should check the GPU first."},
            {"type":"text","text":"Checking the GPU."},
            {"type":"tool_use","name":"Bash","input":{}}]}}"#
            .replace('\n', "");
        let evs = events_from_line(&line);
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].kind, "brain.thinking");
        assert_eq!(evs[1].text, "Checking the GPU.");
        assert!(events_from_line(r#"{"type":"user","message":{"content":"hi"}}"#).is_empty());
        assert!(events_from_line("not json").is_empty());
    }
}
