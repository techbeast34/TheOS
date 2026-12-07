use super::Out;
use crate::client::{emit, Bus};
use crate::event::Event;
use anyhow::bail;
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::time::Duration;

pub fn ask(question: &str, choices: Vec<String>, timeout: f64) -> Out {
    let mut bus = Bus::connect()?;
    let r = bus.call(&json!({"op": "ask", "question": question, "choices": choices, "timeout": timeout}), None)?;
    Ok(json!({"ok": true, "answer": r["answer"], "by": r["by"], "ask_id": r["ask_id"]}))
}

/// Offer a task to the humans: "are you there, and would you do this?"
///
/// Some steps are faster for a person at the desk than for Claude (reading a
/// value off a web page, a few clicks, a physical action) because every
/// screenshot costs tokens and time. This asks whether someone will take it.
/// Silence means nobody is here: after `timeout` seconds Claude carries on.
/// Presence is never guessed from the mouse (it picks up vibration).
///
/// Returns `{"outcome": "human"|"claude", ...}`. `outcome: "human"` includes
/// the human's `result` (whatever they typed, or "Done").
pub fn handoff(task: &str, why: Option<&str>, timeout: f64, done_timeout: f64) -> Out {
    const TAKE: &str = "I'll do it";
    const PASS: &str = "You do it";
    // A timeout comes back as an error; so does a missing daemon (then nobody
    // can see the question either). Both mean: Claude carries on.
    let ask = |q: &str, choices: &[&str], t: f64| -> Value {
        Bus::connect()
            .and_then(|mut b| b.call(&json!({"op": "ask", "question": q, "choices": choices, "timeout": t}), None))
            .unwrap_or_else(|e| json!({"ok": false, "error": e.to_string()}))
    };
    let q = match why {
        Some(w) => format!("Are you there? Could you do this? {task}\n(Faster for a human: {w}.) If nobody answers in {}s, Claude does it.", timeout as u64),
        None => format!("Are you there? Could you do this? {task}\nIf nobody answers in {}s, Claude does it.", timeout as u64),
    };
    let r = ask(&q, &[TAKE, PASS], timeout);
    let answer = r["answer"].as_str().unwrap_or("");
    if r["ok"] == json!(false) || answer.is_empty() {
        emit(Event::new("handoff.claude").title("Nobody answered: Claude carries on").text(task));
        return Ok(json!({"ok": true, "outcome": "claude", "reason": "no answer", "detail": r["error"], "task": task}));
    }
    if answer == PASS {
        emit(Event::new("handoff.claude").title("Handed back: Claude does it").text(task));
        return Ok(json!({"ok": true, "outcome": "claude", "reason": "human passed", "by": r["by"], "task": task}));
    }
    // "I'll do it" (or anything typed that isn't "You do it"): wait for the result.
    let note = if answer == TAKE { None } else { Some(answer.to_string()) };
    emit(Event::new("handoff.human").title("A human is doing it").text(task));
    let q2 = format!("Tell Claude when it's done (type the result if there is one): {task}");
    let r2 = ask(&q2, &["Done", "Couldn't: you take it"], done_timeout);
    let res = r2["answer"].as_str().unwrap_or("");
    if r2["ok"] == json!(false) || res.is_empty() || res.starts_with("Couldn't") {
        let reason = if res.is_empty() { "no result in time" } else { "human handed it back" };
        emit(Event::new("handoff.claude").title("Back to Claude").text(task));
        return Ok(json!({"ok": true, "outcome": "claude", "reason": reason, "note": note, "task": task}));
    }
    Ok(json!({"ok": true, "outcome": "human", "result": res, "note": note, "by": r2["by"], "task": task}))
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

pub fn warn_event(title: &str, text: &str) -> Event {
    Event::new("sys.warn").title(title).text(text)
}

/// `theos event warn`: fails (non-zero exit) when theosd did not take it.
pub fn warn(title: &str, text: &str) -> Out {
    let text = text.trim();
    if text.is_empty() {
        bail!("empty warning");
    }
    match emit(warn_event(title, text)) {
        Some(id) => Ok(json!({"ok": true, "id": id})),
        None => bail!("theosd did not take the warning (is it running?)"),
    }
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
/// `waitpid` (util-linux, pidfd) blocks without polling: an earlier
/// `kill -0`/`sleep 1` loop put an exec a second on the kernel feed.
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
            "waitpid {pid} 2>/dev/null; \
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

/// Whether a human marked themselves present (attended vs autonomous).
pub fn presence() -> Out {
    let mut r = Bus::connect()?.call(&json!({"op": "presence"}), Some(Duration::from_secs(5)))?;
    let mode = if r["present"] == json!(true) { "attended" } else { "autonomous" };
    if let Some(o) = r.as_object_mut() {
        o.insert("ok".into(), json!(true));
        o.insert("mode".into(), json!(mode));
    }
    Ok(r)
}

pub fn pause(op: &str) -> Out {
    let r = Bus::connect()?.call(&json!({"op": op}), Some(Duration::from_secs(5)))?;
    Ok(json!({"ok": true, "paused": r["paused"]}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warn_event_is_a_sys_warn() {
        let e = warn_event("Windows VM failed", "step: theos vm preflight");
        assert_eq!((e.kind.as_str(), e.title.as_str(), e.text.as_str()), ("sys.warn", "Windows VM failed", "step: theos vm preflight"));
    }

    #[test]
    fn event_warn_parses() {
        use clap::Parser;
        let c = crate::cli::Cli::try_parse_from(["theos", "event", "warn", "-t", "VM", "it", "broke"]).unwrap();
        match c.cmd {
            crate::cli::Cmd::Event { cmd: crate::cli::EventCmd::Warn { title, text } } => assert_eq!((title.as_str(), text.join(" ").as_str()), ("VM", "it broke")),
            _ => panic!("wrong command"),
        }
    }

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
