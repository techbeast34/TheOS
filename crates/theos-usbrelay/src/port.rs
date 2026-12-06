//! Find the device currently plugged into a USB port by reading sysfs.
//!
//! The port is a sysfs device name such as `1-2`. Whatever sits there now is
//! "the device", even if its PID changed (keyboard firmware bootloader).

use crate::hid::{parse_report_descriptor, KbdLayout};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

pub const SYSFS: &str = "/sys";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDev {
    pub busnum: u32,
    pub devnum: u32,
    pub vid: u16,
    pub pid: u16,
    /// Raw HID report descriptors, keyed by the interface's interrupt-IN endpoint address.
    pub hid_descs: HashMap<u8, Vec<u8>>,
}

impl UsbDev {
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

/// The interface's interrupt-IN endpoint address (bit 7 set), if any.
fn interrupt_in_ep(iface: &Path) -> Option<u8> {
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
                return Some(addr);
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
    let mut hid_descs = HashMap::new();
    for i in interfaces(sysfs_root, port) {
        let ip = devices(sysfs_root).join(&i);
        if let (Some(ep), Some(d)) = (interrupt_in_ep(&ip), report_descriptor(&ip)) {
            hid_descs.insert(ep, d);
        }
    }
    Some(UsbDev { busnum, devnum, vid, pid, hid_descs })
}

/// Ask the kernel to (re)probe every interface of the port, so the HID driver
/// rebinds after usbredirect let go. Best-effort per interface; the first error is returned.
pub fn release(sysfs_root: &Path, port: &str) -> io::Result<()> {
    let probe = sysfs_root.join("bus/usb/drivers_probe");
    let mut first = None;
    for i in interfaces(sysfs_root, port) {
        if let Err(e) = std::fs::write(&probe, &i) {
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
        put(&i0.join("ep_81/type"), "Interrupt\n");
        put(&i0.join("ep_81/bEndpointAddress"), "81\n");
        put(&i0.join("ep_01/type"), "Interrupt\n");
        put(&i0.join("ep_01/bEndpointAddress"), "01\n");
        if !desc.is_empty() {
            put(&i0.join("0003:1038:1234.0001/report_descriptor"), desc);
        }
        let i1 = root.join("bus/usb/devices/1-2:1.1");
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
        let l = d.layouts();
        assert_eq!(l[&0x81].len(), 1);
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
        put(&t.path().join("bus/usb/drivers_probe"), "");
        release(t.path(), "1-2").unwrap();
        // The fake is a regular file: the last write wins, and only 1-2's own interfaces are written.
        let got = fs::read_to_string(t.path().join("bus/usb/drivers_probe")).unwrap();
        assert_eq!(got, "1-2:1.1");
        assert_eq!(interfaces(t.path(), "1-2"), vec!["1-2:1.0", "1-2:1.1"]);
    }
}
