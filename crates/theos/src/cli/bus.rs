use super::Out;
use crate::client::{emit, Bus};
use crate::event::Event;
use anyhow::{bail, Context};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::time::Duration;

pub fn say(text: &str) -> Out {
    if text.trim().is_empty() {
        bail!("nothing to say");
    }
    let id = emit(Event::new("say").text(text)).context("theosd unreachable; nobody heard that")?;
    Ok(json!({"ok": true, "id": id}))
}

pub fn ask(question: &str, choices: Vec<String>, timeout: f64) -> Out {
    let mut bus = Bus::connect()?;
    let r = bus.call(&json!({"op": "ask", "question": question, "choices": choices, "timeout": timeout}), None)?;
    Ok(json!({"ok": true, "answer": r["answer"], "by": r["by"], "ask_id": r["ask_id"]}))
}

pub fn answer(ask_id: u64, answer: &str) -> Out {
    Bus::connect()?.call(&json!({"op": "answer", "ask_id": ask_id, "answer": answer}), Some(Duration::from_secs(5)))?;
    Ok(json!({"ok": true}))
}

/// Type a message into Claude's tmux session as if typed at its prompt.
pub fn tell(text: &str) -> Out {
    let text = text.trim();
    if text.is_empty() {
        return Ok(json!({"ok": false, "error": "empty message"}));
    }
    let (sock, sess) = crate::paths::brain_tmux();
    super::run_cmd("tmux", &["-L", &sock, "send-keys", "-t", &sess, "-l", text])?;
    super::run_cmd("tmux", &["-L", &sock, "send-keys", "-t", &sess, "Enter"])?;
    emit(Event::new("human.message").title("Human → Claude").text(text));
    Ok(json!({"ok": true}))
}

pub fn watch(kinds: Vec<String>, telemetry: bool) -> Out {
    let mut bus = Bus::connect()?;
    bus.call(&json!({"op": "subscribe", "kinds": kinds, "telemetry": telemetry}), None)?;
    let stdout = std::io::stdout();
    while let Some(v) = bus.recv()? {
        let mut out = stdout.lock();
        if writeln!(out, "{v}").and_then(|_| out.flush()).is_err() {
            break; // reader went away (e.g. piped into head)
        }
    }
    Ok(Value::Null)
}

/// Read the journal from disk (complete history), falling back to the
/// daemon's in-memory history if the journal isn't readable.
pub fn log(n: usize, kinds: Vec<String>, grep: Option<String>) -> Out {
    let grep = grep.map(|g| g.to_lowercase());
    let keep = |e: &Event| {
        e.matches(&kinds)
            && grep.as_ref().is_none_or(|g| e.text.to_lowercase().contains(g) || e.title.to_lowercase().contains(g))
    };
    let mut out: Vec<Event> = vec![];
    for path in crate::daemon::journal_files().iter().rev() {
        let Ok(f) = std::fs::File::open(path) else { continue };
        let mut day: Vec<Event> = std::io::BufReader::new(f)
            .lines()
            .map_while(Result::ok)
            .filter_map(|l| serde_json::from_str::<Event>(&l).ok())
            .filter(|e| keep(e))
            .collect();
        day.append(&mut out);
        out = day;
        if out.len() >= n {
            break;
        }
    }
    if out.is_empty() {
        if let Ok(mut bus) = Bus::connect() {
            let r = bus.call(&json!({"op": "history", "n": 5000, "kinds": kinds}), Some(Duration::from_secs(3)))?;
            out = serde_json::from_value::<Vec<Event>>(r["events"].clone()).unwrap_or_default().into_iter().filter(|e| keep(e)).collect();
        }
    }
    let skip = out.len().saturating_sub(n);
    Ok(json!({"count": out.len() - skip, "events": &out[skip..]}))
}

pub fn pause(op: &str) -> Out {
    let r = Bus::connect()?.call(&json!({"op": op}), Some(Duration::from_secs(5)))?;
    Ok(json!({"ok": true, "paused": r["paused"]}))
}
