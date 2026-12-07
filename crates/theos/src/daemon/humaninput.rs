//! Human takeover: notice when a person touches the real mouse or keyboard.
//!
//! Claude drives the desktop through ydotool's virtual uinput device. If a
//! human grabs the mouse at the same time, the two fight over the pointer and
//! Claude keeps burning screenshots on a screen that is changing under it.
//! theosd (root) reads every *physical* input device under /dev/input and
//! remembers when a human last moved or pressed anything. `theos input` asks
//! for that before each action and stops if a human is driving.
//!
//! When a human starts using the machine after a quiet spell, a `human.input`
//! event goes on the bus so it shows in the journal and the cockpit.

use super::Hub;
use crate::event::Event;
use serde_json::json;
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Linux `struct input_event` on 64-bit: timeval (16 bytes), type, code, value.
const EVENT_SIZE: usize = 24;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
/// A new `human.input` event only after this much quiet, so the bus isn't flooded.
const ANNOUNCE_AFTER_IDLE_MS: u64 = 30_000;

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Devices that are not a person's hands: ydotool (Claude), other virtual devices,
/// and buttons/sensors that report on their own.
pub fn is_physical(name: &str) -> bool {
    let n = name.to_lowercase();
    !["ydotool", "virtual", "uinput", "power button", "sleep button", "lid switch", "video bus", "hdmi", "pc speaker", "accelerometer"]
        .iter()
        .any(|v| n.contains(v))
}

/// Pointer movement smaller than this (summed |dx|+|dy| within one read) is
/// treated as vibration or sensor noise, not a hand: a desk bump nudges a
/// high-DPI mouse by a count or two.
const MIN_MOVE: i32 = 6;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;

/// Movement is summed over this window, so a slow, deliberate hand still counts.
const MOVE_WINDOW_MS: u64 = 300;

/// Read one batch of raw input_events: (a key/button/scroll happened, net dx, net dy).
/// Sync/misc reports and analog drift (EV_ABS) are ignored.
pub fn scan(batch: &[u8]) -> (bool, i32, i32) {
    let (mut dx, mut dy) = (0i32, 0i32);
    for ev in batch.chunks_exact(EVENT_SIZE) {
        let ty = u16::from_ne_bytes([ev[16], ev[17]]);
        let code = u16::from_ne_bytes([ev[18], ev[19]]);
        let value = i32::from_ne_bytes([ev[20], ev[21], ev[22], ev[23]]);
        match ty {
            // Key/button events; value 2 is autorepeat, still a held key.
            EV_KEY => return (true, dx, dy),
            EV_REL if code == REL_X => dx = dx.saturating_add(value),
            EV_REL if code == REL_Y => dy = dy.saturating_add(value),
            // Wheels (REL_WHEEL, REL_HWHEEL and their hi-res forms).
            EV_REL if value != 0 => return (true, dx, dy),
            _ => {}
        }
    }
    (false, dx, dy)
}

/// Net displacement: back-and-forth vibration cancels out, a hand doesn't.
fn displacement(dx: i32, dy: i32) -> i32 {
    dx.saturating_abs().saturating_add(dy.saturating_abs())
}

/// One batch on its own: a key, click or scroll, or at least MIN_MOVE of movement.
pub fn is_activity(batch: &[u8]) -> bool {
    let (pressed, dx, dy) = scan(batch);
    pressed || displacement(dx, dy) >= MIN_MOVE
}

/// A human touched `source` (an evdev device name, or e.g. "usbrelay:kbd"):
/// remember when, and announce it on the bus after a quiet spell.
pub fn note_human(hub: &Hub, source: &str) {
    let now = now_ms();
    if source.starts_with("usbrelay:") {
        hub.last_relay_human_ms.store(now, Ordering::Relaxed);
    }
    let before = hub.last_human_ms.swap(now, Ordering::Relaxed);
    if now.saturating_sub(before) >= ANNOUNCE_AFTER_IDLE_MS {
        hub.emit(Event::new("human.input").title("Human input")
            .text(format!("A human is using the {source}"))
            .data(json!({"device": source})));
    }
}

fn device_name(event_path: &Path) -> Option<String> {
    let node = event_path.file_name()?.to_string_lossy().into_owned();
    std::fs::read_to_string(format!("/sys/class/input/{node}/device/name")).ok().map(|s| s.trim().to_string())
}

fn watch_device(hub: Arc<Hub>, path: PathBuf, name: String, live: Arc<Mutex<HashSet<PathBuf>>>) {
    if let Ok(mut f) = std::fs::File::open(&path) {
        let mut buf = [0u8; EVENT_SIZE * 64];
        let (mut window_start, mut wx, mut wy) = (0u64, 0i32, 0i32);
        while let Ok(n) = f.read(&mut buf) {
            if n == 0 {
                break;
            }
            let (pressed, dx, dy) = scan(&buf[..n]);
            let t = now_ms();
            if t.saturating_sub(window_start) > MOVE_WINDOW_MS {
                (window_start, wx, wy) = (t, 0, 0);
            }
            (wx, wy) = (wx.saturating_add(dx), wy.saturating_add(dy));
            if pressed || displacement(wx, wy) >= MIN_MOVE {
                note_human(&hub, &name);
            }
        }
    }
    // Unplugged (or unreadable): forget it so a replug is picked up again.
    live.lock().unwrap().remove(&path);
}

/// Scan /dev/input every few seconds and watch each new physical device on its own thread.
pub async fn run(hub: Arc<Hub>) {
    let live: Arc<Mutex<HashSet<PathBuf>>> = Arc::new(Mutex::new(HashSet::new()));
    loop {
        for e in std::fs::read_dir("/dev/input").into_iter().flatten().flatten() {
            let p = e.path();
            if !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("event")) {
                continue;
            }
            let Some(name) = device_name(&p) else { continue };
            if !is_physical(&name) || !live.lock().unwrap().insert(p.clone()) {
                continue;
            }
            let (h, l) = (hub.clone(), live.clone());
            std::thread::Builder::new().name(format!("humaninput-{}", p.display())).spawn(move || watch_device(h, p, name, l)).ok();
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(ty: u16, code: u16, value: i32) -> Vec<u8> {
        let mut v = vec![0u8; 16];
        v.extend(ty.to_ne_bytes());
        v.extend(code.to_ne_bytes());
        v.extend(value.to_ne_bytes());
        v
    }

    #[test]
    fn note_human_sets_last_and_debounces_event() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().to_path_buf());
        assert_eq!(hub.last_human_ms.load(Ordering::Relaxed), 0);
        note_human(&hub, "usbrelay:kbd");
        assert!(hub.last_human_ms.load(Ordering::Relaxed) > 0);
        note_human(&hub, "usbrelay:kbd");
        assert_eq!(hub.history(10, &["human.input".into()]).len(), 1);
    }

    #[test]
    fn claude_and_virtual_devices_are_not_humans() {
        assert!(!is_physical("ydotoold virtual device"));
        assert!(!is_physical("Power Button"));
        assert!(!is_physical("Video Bus"));
        assert!(is_physical("Logitech G502 HERO Gaming Mouse"));
        assert!(is_physical("Keychron Keychron K2"));
    }

    #[test]
    fn keys_clicks_scroll_and_real_movement_count() {
        assert!(is_activity(&ev(EV_KEY, 272, 1)));
        assert!(is_activity(&ev(EV_KEY, 30, 0)));
        assert!(is_activity(&ev(EV_REL, 8, -1))); // wheel
        assert!(is_activity(&[ev(EV_REL, REL_X, 4), ev(EV_REL, REL_Y, -3), ev(0, 0, 0)].concat()));
        assert!(is_activity(&ev(EV_REL, REL_X, 40)));
    }

    #[test]
    fn jitter_drift_and_reports_do_not() {
        assert!(!is_activity(&[ev(EV_REL, REL_X, 1), ev(EV_REL, REL_Y, -1), ev(0, 0, 0)].concat()));
        // A vibration: big back-and-forth wobble that goes nowhere.
        assert!(!is_activity(&[ev(EV_REL, REL_X, 4), ev(EV_REL, REL_X, -4), ev(EV_REL, REL_Y, 3), ev(EV_REL, REL_Y, -2)].concat()));
        assert!(!is_activity(&ev(EV_REL, REL_X, 0)));
        assert!(!is_activity(&ev(3, 0, 100))); // EV_ABS: analog stick drift
        assert!(!is_activity(&ev(0, 0, 0))); // EV_SYN
        assert!(!is_activity(&ev(4, 4, 1))); // EV_MSC scan code
        assert!(!is_activity(&[0u8; 10]));
    }
}
