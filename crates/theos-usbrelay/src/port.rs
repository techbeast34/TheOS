//! Find the device currently plugged into a USB port by reading sysfs.
//!
//! The port is a sysfs device name such as `1-2`. Whatever sits there now is
//! "the device", even if its PID changed (keyboard firmware bootloader).

use crate::hid::{parse_mouse_layouts, parse_report_descriptor, KbdLayout, MouseLayout};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const SYSFS: &str = "/sys";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDev {
    pub busnum: u32,
    pub devnum: u32,
    pub vid: u16,
    pub pid: u16,
    /// Raw HID report descriptors, keyed by the interface's interrupt-IN endpoint address.
    pub hid_descs: HashMap<u8, Vec<u8>>,
    /// Interrupt-IN endpoints of every HID interface (descriptor readable or not).
    pub hid_eps: Vec<u8>,
    /// Interrupt-IN endpoints of boot-keyboard interfaces (class 03, protocol 01).
    pub kbd_eps: Vec<u8>,
    /// Polling interval of each HID interrupt-IN endpoint (sysfs `interval`, e.g. 125us, 1ms).
    pub intervals: HashMap<u8, Duration>,
}

impl UsbDev {
    /// Parsed mouse layouts per endpoint (endpoints without relative X/Y are left out).
    pub fn mouse_layouts(&self) -> HashMap<u8, Vec<MouseLayout>> {
        self.hid_descs
            .iter()
            .map(|(ep, d)| (*ep, parse_mouse_layouts(d)))
            .filter(|(_, l)| !l.is_empty())
            .collect()
    }

    /// Parsed keyboard layouts per endpoint (endpoints without keyboard fields are left out).
    pub fn layouts(&self) -> HashMap<u8, Vec<KbdLayout>> {
        self.hid_descs
            .iter()
            .map(|(ep, d)| (*ep, parse_report_descriptor(d)))
            .filter(|(_, l)| !l.is_empty())
            .collect()
    }
}

fn devices(root: &Path) -> PathBuf {
    root.join("bus/usb/devices")
}

fn read_trim(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

/// Interface directory names of `port` (e.g. `1-2:1.0`), sorted.
pub fn interfaces(root: &Path, port: &str) -> Vec<String> {
    let prefix = format!("{port}:");
    let mut v: Vec<String> = std::fs::read_dir(devices(root))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(&prefix))
        .collect();
    v.sort();
    v
}

/// sysfs `interval` text ("125us", "8ms") as a duration.
fn parse_interval(s: &str) -> Option<Duration> {
    let s = s.trim();
    if let Some(n) = s.strip_suffix("us") {
        return n.trim().parse().ok().map(Duration::from_micros);
    }
    s.strip_suffix("ms")?.trim().parse().ok().map(Duration::from_millis)
}

/// The interface's interrupt-IN endpoint address (bit 7 set) and its polling interval, if any.
fn interrupt_in_ep(iface: &Path) -> Option<(u8, Option<Duration>)> {
    for e in std::fs::read_dir(iface).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with("ep_") {
            continue;
        }
        let p = e.path();
        let ty = read_trim(&p.join("type"));
        let addr = read_trim(&p.join("bEndpointAddress")).and_then(|a| u8::from_str_radix(&a, 16).ok());
        if let (Some(ty), Some(addr)) = (ty, addr) {
            if ty == "Interrupt" && addr & 0x80 != 0 {
                return Some((addr, read_trim(&p.join("interval")).and_then(|i| parse_interval(&i))));
            }
        }
    }
    None
}

/// First `report_descriptor` file under the interface's HID child device.
fn report_descriptor(iface: &Path) -> Option<Vec<u8>> {
    for e in std::fs::read_dir(iface).ok()?.flatten() {
        let f = e.path().join("report_descriptor");
        if let Ok(d) = std::fs::read(&f) {
            return Some(d);
        }
    }
    None
}

pub fn resolve(sysfs_root: &Path, port: &str) -> Option<UsbDev> {
    let dir = devices(sysfs_root).join(port);
    let num = |f: &str| read_trim(&dir.join(f))?.parse::<u32>().ok();
    let hex = |f: &str| u16::from_str_radix(&read_trim(&dir.join(f))?, 16).ok();
    let (busnum, devnum, vid, pid) = (num("busnum")?, num("devnum")?, hex("idVendor")?, hex("idProduct")?);
    let (mut hid_descs, mut hid_eps, mut kbd_eps, mut intervals) = (HashMap::new(), Vec::new(), Vec::new(), HashMap::new());
    for i in interfaces(sysfs_root, port) {
        let ip = devices(sysfs_root).join(&i);
        let Some((ep, interval)) = interrupt_in_ep(&ip) else { continue };
        let class = read_trim(&ip.join("bInterfaceClass"));
        let proto = read_trim(&ip.join("bInterfaceProtocol"));
        let desc = report_descriptor(&ip);
        if class.as_deref() == Some("03") || desc.is_some() {
            hid_eps.push(ep);
            if let Some(i) = interval {
                intervals.insert(ep, i);
            }
            if class.as_deref() == Some("03") && proto.as_deref() == Some("01") {
                kbd_eps.push(ep);
            }
        }
        if let Some(d) = desc {
            hid_descs.insert(ep, d);
        }
    }
    Some(UsbDev { busnum, devnum, vid, pid, hid_descs, hid_eps, kbd_eps, intervals })
}

/// Ask the kernel to (re)probe every interface of the port, so the HID driver
/// rebinds after usbredirect let go. Best-effort per interface; the first error is returned.
pub fn release(sysfs_root: &Path, port: &str) -> io::Result<()> {
    let probe = sysfs_root.join("bus/usb/drivers_probe");
    release_with(sysfs_root, port, |i| std::fs::write(&probe, i))
}

/// `release` with an injectable writer (one call per interface name).
pub fn release_with(sysfs_root: &Path, port: &str, mut write: impl FnMut(&str) -> io::Result<()>) -> io::Result<()> {
    let mut first = None;
    for i in interfaces(sysfs_root, port) {
        if let Err(e) = write(&i) {
            first.get_or_insert(e);
        }
    }
    first.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn put(p: &Path, s: impl AsRef<[u8]>) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    /// Fake device on port 1-2 with a keyboard interface (:1.0, ep 81) and a
    /// non-HID-keyboard interface (:1.1, interrupt ep 82 but no descriptor).
    fn tree(root: &Path, bus: u32, dev: u32, vid: &str, pid: &str, desc: &[u8]) {
        let d = root.join("bus/usb/devices/1-2");
        put(&d.join("busnum"), format!("{bus}\n"));
        put(&d.join("devnum"), format!("{dev}\n"));
        put(&d.join("idVendor"), format!("{vid}\n"));
        put(&d.join("idProduct"), format!("{pid}\n"));
        let i0 = root.join("bus/usb/devices/1-2:1.0");
        put(&i0.join("bInterfaceClass"), "03\n");
        put(&i0.join("bInterfaceProtocol"), "01\n");
        put(&i0.join("ep_81/type"), "Interrupt\n");
        put(&i0.join("ep_81/bEndpointAddress"), "81\n");
        put(&i0.join("ep_01/type"), "Interrupt\n");
        put(&i0.join("ep_01/bEndpointAddress"), "01\n");
        if !desc.is_empty() {
            put(&i0.join("0003:1038:1234.0001/report_descriptor"), desc);
        }
        let i1 = root.join("bus/usb/devices/1-2:1.1");
        put(&i1.join("bInterfaceClass"), "03\n");
        put(&i1.join("bInterfaceProtocol"), "00\n");
        put(&i1.join("ep_82/type"), "Interrupt\n");
        put(&i1.join("ep_82/bEndpointAddress"), "82\n");
        // a sibling port that must not match "1-2"
        put(&root.join("bus/usb/devices/1-2.1:1.0/ep_81/type"), "Interrupt\n");
    }

    // Boot keyboard descriptor.
    const BOOT: &[u8] = &[
        0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01,
        0x95, 0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x06, 0x75, 0x08, 0x15, 0x00, 0x25, 0xFF,
        0x05, 0x07, 0x19, 0x00, 0x29, 0xFF, 0x81, 0x00, 0xC0,
    ];

    #[test]
    fn resolve_reads_busdev_and_hid() {
        let t = tempfile::tempdir().unwrap();
        tree(t.path(), 1, 7, "1038", "1612", BOOT);
        let d = resolve(t.path(), "1-2").unwrap();
        assert_eq!((d.busnum, d.devnum, d.vid, d.pid), (1, 7, 0x1038, 0x1612));
        assert_eq!(d.hid_descs.len(), 1);
        assert_eq!(d.hid_descs[&0x81], BOOT);
        assert_eq!((d.hid_eps.clone(), d.kbd_eps.clone()), (vec![0x81, 0x82], vec![0x81]));
        let l = d.layouts();
        assert_eq!(l[&0x81].len(), 1);
    }

    #[test]
    fn interval_parsed_from_sysfs_text() {
        assert_eq!(parse_interval("125us\n"), Some(Duration::from_micros(125)));
        assert_eq!(parse_interval("8ms"), Some(Duration::from_millis(8)));
        assert_eq!(parse_interval("fast"), None);
        let t = tempfile::tempdir().unwrap();
        tree(t.path(), 1, 7, "1038", "1612", BOOT);
        put(&t.path().join("bus/usb/devices/1-2:1.0/ep_81/interval"), "125us\n");
        let d = resolve(t.path(), "1-2").unwrap();
        assert_eq!(d.intervals[&0x81], Duration::from_micros(125));
    }

    #[test]
    fn resolve_follows_new_pid_on_same_port() {
        let t = tempfile::tempdir().unwrap();
        tree(t.path(), 1, 7, "1038", "1612", BOOT);
        assert_eq!(resolve(t.path(), "1-2").unwrap().pid, 0x1612);
        fs::remove_dir_all(t.path().join("bus/usb/devices")).unwrap();
        tree(t.path(), 1, 9, "1038", "0baa", &[]); // bootloader: no HID descriptor
        let d = resolve(t.path(), "1-2").unwrap();
        assert_eq!((d.devnum, d.pid), (9, 0x0baa));
        assert!(d.hid_descs.is_empty());
        assert!(d.layouts().is_empty());
    }

    #[test]
    fn resolve_missing_port_is_none() {
        let t = tempfile::tempdir().unwrap();
        assert!(resolve(t.path(), "1-2").is_none());
    }

    #[test]
    fn release_probes_each_interface_of_the_port() {
        let t = tempfile::tempdir().unwrap();
        tree(t.path(), 1, 7, "1038", "1612", BOOT);
        let mut got = Vec::new();
        release_with(t.path(), "1-2", |i| {
            got.push(i.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(got, vec!["1-2:1.0", "1-2:1.1"]);
        // the real writer targets bus/usb/drivers_probe
        put(&t.path().join("bus/usb/drivers_probe"), "");
        release(t.path(), "1-2").unwrap();
        assert_eq!(fs::read_to_string(t.path().join("bus/usb/drivers_probe")).unwrap(), "1-2:1.1");
    }

    #[test]
    fn keyboard_interface_without_descriptor_is_listed_not_hid_desc() {
        let t = tempfile::tempdir().unwrap();
        tree(t.path(), 1, 7, "1038", "1612", &[]);
        let d = resolve(t.path(), "1-2").unwrap();
        assert!(d.hid_descs.is_empty());
        assert_eq!(d.kbd_eps, vec![0x81]);
    }
}
