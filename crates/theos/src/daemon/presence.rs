//! The presence flag: a human says "I'm here" (cockpit button) or "I'm away".
//!
//! Claude reads it (`theos presence`) to tell attended sessions from
//! autonomous ones. Only a human sets it: the cockpit button is the only
//! writer, and the CLI is read-only, so Claude can never mark itself watched.
//!
//! A forgotten "here" must not keep the flag up for days, so it lapses to
//! away after `LAPSE_MS` without any physical keyboard or mouse input. Lapsing
//! only ever errs toward "away" (Claude acting as if unwatched, the stricter
//! mode); input never sets the flag, because presence is never guessed from
//! the mouse (it picks up vibration).

use super::humaninput::now_ms;
use super::Hub;
use crate::event::Event;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// "Here" lapses after this long with no physical input.
pub const LAPSE_MS: u64 = 2 * 60 * 60 * 1000;

impl Hub {
    /// Set by a human. `by` names where it came from (e.g. "cockpit").
    pub fn set_presence(&self, here: bool, by: &str) {
        let was = self.present_since_ms.swap(if here { now_ms() } else { 0 }, Ordering::Relaxed) != 0;
        if here {
            self.emit(Event::new("human.present").title("A human is here").text(format!("Marked present ({by})")));
        } else if was {
            self.emit(Event::new("human.away").title("A human stepped away").text(format!("Marked away ({by})")));
        }
    }

    /// `{"present": bool, "since_ms", "idle_ms", "lapses_in_ms"}`.
    pub fn presence(&self) -> Value {
        let since = self.present_since_ms.load(Ordering::Relaxed);
        let last = self.last_human_ms.load(Ordering::Relaxed);
        let now = now_ms();
        let idle = if last == 0 { None } else { Some(now.saturating_sub(last)) };
        if since == 0 {
            return json!({"present": false, "idle_ms": idle});
        }
        // Lapse is counted from the later of "marked here" and the last input.
        let active = since.max(last);
        json!({
            "present": true,
            "since_ms": since,
            "idle_ms": idle,
            "lapses_in_ms": (active + LAPSE_MS).saturating_sub(now),
        })
    }

    /// Drop a stale "here" (see module docs). Returns true if it lapsed.
    pub fn lapse_presence(&self, now: u64) -> bool {
        let since = self.present_since_ms.load(Ordering::Relaxed);
        if since == 0 {
            return false;
        }
        let active = since.max(self.last_human_ms.load(Ordering::Relaxed));
        if now.saturating_sub(active) < LAPSE_MS {
            return false;
        }
        if self.present_since_ms.compare_exchange(since, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            self.emit(Event::new("human.away").title("Presence lapsed").text("No keyboard or mouse input for 2 hours: marked away"));
            return true;
        }
        false
    }
}

pub async fn run(hub: Arc<Hub>) {
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    loop {
        tick.tick().await;
        hub.lapse_presence(now_ms());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn here_away_and_lapse() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().to_path_buf());
        assert_eq!(hub.presence()["present"], false);
        hub.set_presence(true, "test");
        assert_eq!(hub.presence()["present"], true);
        assert_eq!(hub.history(1, &[]).last().unwrap().kind, "human.present");
        // Not stale yet.
        assert!(!hub.lapse_presence(now_ms() + 1000));
        // Recent input keeps it up past the original mark.
        let since = hub.present_since_ms.load(Ordering::Relaxed);
        hub.last_human_ms.store(since + LAPSE_MS, Ordering::Relaxed);
        assert!(!hub.lapse_presence(since + LAPSE_MS + 1000));
        // Long idle: lapses once, then stays away.
        assert!(hub.lapse_presence(since + 2 * LAPSE_MS + 1));
        assert_eq!(hub.presence()["present"], false);
        assert!(!hub.lapse_presence(since + 3 * LAPSE_MS));
        assert_eq!(hub.history(1, &[]).last().unwrap().kind, "human.away");
        // Away when already away: no event.
        let n = hub.history(100, &[]).len();
        hub.set_presence(false, "test");
        assert_eq!(hub.history(100, &[]).len(), n);
    }
}
