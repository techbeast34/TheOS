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
const EV_ABS: u16 = 3;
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

/// True if a raw input_event is a human action (movement, button, key), not a sync/misc report.
pub fn is_activity(ev: &[u8]) -> bool {
    if ev.len() < EVENT_SIZE {
        return false;
    }
    let ty = u16::from_ne_bytes([ev[16], ev[17]]);
    let value = i32::from_ne_bytes([ev[20], ev[21], ev[22], ev[23]]);
    match ty {
        EV_REL => value != 0,
        EV_KEY | EV_ABS => true,
        _ => false,
    }
}

fn device_name(event_path: &Path) -> Option<String> {
    let node = event_path.file_name()?.to_string_lossy().into_owned();
    std::fs::read_to_string(format!("/sys/class/input/{node}/device/name")).ok().map(|s| s.trim().to_string())
}

fn watch_device(hub: Arc<Hub>, path: PathBuf, name: String, live: Arc<Mutex<HashSet<PathBuf>>>) {
    if let Ok(mut f) = std::fs::File::open(&path) {
        let mut buf = [0u8; EVENT_SIZE * 64];
        while let Ok(n) = f.read(&mut buf) {
            if n == 0 {
                break;
            }
            if buf[..n].chunks(EVENT_SIZE).any(is_activity) {
                let now = now_ms();
                let before = hub.last_human_ms.swap(now, Ordering::Relaxed);
                if now.saturating_sub(before) >= ANNOUNCE_AFTER_IDLE_MS {
                    hub.emit(Event::new("human.input").title("Human input")
                        .text(format!("A human is using the {name}"))
                        .data(json!({"device": name})));
                }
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
    fn claude_and_virtual_devices_are_not_humans() {
        assert!(!is_physical("ydotoold virtual device"));
        assert!(!is_physical("Power Button"));
        assert!(!is_physical("Video Bus"));
        assert!(is_physical("Logitech G502 HERO Gaming Mouse"));
        assert!(is_physical("Keychron Keychron K2"));
    }

    #[test]
    fn movement_keys_and_clicks_count_sync_does_not() {
        assert!(is_activity(&ev(EV_REL, 0, 5)));
        assert!(!is_activity(&ev(EV_REL, 0, 0)));
        assert!(is_activity(&ev(EV_KEY, 272, 1)));
        assert!(is_activity(&ev(EV_ABS, 0, 100)));
        assert!(!is_activity(&ev(0, 0, 0))); // EV_SYN
        assert!(!is_activity(&ev(4, 4, 1))); // EV_MSC scan code
        assert!(!is_activity(&[0u8; 10]));
    }
}
