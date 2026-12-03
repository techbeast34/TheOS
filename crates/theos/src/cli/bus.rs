use super::Out;
use crate::client::{emit, Bus};
use crate::event::Event;
use anyhow::{bail, Context};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::time::Duration;

/// Deprecated (owner, 2026-12-02): narration belongs in Claude's replies, which
/// MIND already shows. Still emits, so nothing breaks before removal.
pub fn say(text: &str) -> Out {
    eprintln!("theos say is deprecated and will be removed; narrate in your replies instead");
    if text.trim().is_empty() {
        bail!("nothing to say");
    }
    let id = emit(Event::new("say").text(text)).context("theosd unreachable; nobody heard that")?;
    Ok(json!({"ok": true, "id": id, "deprecated": true}))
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

/// Arm the resume/start-fresh dialog for the next boot only. See
/// `brain/resume-prompt.sh`: it consumes (deletes) this file the moment it
/// runs, so it never fires on a later, unrelated boot.
pub fn resume_arm(session_id: &str) -> Out {
    resume_arm_with(session_id, false, None)
}

/// `auto`: resume without the dialog. `after_pid`: hand off now: once that
/// process (the Claude currently running this session elsewhere) exits,
/// start the resume service and open a cockpit terminal attached to it.
pub fn resume_arm_with(session_id: &str, auto: bool, after_pid: Option<i32>) -> Out {
    let id = session_id.trim();
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail!("not a plausible session id: {session_id:?}");
    }
    let path = crate::paths::resume_arm_file();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, if auto { format!("auto:{id}") } else { id.to_string() })?;
    if let Some(pid) = after_pid {
        let theos = std::env::current_exe()?.display().to_string();
        let script = format!(
            "while kill -0 {pid} 2>/dev/null; do sleep 1; done; \
             systemctl --user start theos-resume-prompt.service; \
             {theos} win launch -w 1 foot --app-id=theos-resume -- sh -c \
               'until tmux -L resume has-session -t resume 2>/dev/null; do sleep 1; done; exec tmux -L resume attach -t resume'"
        );
        super::run_cmd("systemd-run", &["--user", "--collect", "--unit=theos-handoff", "--description=TheOS: move a Claude session into the cockpit", "sh", "-c", &script])?;
        emit(Event::new("act.resume_arm").title("hand-off").text(format!("session {id} moves into the cockpit when pid {pid} exits")));
        return Ok(json!({"ok": true, "session_id": id, "handoff_after_pid": pid}));
    }
    emit(Event::new("act.resume_arm").title("armed for next boot").text(format!("will offer to resume {id} on the next boot, once")));
    Ok(json!({"ok": true, "path": path, "session_id": id}))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_arm_rejects_implausible_ids() {
        for bad in ["", "   ", "'; rm -rf /", "has spaces", "semi;colon"] {
            assert!(resume_arm(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn resume_arm_accepts_a_real_session_id() {
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: this test doesn't run concurrently with anything else that
        // reads THEOS_RESUME_ARM_FILE (no other test sets it).
        unsafe { std::env::set_var("THEOS_RESUME_ARM_FILE", dir.path().join("resume-next")) };
        let r = resume_arm("9e5c17c5-9417-47a8-984b-e1636a8c65a0").unwrap();
        assert_eq!(r["ok"], true);
        let written = std::fs::read_to_string(dir.path().join("resume-next")).unwrap();
        assert_eq!(written, "9e5c17c5-9417-47a8-984b-e1636a8c65a0");
        unsafe { std::env::remove_var("THEOS_RESUME_ARM_FILE") };
    }
}
