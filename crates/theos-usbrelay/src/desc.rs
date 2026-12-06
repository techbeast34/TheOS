//! Report-descriptor bookkeeping: an in-memory cache merged per endpoint, backed
//! by files under a state dir, so a keyboard interface is never handed to the VM
//! without a descriptor (which would stop the pause chord being filtered).

use crate::port::UsbDev;
use std::collections::HashMap;
use std::path::PathBuf;

pub struct DescStore {
    cache: HashMap<(u16, u16), HashMap<u8, Vec<u8>>>,
    dir: PathBuf,
}

impl DescStore {
    pub fn new(dir: PathBuf) -> DescStore {
        DescStore { cache: HashMap::new(), dir }
    }

    fn file(&self, vid: u16, pid: u16, ep: u8) -> PathBuf {
        self.dir.join(format!("{vid:04x}-{pid:04x}")).join(format!("{ep:02x}.bin"))
    }

    fn persist(&self, vid: u16, pid: u16, ep: u8, d: &[u8]) {
        let f = self.file(vid, pid, ep);
        let r = f.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(&f, d));
        if let Err(e) = r {
            eprintln!("theos-usbrelay: cannot persist {}: {e}", f.display());
        }
    }

    /// Merge what sysfs gave (fresh wins per endpoint, persisted) with the cache
    /// and persisted files for the HID endpoints sysfs could not read. Returns the
    /// HID endpoints (every class-03 interface, not just boot keyboards: an NKRO
    /// keyboard collection can live on a protocol-0 interface) that still have no
    /// descriptor (empty = ready).
    pub fn complete(&mut self, dev: &mut UsbDev) -> Vec<u8> {
        let key = (dev.vid, dev.pid);
        let mut persist = Vec::new();
        let ent = self.cache.entry(key).or_default();
        for (ep, d) in &dev.hid_descs {
            if ent.get(ep) != Some(d) {
                ent.insert(*ep, d.clone());
                persist.push((*ep, d.clone()));
            }
        }
        for (ep, d) in persist {
            self.persist(key.0, key.1, ep, &d);
        }
        for ep in dev.hid_eps.clone() {
            if dev.hid_descs.contains_key(&ep) {
                continue;
            }
            if !self.cache.get(&key).is_some_and(|m| m.contains_key(&ep)) {
                if let Ok(d) = std::fs::read(self.file(key.0, key.1, ep)) {
                    self.cache.entry(key).or_default().insert(ep, d);
                }
            }
            if let Some(d) = self.cache.get(&key).and_then(|m| m.get(&ep)) {
                dev.hid_descs.insert(ep, d.clone());
            }
        }
        dev.hid_eps.iter().filter(|e| !dev.hid_descs.contains_key(e)).copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(descs: &[(u8, &[u8])], hid: &[u8], kbd: &[u8]) -> UsbDev {
        UsbDev {
            busnum: 1,
            devnum: 2,
            vid: 0x1038,
            pid: 0x1612,
            hid_descs: descs.iter().map(|(e, d)| (*e, d.to_vec())).collect(),
            hid_eps: hid.to_vec(),
            kbd_eps: kbd.to_vec(),
            intervals: HashMap::new(),
        }
    }

    #[test]
    fn keyboard_without_descriptor_is_not_ready() {
        let t = tempfile::tempdir().unwrap();
        let mut s = DescStore::new(t.path().to_path_buf());
        let mut d = dev(&[], &[0x81], &[0x81]);
        assert_eq!(s.complete(&mut d), vec![0x81]);
    }

    #[test]
    fn non_boot_hid_endpoint_without_descriptor_is_not_ready() {
        let t = tempfile::tempdir().unwrap();
        let mut s = DescStore::new(t.path().to_path_buf());
        // 0x81 (boot keyboard) is readable, 0x83 (class 03 / protocol 00, NKRO) is not yet.
        let mut d = dev(&[(0x81, b"A")], &[0x81, 0x83], &[0x81]);
        assert_eq!(s.complete(&mut d), vec![0x83]);
        // once usbhid creates it, ready
        let mut d = dev(&[(0x81, b"A"), (0x83, b"N")], &[0x81, 0x83], &[0x81]);
        assert!(s.complete(&mut d).is_empty());
    }

    #[test]
    fn partial_read_merges_with_cache() {
        let t = tempfile::tempdir().unwrap();
        let mut s = DescStore::new(t.path().to_path_buf());
        let mut full = dev(&[(0x81, b"A"), (0x82, b"B")], &[0x81, 0x82], &[0x81]);
        assert!(s.complete(&mut full).is_empty());
        let mut partial = dev(&[(0x81, b"A")], &[0x81, 0x82], &[0x81]);
        assert!(s.complete(&mut partial).is_empty());
        assert_eq!(partial.hid_descs[&0x82], b"B");
        let mut none = dev(&[], &[0x81, 0x82], &[0x81]);
        assert!(s.complete(&mut none).is_empty());
        assert_eq!(none.hid_descs.len(), 2);
    }

    #[test]
    fn persisted_descriptor_used_when_sysfs_has_none() {
        let t = tempfile::tempdir().unwrap();
        let mut s = DescStore::new(t.path().to_path_buf());
        let mut full = dev(&[(0x81, b"AAA")], &[0x81], &[0x81]);
        s.complete(&mut full);
        assert_eq!(std::fs::read(t.path().join("1038-1612/81.bin")).unwrap(), b"AAA");
        // a restarted daemon: fresh store, same state dir, device claimed
        let mut s2 = DescStore::new(t.path().to_path_buf());
        let mut d = dev(&[], &[0x81], &[0x81]);
        assert!(s2.complete(&mut d).is_empty());
        assert_eq!(d.hid_descs[&0x81], b"AAA");
    }

    #[test]
    fn bootloader_without_hid_passes_through() {
        let t = tempfile::tempdir().unwrap();
        let mut s = DescStore::new(t.path().to_path_buf());
        let mut d = dev(&[], &[], &[]);
        assert!(s.complete(&mut d).is_empty());
        assert!(d.layouts().is_empty());
    }
}
