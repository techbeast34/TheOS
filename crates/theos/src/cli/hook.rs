//! Claude Code hook entrypoint. Configured for every hook event in
//! ~claude/.claude/settings.json as `theos hook`.
//!
//! - Every event becomes a `brain.*` event on the bus (with the transcript
//!   path, so theosd can tail Claude's words).
//! - PreToolUse runs the guard rules; a hit becomes a `theos ask` and the
//!   human's answer decides. If theosd is down, guarded actions are denied
//!   (fail closed); everything else proceeds.

use super::Out;
use crate::client::{emit, Bus};
use crate::event::{clip, Event};
use crate::guard;
use serde_json::{json, Value};
use std::io::Read;
use std::time::Duration;

/// One-line human summary of a tool call.
pub fn summarize(tool: &str, input: &Value) -> String {
    let s = |k: &str| input.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    match tool {
        "Bash" => s("command"),
        "Read" | "Write" | "Edit" | "MultiEdit" => s("file_path"),
        "NotebookEdit" => s("notebook_path"),
        "Glob" => s("pattern"),
        "Grep" => format!("{}  in {}", s("pattern"), if s("path").is_empty() { ".".into() } else { s("path") }),
        "WebFetch" => s("url"),
        "WebSearch" => s("query"),
        "Task" | "Agent" => s("description"),
        "TodoWrite" => "update plan".into(),
        _ => clip(&input.to_string(), 300),
    }
}

/// Shrink large strings inside a JSON value so events stay small.
pub fn shrink(v: &Value, max: usize) -> Value {
    match v {
        Value::String(s) => Value::String(clip(s, max)),
        Value::Array(a) => Value::Array(a.iter().take(50).map(|x| shrink(x, max)).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), shrink(x, max))).collect()),
        other => other.clone(),
    }
}

/// Text of a tool result for display.
pub fn result_text(resp: &Value) -> String {
    let s = match resp {
        Value::String(s) => s.clone(),
        Value::Object(o) => {
            let mut parts = vec![];
            for k in ["stdout", "stderr", "content", "output", "result", "filePath"] {
                if let Some(t) = o.get(k).and_then(|v| v.as_str()).filter(|t| !t.trim().is_empty()) {
                    parts.push(t.to_string());
                }
            }
            if parts.is_empty() { resp.to_string() } else { parts.join("\n") }
        }
        other => other.to_string(),
    };
    clip(s.trim(), 2000)
}

pub fn to_event(p: &Value) -> Event {
    let name = p["hook_event_name"].as_str().unwrap_or("Unknown");
    let tool = p["tool_name"].as_str().unwrap_or("");
    let input = p.get("tool_input").cloned().unwrap_or(Value::Null);
    let mut data = json!({
        "session_id": p["session_id"], "transcript_path": p["transcript_path"], "cwd": p["cwd"],
    });
    let (kind, title, text) = match name {
        "PreToolUse" => {
            data["tool"] = json!(tool);
            data["input"] = shrink(&input, 4000);
            ("brain.tool.pre", tool.to_string(), summarize(tool, &input))
        }
        "PostToolUse" => {
            data["tool"] = json!(tool);
            data["input"] = shrink(&input, 1000);
            let resp = p.get("tool_response").cloned().unwrap_or(Value::Null);
            data["result"] = json!(result_text(&resp));
            ("brain.tool.post", tool.to_string(), summarize(tool, &input))
        }
        "UserPromptSubmit" => ("brain.prompt", "Prompt".into(), p["prompt"].as_str().unwrap_or("").to_string()),
        "Stop" => ("brain.stop", "Turn finished".into(), "Claude finished and is waiting.".into()),
        "SubagentStop" => ("brain.subagent.stop", "Sub-agent finished".into(), String::new()),
        "Notification" => ("brain.notify", "Claude needs attention".into(), p["message"].as_str().unwrap_or("").to_string()),
        "SessionStart" => ("brain.session.start", "Session started".into(), p["source"].as_str().unwrap_or("").to_string()),
        "SessionEnd" => ("brain.session.end", "Session ended".into(), p["reason"].as_str().unwrap_or("").to_string()),
        "PreCompact" => ("brain.compact", "Compacting memory".into(), "Context is full; Claude is summarizing its history.".into()),
        other => ("brain.other", other.to_string(), String::new()),
    };
    Event::new(kind).title(title).text(clip(&text, 4000)).data(data)
}

/// Why nobody can be asked to approve a guarded action, from theosd's `state` reply
/// (or the error reaching it). None: a human can be asked (or we can't tell: an
/// older theosd without `screens`, so ask as before).
pub fn degraded(state: &anyhow::Result<Value>) -> Option<String> {
    match state {
        Err(e) => Some(format!("theosd unreachable ({e:#}).")),
        Ok(s) if s["screens"].as_u64() == Some(0) =>
            Some("no screen can show approval questions (no cockpit page or Desk Companion connected).".into()),
        Ok(_) => None,
    }
}

/// Poll theosd's state until a human can be asked, up to `tries` times `pause` apart.
/// Covers the seconds after a theosd or cockpit restart, while pages reconnect (their
/// backoff tops out at 5 s), so those don't read as "degraded". Returns the last reply.
pub fn settle(mut poll: impl FnMut() -> anyhow::Result<Value>, tries: u32, pause: Duration) -> anyhow::Result<Value> {
    let mut r = poll();
    for _ in 1..tries {
        if degraded(&r).is_none() { break; }
        std::thread::sleep(pause);
        r = poll();
    }
    r
}

fn decision(allow: bool, reason: &str) -> Value {
    json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": if allow { "allow" } else { "deny" },
        "permissionDecisionReason": reason,
    }})
}

/// The claude-code wrapper prepends its own alsa-lib to LD_LIBRARY_PATH (for
/// voice input). Claude's Bash commands inherit it, and programs started
/// directly from them (chromium, anything built against a different glibc)
/// then fail with GLIBC_x errors. Claude Code sources $CLAUDE_ENV_FILE before
/// each Bash command, and a SessionStart hook is the sanctioned way to fill
/// it: give Bash the variable without the wrapper's entries.
fn clean_shell_env() {
    let (Some(file), Some(cur)) = (std::env::var_os("CLAUDE_ENV_FILE"), std::env::var("LD_LIBRARY_PATH").ok()) else { return };
    let Some(line) = shell_env_line(&cur) else { return };
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
        let _ = writeln!(f, "{line}");
    }
}

/// The line to source, or None if there's nothing of the wrapper's to remove.
fn shell_env_line(ld: &str) -> Option<String> {
    let all: Vec<&str> = ld.split(':').filter(|e| !e.is_empty()).collect();
    let kept: Vec<&str> = all.iter().copied().filter(|e| !e.contains("-alsa-lib-")).collect();
    if kept.len() == all.len() {
        return None;
    }
    Some(if kept.is_empty() { "unset LD_LIBRARY_PATH".into() } else { format!("export LD_LIBRARY_PATH='{}'", kept.join(":")) })
}

pub fn run() -> Out {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw)?;
    let p: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let ev = to_event(&p);
    if ev.kind == "brain.session.start" {
        clean_shell_env();
    }
    let is_pre = ev.kind == "brain.tool.pre";
    let tool = p["tool_name"].as_str().unwrap_or("").to_string();
    let input = p.get("tool_input").cloned().unwrap_or(Value::Null);
    emit(ev);

    if !is_pre || std::env::var("THEOS_GUARD").as_deref() == Ok("off") {
        return Ok(Value::Null);
    }
    let Some(hit) = guard::check_tool(&tool, &input) else { return Ok(Value::Null) };

    // Nobody to ask (theosd down, or no screen to show the question): say so at once
    // instead of waiting out the ask, and create no question that could surface later.
    let state = settle(|| Bus::connect().and_then(|mut b| b.call(&json!({"op": "state"}), Some(Duration::from_secs(2)))),
                       13, Duration::from_millis(500));
    if let Some(why) = degraded(&state) {
        return Ok(decision(false, &format!(
            "TheOS DEGRADED: {why} Guarded action ({}) needs a human's approval and nobody can be asked.", hit.rule)));
    }

    let what = summarize(&tool, &input);
    let question = format!("Claude wants to run:\n\n{what}\n\nThis {}. Allow it?", hit.reason);
    let answer = Bus::connect().and_then(|mut b| {
        b.call(&json!({"op": "ask", "question": question, "choices": ["Allow once", "Deny"], "timeout": 540}),
               Some(Duration::from_secs(560)))
    });
    let out = match answer {
        Ok(r) if r["answer"].as_str().is_some_and(|a| a.to_lowercase().starts_with("allow")) => {
            decision(true, &format!("A human approved this ({} rule).", hit.rule))
        }
        Ok(r) => decision(false, &format!(
            "A human denied this ({} rule). Their answer: {}. Find another way or ask them with `theos ask`.",
            hit.rule, r["answer"].as_str().unwrap_or(""))),
        Err(e) => decision(false, &format!("Guarded action ({}) needs human approval, but asking failed: {e:#}", hit.rule)),
    };
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_the_wrappers_alsa_lib() {
        assert_eq!(shell_env_line("/nix/store/x-alsa-lib-1.2/lib").as_deref(), Some("unset LD_LIBRARY_PATH"));
        assert_eq!(shell_env_line("/nix/store/x-alsa-lib-1.2/lib:/run/opengl-driver/lib").as_deref(),
                   Some("export LD_LIBRARY_PATH='/run/opengl-driver/lib'"));
        assert_eq!(shell_env_line("/run/opengl-driver/lib"), None);
        assert_eq!(shell_env_line(""), None);
    }

    #[test]
    fn maps_hook_payloads() {
        let e = to_event(&json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
            "tool_input": {"command": "nvidia-smi"}, "transcript_path": "/home/claude/.claude/projects/x/s.jsonl"}));
        assert_eq!(e.kind, "brain.tool.pre");
        assert_eq!(e.title, "Bash");
        assert_eq!(e.text, "nvidia-smi");
        assert_eq!(e.data["transcript_path"], "/home/claude/.claude/projects/x/s.jsonl");

        let e = to_event(&json!({"hook_event_name": "PostToolUse", "tool_name": "Bash",
            "tool_input": {"command": "echo hi"}, "tool_response": {"stdout": "hi", "stderr": ""}}));
        assert_eq!(e.data["result"], "hi");

        assert_eq!(to_event(&json!({"hook_event_name": "UserPromptSubmit", "prompt": "do it"})).text, "do it");
        assert_eq!(to_event(&json!({"hook_event_name": "Stop"})).kind, "brain.stop");
    }

    #[test]
    fn shrink_clips_nested() {
        let v = shrink(&json!({"a": "x".repeat(100), "b": [1, "y".repeat(100)]}), 10);
        assert_eq!(v["a"].as_str().unwrap().chars().count(), 10);
        assert_eq!(v["b"][0], 1);
    }

    #[test]
    fn settle_waits_out_a_reconnect() {
        let mut replies = vec![Ok(json!({"screens": 0})), Ok(json!({"screens": 0})), Ok(json!({"screens": 1}))].into_iter();
        let r = settle(|| replies.next().unwrap(), 5, Duration::ZERO);
        assert_eq!(degraded(&r), None); // a page came back: ask as usual

        let mut n = 0;
        let r = settle(|| { n += 1; Ok(json!({"screens": 0})) }, 4, Duration::ZERO);
        assert_eq!(n, 4); // gave up after the tries
        assert!(degraded(&r).is_some());

        let mut n = 0;
        let _ = settle(|| { n += 1; Ok(json!({"screens": 2})) }, 4, Duration::ZERO);
        assert_eq!(n, 1); // healthy: one call, no waiting
    }

    #[test]
    fn degraded_reasons() {
        assert_eq!(degraded(&Ok(json!({"ok": true, "screens": 1}))), None);
        assert_eq!(degraded(&Ok(json!({"ok": true}))), None); // older theosd: unknown, ask as today
        assert_eq!(degraded(&Ok(json!({"ok": true, "screens": 0}))).unwrap(),
            "no screen can show approval questions (no cockpit page or Desk Companion connected).");
        assert!(degraded(&Err(anyhow::anyhow!("connection refused"))).unwrap().starts_with("theosd unreachable (connection refused)"));
    }

    #[test]
    fn decisions() {
        let d = decision(false, "no");
        assert_eq!(d["hookSpecificOutput"]["permissionDecision"], "deny");
    }
}
