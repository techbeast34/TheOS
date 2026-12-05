//! `theos night`: the humans are going to bed. Keyboard lights off, then
//! monitors off. Any mouse move or key press wakes the monitors (Hyprland
//! `misc:*_enables_dpms`); keyboard lights stay off. The owner asked for
//! that, and Direct-mode RGB has no "previous colors" to restore anyway.
//!
//! Triggered by the cockpit's Night button (via the `human.night` event,
//! which `theos session` executes, since it runs inside Hyprland's
//! environment), by Super+N, or by running `theos night` directly.

use super::desktop::dispatch;
use super::Out;
use crate::client::emit;
use crate::event::Event;
use serde_json::json;
use std::process::{Command, Stdio};
use std::time::Duration;

/// Keyboards and other OpenRGB devices to blank, by OpenRGB device name.
const RGB_DEVICES: &[&str] = &["SteelSeries Apex Pro"];

pub fn run(grace_secs: u64) -> Out {
    // OpenRGB takes a few seconds to scan; don't make the screens wait on it.
    let mut rgb = vec![];
    for d in RGB_DEVICES {
        let spawned = Command::new("openrgb")
            .args(["--noautoconnect", "-d", d, "-m", "Direct", "-c", "000000"])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn()
            .is_ok();
        rgb.push(json!({"device": d, "started": spawned}));
    }
    emit(Event::new("act.night").title("night mode")
        .text(format!("Keyboard lights off; monitors off in {grace_secs}s. Move the mouse or press a key to wake them.")));
    // Grace period: the click that triggered this would otherwise wake the
    // screens again the instant they go dark.
    std::thread::sleep(Duration::from_secs(grace_secs));
    dispatch(&["dpms", "off"])?;
    Ok(json!({"ok": true, "rgb": rgb, "dpms": "off"}))
}

/// Run inside `theos session`: execute night mode whenever a human presses
/// the cockpit button, and finish waking the outputs when a human comes back.
/// Reconnects if theosd restarts.
pub fn listen() {
    loop {
        if let Ok(mut bus) = crate::client::Bus::connect() {
            if bus.call(&json!({"op": "subscribe", "kinds": ["human.night", "human.input"], "telemetry": false}), None).is_ok() {
                while let Ok(Some(v)) = bus.recv() {
                    if v["kind"] == "human.night" {
                        if let Err(e) = run(3) {
                            emit(Event::new("sys.warn").title("night mode").text(format!("{e:#}")));
                        }
                    } else if v["kind"] == "human.input" {
                        wake_sleeping_outputs();
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// Hyprland's `*_enables_dpms` wakes the monitors a human is looking at, but
/// not mirror outputs (e.g. the HDMI feed to a capture card), which stayed
/// dark after night mode until something turned them on (2026-12-04). When a
/// human is back (`human.input`, already debounced and vibration-filtered by
/// theosd), turn on any enabled output that is still off.
fn wake_sleeping_outputs() {
    let Ok(out) = Command::new("hyprctl").args(["monitors", "all", "-j"]).output() else { return };
    let Ok(mons) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else { return };
    let asleep: Vec<String> = sleeping_outputs(&mons);
    for name in &asleep {
        let _ = dispatch(&["dpms", "on", name]);
    }
    if !asleep.is_empty() {
        emit(Event::new("act.dpms").title("outputs woken").text(asleep.join(", ")));
    }
}

/// Enabled outputs whose DPMS is off.
fn sleeping_outputs(mons: &serde_json::Value) -> Vec<String> {
    mons.as_array().map(|a| a.iter()
        .filter(|m| m["disabled"] != json!(true) && m["dpmsStatus"] == json!(false))
        .filter_map(|m| m["name"].as_str().map(String::from))
        .collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_sleeping_mirror() {
        let m = json!([
            {"name": "DP-4", "disabled": false, "dpmsStatus": true},
            {"name": "HDMI-A-2", "disabled": false, "dpmsStatus": false, "mirrorOf": "1"},
            {"name": "DP-9", "disabled": true, "dpmsStatus": false},
        ]);
        assert_eq!(sleeping_outputs(&m), vec!["HDMI-A-2".to_string()]);
        assert!(sleeping_outputs(&json!([])).is_empty());
    }
}
