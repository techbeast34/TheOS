//! Knowing my own budget, and waking myself up.
//!
//! - `theos statusline`: Claude Code's status-line command (managed
//!   settings). Claude Code pipes session JSON to it on every update,
//!   including `rate_limits` (5-hour and weekly usage %, reset times). We save
//!   that, so `theos limits` and `theos wake limit` can read it, and print a
//!   one-line status back.
//! - `theos wake`: wake-ups as transient systemd user timers that
//!   `theos tell` a message into the live Claude session. Unlike Claude
//!   Code's in-session cron, they outlive the session that set them.
//!   Each is also saved to `paths::wakes_dir()`, and `theos wake restore`
//!   (a user service at login) re-arms them after a reboot; ones that came
//!   due while the machine was off fire a few minutes after login, marked
//!   late. The timer runs `/run/current-system/sw/bin/theos`, never a
//!   /nix/store path, so garbage collection can't break a pending wake-up.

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
        let prev: Value = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
        keep_missing_limits(&prev, &mut v);
        if let Some(msg) = crossed(&prev, &v) {
            warn(&msg);
        }
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, serde_json::to_vec(&v)?).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
    println!("{}", status_line(&v));
    Ok(Value::Null)
}

/// Claude Code sometimes sends an update without one of the limits (seen
/// right after a 5-hour reset). Keep the last known figure instead of
/// blanking `theos limits`, the cockpit meter and the warning baseline.
fn keep_missing_limits(prev: &Value, v: &mut Value) {
    for key in ["five_hour", "seven_day"] {
        let old = &prev["rate_limits"][key];
        if old.is_object() && !v["rate_limits"][key].is_object() {
            if !v["rate_limits"].is_object() {
                v["rate_limits"] = json!({});
            }
            v["rate_limits"][key] = old.clone();
        }
    }
}

const THRESHOLDS: [f64; 2] = [80.0, 95.0];

/// A warning if this update pushed a usage limit past 80% or 95%. Compared
/// within the same reset window only: a new window starts from 0.
fn crossed(prev: &Value, now: &Value) -> Option<String> {
    let mut hit: Option<(f64, &str, i64, f64)> = None;
    for (key, label) in [("five_hour", "5-hour"), ("seven_day", "weekly")] {
        let (p, n) = (&prev["rate_limits"][key], &now["rate_limits"][key]);
        let Some(np) = n["used_percentage"].as_f64() else { continue };
        let reset = n["resets_at"].as_i64().unwrap_or(0);
        let pp = if p["resets_at"].as_i64() == Some(reset) { p["used_percentage"].as_f64().unwrap_or(0.0) } else { 0.0 };
        for t in THRESHOLDS {
            if pp < t && np >= t && hit.is_none_or(|h| t > h.0) {
                hit = Some((t, label, reset, np));
            }
        }
    }
    let (t, label, reset, np) = hit?;
    let advice = if t >= 95.0 {
        "Stop starting new work: commit or checkpoint now, update ~/notes/machine.md, and `theos wake limit` with what's left."
    } else {
        "Finish the current change rather than starting a new one, and keep ~/notes/machine.md current."
    };
    Some(format!("[TheOS] Usage warning: {label} limit at {np:.0}% (resets {}). {advice}", hhmm(reset)))
}

/// Put the warning on the bus (cockpit) and type it into my own session,
/// if I'm running in tmux (the brain or resume service): otherwise the
/// message would land in whichever Claude the brain tmux holds.
fn warn(msg: &str) {
    emit(Event::new("sys.warn").title("Claude usage").text(msg));
    if std::env::var_os("TMUX").is_some() {
        let _ = super::bus::tell(msg);
    }
}

/// For theosd (root): Claude's usage limits from the newest saved status
/// under /run/user/*. Percentages read as 0 once their reset time has passed
/// (the saved figure predates the reset). Null if there's no status file.
pub fn usage_snapshot(run_user: &std::path::Path, now: i64) -> Value {
    let newest = std::fs::read_dir(run_user).into_iter().flatten().flatten()
        .map(|d| d.path().join("theos-claude-status.json"))
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .max();
    let Some((_, path)) = newest else { return Value::Null };
    let Ok(v) = std::fs::read_to_string(&path).map(|s| serde_json::from_str::<Value>(&s).unwrap_or(Value::Null)) else { return Value::Null };
    let one = |key: &str| {
        let l = &v["rate_limits"][key];
        let resets = l["resets_at"].as_i64();
        let pct = if resets.is_some_and(|r| now >= r) { Some(0.0) } else { l["used_percentage"].as_f64() };
        json!({"used_pct": pct, "resets_at": resets})
    };
    if v["rate_limits"].is_null() {
        return Value::Null;
    }
    json!({"five_hour": one("five_hour"), "seven_day": one("seven_day"), "saved_at": v["saved_at"]})
}

fn saved() -> anyhow::Result<Value> {
    let s = std::fs::read_to_string(status_file())
        .context("no status saved yet (Claude Code hasn't run `theos statusline` since boot)")?;
    Ok(serde_json::from_str(&s)?)
}

pub fn limits() -> Out {
    let v = saved()?;
    let now = chrono::Utc::now().timestamp();
    // A figure saved before its reset time reads as 0 (as in the cockpit).
    let fmt = |l: &Value| json!({
        "used_pct": if l["resets_at"].as_i64().is_some_and(|r| now >= r) { json!(0) } else { l["used_percentage"].clone() },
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
    /// Re-arm saved wake-ups after a reboot (run at login by a user service).
    Restore,
    /// Deliver a saved wake-up (what the timer runs).
    #[command(hide = true)]
    Fire { unit: String },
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
            let saved: Vec<Value> = saved_wakes().into_iter().map(|(_, w)| w).collect();
            Ok(json!({"timers": serde_json::from_str::<Value>(&out).unwrap_or(json!(out)), "saved": saved}))
        }
        WakeCmd::Restore => restore(chrono::Utc::now().timestamp()),
        WakeCmd::Fire { unit } => fire(&unit),
        WakeCmd::Cancel { unit } => {
            if !unit.starts_with("theos-wake-") {
                bail!("not a theos wake-up: {unit}");
            }
            let unit = unit.trim_end_matches(".timer").trim_end_matches(".service");
            let stopped = run_cmd("systemctl", &["--user", "stop", &format!("{unit}.timer")]).is_ok();
            let removed = std::fs::remove_file(crate::paths::wakes_dir().join(format!("{unit}.json"))).is_ok();
            if !stopped && !removed {
                bail!("no such wake-up: {unit}");
            }
            Ok(json!({"ok": true, "cancelled": unit}))
        }
    }
}

fn schedule(when: &str, message: &str) -> Out {
    let message = message.trim();
    if message.is_empty() {
        bail!("say what to wake up for");
    }
    // Resolve to one absolute instant now, so the saved wake-up means the
    // same thing after a reboot ("03:07" alone would mean the next 03:07).
    let cal = run_cmd("systemd-analyze", &["calendar", when]).context("systemd doesn't understand that time")?;
    let at = next_elapse_utc(&cal).context("couldn't read the next elapse from systemd-analyze")?;
    let unit = format!("theos-wake-{}", chrono::Utc::now().timestamp_millis());
    let w = json!({"unit": unit, "at": at, "when": when, "message": message});
    let dir = crate::paths::wakes_dir();
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(format!("{unit}.json")), serde_json::to_vec_pretty(&w)?)?;
    arm(&unit, at)?;
    emit(Event::new("act.wake").title("wake-up set").text(format!("{when}: {message}")));
    Ok(json!({"ok": true, "unit": unit, "when": when, "at": hhmm(at)}))
}

/// `(in UTC): Wed 2026-12-02 16:12:00 UTC` from `systemd-analyze calendar`.
fn next_elapse_utc(out: &str) -> Option<i64> {
    let line = out.lines().find_map(|l| l.trim().strip_prefix("(in UTC):"))?;
    let mut parts = line.split_whitespace();
    let (_dow, date, time) = (parts.next()?, parts.next()?, parts.next()?);
    let t = chrono::NaiveDateTime::parse_from_str(&format!("{date} {time}"), "%Y-%m-%d %H:%M:%S").ok()?;
    Some(t.and_utc().timestamp())
}

fn arm(unit: &str, at: i64) -> anyhow::Result<()> {
    let utc = chrono::DateTime::from_timestamp(at, 0).context("bad time")?.format("%Y-%m-%d %H:%M:%S UTC");
    run_cmd("systemd-run", &["--user", "--collect", &format!("--unit={unit}"), &format!("--on-calendar={utc}"),
        "--description=TheOS: wake Claude", "/run/current-system/sw/bin/theos", "wake", "fire", unit])?;
    Ok(())
}

fn saved_wakes() -> Vec<(PathBuf, Value)> {
    let mut v: Vec<(PathBuf, Value)> = std::fs::read_dir(crate::paths::wakes_dir()).into_iter().flatten().flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| Some((p.clone(), serde_json::from_slice(&std::fs::read(&p).ok()?).ok()?)))
        .collect();
    v.sort_by_key(|(_, w)| w["at"].as_i64());
    v
}

/// What restore does with one saved wake-up.
#[derive(Debug, PartialEq)]
enum Plan { Skip, Arm(i64), Late(i64) }

/// Already armed: leave it. Still ahead: re-arm as saved. Missed while the
/// machine was off: deliver 3 minutes from now, giving Claude time to start.
fn plan(at: i64, armed: bool, now: i64) -> Plan {
    if armed { Plan::Skip } else if at > now { Plan::Arm(at) } else { Plan::Late(now + 180) }
}

fn restore(now: i64) -> Out {
    let mut done = vec![];
    for (path, mut w) in saved_wakes() {
        let (Some(unit), Some(at)) = (w["unit"].as_str().map(str::to_owned), w["at"].as_i64()) else { continue };
        let armed = run_cmd("systemctl", &["--user", "is-active", "--quiet", &format!("{unit}.timer")]).is_ok();
        match plan(at, armed, now) {
            Plan::Skip => continue,
            Plan::Arm(t) => arm(&unit, t)?,
            Plan::Late(t) => {
                if !w["late"].as_bool().unwrap_or(false) {
                    w["message"] = json!(format!("(Late: this wake-up was due at {} while the machine was off.) {}",
                        hhmm(at), w["message"].as_str().unwrap_or("")));
                    w["late"] = json!(true);
                }
                w["at"] = json!(t);
                std::fs::write(&path, serde_json::to_vec_pretty(&w)?)?;
                arm(&unit, t)?;
            }
        }
        done.push(json!({"unit": unit, "at": hhmm(w["at"].as_i64().unwrap_or(at))}));
    }
    Ok(json!({"ok": true, "rearmed": done}))
}

/// The timer's job. The saved file is removed only once the message is
/// delivered; if no Claude is running to receive it, it stays and the next
/// login's restore delivers it late.
fn fire(unit: &str) -> Out {
    let path = crate::paths::wakes_dir().join(format!("{unit}.json"));
    let w: Value = serde_json::from_slice(&std::fs::read(&path).with_context(|| format!("no saved wake-up {unit}"))?)?;
    let msg = w["message"].as_str().context("saved wake-up has no message")?;
    super::bus::tell(msg)?;
    std::fs::remove_file(&path).ok();
    Ok(json!({"ok": true, "fired": unit}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_next_elapse_in_utc() {
        let out = "  Original form: 11:12\nNormalized form: *-*-* 11:12:00\n    Next elapse: Wed 2026-12-02 11:12:00 EST\n       (in UTC): Wed 2026-12-02 16:12:00 UTC\n       From now: 1h 55min left\n";
        assert_eq!(next_elapse_utc(out), Some(1796227920));
        assert_eq!(next_elapse_utc("garbage"), None);
    }

    #[test]
    fn warns_once_per_threshold_per_window() {
        let st = |p: f64, r: i64| json!({"rate_limits": {"five_hour": {"used_percentage": p, "resets_at": r}}});
        assert!(crossed(&st(70.0, 1), &st(79.0, 1)).is_none());
        assert!(crossed(&st(79.0, 1), &st(81.0, 1)).unwrap().contains("5-hour limit at 81%"));
        assert!(crossed(&st(81.0, 1), &st(85.0, 1)).is_none());
        assert!(crossed(&st(90.0, 1), &st(96.0, 1)).unwrap().contains("Stop starting"));
        // Jumped past both at once: the stronger warning.
        assert!(crossed(&st(10.0, 1), &st(97.0, 1)).unwrap().contains("Stop starting"));
        // New window: the old 90% doesn't count.
        assert!(crossed(&st(90.0, 1), &st(82.0, 2)).is_some());
        assert!(crossed(&Value::Null, &st(50.0, 2)).is_none());
        let wk = json!({"rate_limits": {"seven_day": {"used_percentage": 80.0, "resets_at": 5}}});
        assert!(crossed(&Value::Null, &wk).unwrap().contains("weekly"));
    }

    #[test]
    fn keeps_last_known_limits() {
        let prev = json!({"rate_limits": {"five_hour": {"used_percentage": 40, "resets_at": 1}, "seven_day": {"used_percentage": 20}}});
        let mut v = json!({"rate_limits": {"seven_day": {"used_percentage": 21}}});
        keep_missing_limits(&prev, &mut v);
        assert_eq!(v["rate_limits"]["five_hour"]["used_percentage"], 40);
        assert_eq!(v["rate_limits"]["seven_day"]["used_percentage"], 21);
        let mut bare = json!({"model": {}});
        keep_missing_limits(&prev, &mut bare);
        assert_eq!(bare["rate_limits"]["seven_day"]["used_percentage"], 20);
    }

    #[test]
    fn restore_plans() {
        assert_eq!(plan(100, true, 50), Plan::Skip);
        assert_eq!(plan(100, false, 50), Plan::Arm(100));
        assert_eq!(plan(100, false, 200), Plan::Late(380));
        assert_eq!(plan(100, true, 200), Plan::Skip);
    }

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
    fn usage_snapshot_reads_newest_and_zeroes_after_reset() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("1000")).unwrap();
        std::fs::write(d.path().join("1000/theos-claude-status.json"), json!({
            "rate_limits": {"five_hour": {"used_percentage": 32, "resets_at": 2000},
                            "seven_day": {"used_percentage": 21, "resets_at": 9000}}, "saved_at": 1500}).to_string()).unwrap();
        let before = usage_snapshot(d.path(), 1900);
        assert_eq!(before["five_hour"]["used_pct"], 32.0);
        let after = usage_snapshot(d.path(), 2001);
        assert_eq!(after["five_hour"]["used_pct"], 0.0);
        assert_eq!(after["seven_day"]["used_pct"], 21.0);
        assert!(usage_snapshot(&d.path().join("nope"), 0).is_null());
    }

    #[test]
    fn status_line_survives_missing_fields() {
        assert_eq!(status_line(&Value::Null), "Claude");
    }
}
