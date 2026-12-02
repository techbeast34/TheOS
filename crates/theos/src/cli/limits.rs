//! Knowing my own budget, and waking myself up.
//!
//! - `theos statusline`: Claude Code's status-line command (managed
//!   settings). Claude Code pipes session JSON to it on every update,
//!   including `rate_limits` (5-hour and weekly usage %, reset times). We save
//!   that, so `theos limits` and `theos wake limit` can read it, and print a
//!   one-line status back.
//! - `theos wake`: wake-ups as transient systemd user timers that
//!   `theos tell` a message into the live Claude session. Unlike Claude
//!   Code's in-session cron, they outlive the session that set them
//!   (but not a reboot; for that, see `theos resume-arm`).

use super::{run_cmd, Out};
use crate::client::emit;
use crate::event::Event;
use anyhow::{bail, Context};
use chrono::{Local, TimeZone};
use clap::Subcommand;
use serde_json::{json, Value};
use std::io::Read;
use std::path::PathBuf;

fn status_file() -> PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(base).join("theos-claude-status.json")
}

fn hhmm(epoch: i64) -> String {
    Local.timestamp_opt(epoch, 0).single().map(|t| t.format("%a %H:%M").to_string()).unwrap_or_default()
}

/// One line for Claude Code's status bar, e.g. `Opus 5.5 · 5h 21% → Wed 03:00 · 7d 17% · ctx 41%`.
pub fn status_line(v: &Value) -> String {
    let mut parts = vec![v["model"]["display_name"].as_str().unwrap_or("Claude").to_string()];
    for (key, label) in [("five_hour", "5h"), ("seven_day", "7d")] {
        let l = &v["rate_limits"][key];
        if let Some(p) = l["used_percentage"].as_f64() {
            let reset = l["resets_at"].as_i64().filter(|_| key == "five_hour").map(|t| format!(" → {}", hhmm(t))).unwrap_or_default();
            parts.push(format!("{label} {p:.0}%{reset}"));
        }
    }
    if let Some(p) = v["context_window"]["used_percentage"].as_f64() {
        parts.push(format!("ctx {p:.0}%"));
    }
    parts.join(" · ")
}

pub fn statusline() -> Out {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let mut v: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    if v.is_object() {
        v["saved_at"] = json!(chrono::Utc::now().timestamp());
        let path = status_file();
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, serde_json::to_vec(&v)?).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
    println!("{}", status_line(&v));
    Ok(Value::Null)
}

fn saved() -> anyhow::Result<Value> {
    let s = std::fs::read_to_string(status_file())
        .context("no status saved yet (Claude Code hasn't run `theos statusline` since boot)")?;
    Ok(serde_json::from_str(&s)?)
}

pub fn limits() -> Out {
    let v = saved()?;
    let now = chrono::Utc::now().timestamp();
    let fmt = |l: &Value| json!({
        "used_pct": l["used_percentage"],
        "resets_at": l["resets_at"].as_i64().map(hhmm),
        "resets_in_min": l["resets_at"].as_i64().map(|t| (t - now) / 60),
    });
    Ok(json!({
        "five_hour": fmt(&v["rate_limits"]["five_hour"]),
        "seven_day": fmt(&v["rate_limits"]["seven_day"]),
        "context_pct": v["context_window"]["used_percentage"],
        "session_id": v["session_id"],
        "data_age_s": v["saved_at"].as_i64().map(|t| now - t),
    }))
}

#[derive(Subcommand)]
pub enum WakeCmd {
    /// Wake at a time: anything `systemd-run --on-calendar` takes, e.g. "03:07" or "2026-12-02 03:07".
    At { when: String, message: Vec<String> },
    /// Wake shortly after the 5-hour usage limit resets.
    Limit {
        /// Minutes after the reset.
        #[arg(long, default_value_t = 2)]
        after: i64,
        message: Vec<String>,
    },
    /// Pending wake-ups.
    List,
    /// Cancel one (unit name from `list`).
    Cancel { unit: String },
}

pub fn wake(cmd: WakeCmd) -> Out {
    match cmd {
        WakeCmd::At { when, message } => schedule(&when, &message.join(" ")),
        WakeCmd::Limit { after, message } => {
            let reset = saved()?["rate_limits"]["five_hour"]["resets_at"].as_i64()
                .context("no 5-hour reset time in the saved status")?;
            let t = Local.timestamp_opt(reset + after * 60, 0).single().context("bad reset time")?;
            schedule(&t.format("%Y-%m-%d %H:%M:%S").to_string(), &message.join(" "))
        }
        WakeCmd::List => {
            let out = run_cmd("systemctl", &["--user", "list-timers", "theos-wake-*", "--all", "--output=json"])?;
            Ok(json!({"timers": serde_json::from_str::<Value>(&out).unwrap_or(json!(out))}))
        }
        WakeCmd::Cancel { unit } => {
            if !unit.starts_with("theos-wake-") {
                bail!("not a theos wake-up: {unit}");
            }
            let unit = unit.trim_end_matches(".timer").trim_end_matches(".service");
            run_cmd("systemctl", &["--user", "stop", &format!("{unit}.timer")])?;
            Ok(json!({"ok": true, "cancelled": unit}))
        }
    }
}

fn schedule(when: &str, message: &str) -> Out {
    let message = message.trim();
    if message.is_empty() {
        bail!("say what to wake up for");
    }
    let unit = format!("theos-wake-{}", chrono::Utc::now().timestamp_millis());
    let theos = std::env::current_exe()?.display().to_string();
    run_cmd("systemd-run", &["--user", "--collect", &format!("--unit={unit}"), &format!("--on-calendar={when}"),
        "--description=TheOS: wake Claude", &theos, "tell", message])?;
    emit(Event::new("act.wake").title("wake-up set").text(format!("{when}: {message}")));
    Ok(json!({"ok": true, "unit": unit, "when": when}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_line_shows_limits_and_context() {
        let v = json!({"model": {"display_name": "Opus 5.5"},
            "rate_limits": {"five_hour": {"used_percentage": 21, "resets_at": 1796198400},
                            "seven_day": {"used_percentage": 17, "resets_at": 1796738400}},
            "context_window": {"used_percentage": 41.6}});
        let s = status_line(&v);
        assert!(s.starts_with("Opus 5.5 · 5h 21% → "), "{s}");
        assert!(s.ends_with(" · 7d 17% · ctx 42%"), "{s}");
    }

    #[test]
    fn status_line_survives_missing_fields() {
        assert_eq!(status_line(&Value::Null), "Claude");
    }
}
