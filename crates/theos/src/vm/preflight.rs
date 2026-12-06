//! Safety checks before the Windows VM may take the owner's real NVMe, vfio binding of
//! the start-bound devices, and the shader-cache hash used to compare caches.
//!
//! Everything reads/writes through injectable roots so tests never touch real devices.
//! `preflight` only ever opens block devices read-only (boot sector, `ntfs-3g.probe --readonly`).

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Default probe binary (on PATH; the Nix unit points `THEOS_NTFS_PROBE` at the store path).
pub const PROBE_BIN: &str = "ntfs-3g.probe";

/// Result of `ntfs-3g.probe --readonly`. Codes are ntfs-3g's `NTFS_VOLUME_*` enum
/// (include/ntfs-3g/volume.h, and the ntfs-3g.probe(8) EXIT CODES): OK=0, CORRUPT=13,
/// HIBERNATED=14, UNCLEAN_UNMOUNT=15, LOCKED=16, ...
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Ntfs {
    Clean,
    Hibernated,
    Unclean,
    Error(i32),
}

pub fn classify_probe(exit: i32) -> Ntfs {
    match exit {
        0 => Ntfs::Clean,
        14 => Ntfs::Hibernated,
        15 => Ntfs::Unclean,
        n => Ntfs::Error(n),
    }
}

/// Roots and tools, injectable for tests.
#[derive(Debug, Clone)]
pub struct Paths {
    pub sysfs: PathBuf,
    pub dev: PathBuf,
    pub proc: PathBuf,
    pub probe: String,
}

impl Default for Paths {
    fn default() -> Self {
        Paths {
            sysfs: "/sys".into(),
            dev: "/dev".into(),
            proc: "/proc".into(),
            probe: std::env::var("THEOS_NTFS_PROBE").unwrap_or_else(|_| PROBE_BIN.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

fn check(name: &str, ok: bool, detail: impl Into<String>) -> Check {
    Check { name: name.into(), ok, detail: detail.into() }
}

/// `01:00.0` -> `0000:01:00.0` (sysfs names always carry the domain).
pub fn norm_pci(pci: &str) -> String {
    if pci.matches(':').count() == 1 {
        format!("0000:{pci}")
    } else {
        pci.to_string()
    }
}

/// A block device (namespace or partition) of the NVMe controller.
#[derive(Debug, Clone)]
pub struct Part {
    pub name: String,
    /// `major:minor`, as in /proc/self/mountinfo.
    pub majmin: String,
}

fn subdirs(d: &Path, prefix: &str) -> Vec<(String, PathBuf)> {
    let mut v: Vec<_> = std::fs::read_dir(d)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            (n.starts_with(prefix) && e.path().is_dir()).then(|| (n, e.path()))
        })
        .collect();
    v.sort();
    v
}

/// Namespaces and partitions of the controller at `pci`, via
/// `<sysfs>/bus/pci/devices/<pci>/nvme/nvme*/nvme*n*[p*]`. Empty when the controller is absent.
pub fn nvme_partitions(p: &Paths, pci: &str) -> Result<Vec<Part>> {
    let base = p.sysfs.join("bus/pci/devices").join(norm_pci(pci)).join("nvme");
    let mut out = vec![];
    for (_, cpath) in subdirs(&base, "nvme") {
        for (ns, nspath) in subdirs(&cpath, "nvme") {
            for (name, path) in std::iter::once((ns.clone(), nspath.clone())).chain(subdirs(&nspath, &format!("{ns}p"))) {
                if let Ok(s) = std::fs::read_to_string(path.join("dev")) {
                    out.push(Part { name, majmin: s.trim().to_string() });
                }
            }
        }
    }
    Ok(out)
}

/// Device nodes (under `p.dev`) whose boot sector carries the NTFS OEM id. Read-only open.
pub fn ntfs_partitions(p: &Paths, parts: &[Part]) -> Vec<PathBuf> {
    parts
        .iter()
        .map(|x| p.dev.join(&x.name))
        .filter(|path| {
            let mut b = [0u8; 11];
            std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut b)).is_ok() && &b[3..11] == b"NTFS    "
        })
        .collect()
}

/// Parts that appear in mountinfo, by `/dev/<name>` source or by major:minor.
fn mounted(p: &Paths, parts: &[Part]) -> Result<Vec<String>> {
    let path = p.proc.join("self/mountinfo");
    let s = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut hit = vec![];
    for line in s.lines() {
        let Some((pre, post)) = line.split_once(" - ") else { continue };
        let majmin = pre.split_whitespace().nth(2).unwrap_or("");
        let source = post.split_whitespace().nth(1).unwrap_or("");
        let base = source.strip_prefix("/dev/").unwrap_or("");
        for x in parts {
            if (x.name == base || x.majmin == majmin) && !hit.contains(&x.name) {
                hit.push(x.name.clone());
            }
        }
    }
    Ok(hit)
}

/// Pids (other than ours) holding /dev/tpm0 or /dev/tpmrm0 open.
fn tpm_holders(p: &Paths) -> Vec<u32> {
    let me = std::process::id();
    let mut v = vec![];
    for e in std::fs::read_dir(&p.proc).into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        if pid == me {
            continue;
        }
        let held = std::fs::read_dir(e.path().join("fd")).into_iter().flatten().flatten().any(|f| {
            matches!(std::fs::read_link(f.path()), Ok(t) if t == Path::new("/dev/tpm0") || t == Path::new("/dev/tpmrm0"))
        });
        if held {
            v.push(pid);
        }
    }
    v.sort();
    v
}

fn run_probe(probe: &str, dev: &Path) -> Result<Ntfs> {
    let st = Command::new(probe)
        .arg("--readonly")
        .arg(dev)
        .status()
        .with_context(|| format!("running {probe} --readonly {}", dev.display()))?;
    Ok(st.code().map(classify_probe).unwrap_or(Ntfs::Error(-1)))
}

/// Run every check (no short-circuit) so the report is complete:
/// partitions, mounts, ntfs, tpm.
pub fn preflight_checks(p: &Paths, nvme_pci: &str) -> Vec<Check> {
    let mut cs = vec![];
    let parts = nvme_partitions(p, nvme_pci).unwrap_or_default();
    let ntfs = ntfs_partitions(p, &parts);
    cs.push(if parts.is_empty() {
        check("partitions", false, format!("no block devices found for NVMe controller {} (cannot verify the disk)", norm_pci(nvme_pci)))
    } else if ntfs.is_empty() {
        check("partitions", false, "no NTFS partition on the controller (cannot verify Windows is clean)")
    } else {
        let names: Vec<_> = ntfs.iter().map(|x| x.display().to_string()).collect();
        check("partitions", true, format!("NTFS: {}", names.join(", ")))
    });
    cs.push(match mounted(p, &parts) {
        Err(e) => check("mounts", false, format!("{e:#}")),
        Ok(m) if m.is_empty() => check("mounts", true, "nothing on the disk is mounted on the host"),
        Ok(m) => check("mounts", false, format!("{} is mounted on the host", m.join(", "))),
    });
    cs.push(if ntfs.is_empty() {
        check("ntfs", false, "no NTFS partition to probe")
    } else {
        let mut bad = vec![];
        for d in &ntfs {
            match run_probe(&p.probe, d) {
                Ok(Ntfs::Clean) => {}
                Ok(Ntfs::Hibernated) => bad.push(format!("{} is hibernated or in Fast Startup (shut Windows down fully)", d.display())),
                Ok(Ntfs::Unclean) => bad.push(format!("{} was not cleanly unmounted (unclean; boot Windows and shut down)", d.display())),
                Ok(Ntfs::Error(n)) => bad.push(format!("{}: ntfs-3g.probe exit {n}", d.display())),
                Err(e) => bad.push(format!("{e:#}")),
            }
        }
        if bad.is_empty() { check("ntfs", true, "all NTFS partitions clean (ntfs-3g.probe --readonly)") } else { check("ntfs", false, bad.join("; ")) }
    });
    let t = tpm_holders(p);
    cs.push(if t.is_empty() {
        check("tpm", true, "/dev/tpm0 is not open")
    } else {
        check("tpm", false, format!("/dev/tpm0 (tpm) is open by pid {}", t.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(", ")))
    });
    cs
}

/// Refuse (Err with the first failing check) unless it is safe to give the NVMe to the VM.
pub fn preflight_with(p: &Paths, nvme_pci: &str) -> Result<()> {
    match preflight_checks(p, nvme_pci).into_iter().find(|c| !c.ok) {
        Some(c) => bail!("{}: {}", c.name, c.detail),
        None => Ok(()),
    }
}

pub fn preflight(nvme_pci: &str) -> Result<()> {
    preflight_with(&Paths::default(), nvme_pci)
}

// ---- vfio binding ----

/// The sysfs operations binding needs; the real impl writes files, tests fake the kernel.
pub trait PciOps {
    /// Name of the bound driver (basename of the `driver` link), if any.
    fn current_driver(&self, pci: &str) -> Option<String>;
    /// `Some(drv)` writes driver_override; `None` clears it.
    fn set_override(&self, pci: &str, drv: Option<&str>) -> Result<()>;
    fn unbind(&self, pci: &str, driver: &str) -> Result<()>;
    /// Write the address to drivers_probe.
    fn probe(&self, pci: &str) -> Result<()>;
}

pub struct SysfsPci {
    /// `/sys`
    pub root: PathBuf,
}

impl SysfsPci {
    pub fn real() -> Self {
        SysfsPci { root: "/sys".into() }
    }
    /// Write to an existing sysfs attribute (never create files).
    fn write(&self, rel: &str, v: &str) -> Result<()> {
        use std::io::Write;
        let p = self.root.join(rel);
        std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&p)
            .and_then(|mut f| f.write_all(v.as_bytes()))
            .with_context(|| format!("writing {v:?} to {}", p.display()))
    }
}

impl PciOps for SysfsPci {
    fn current_driver(&self, pci: &str) -> Option<String> {
        let l = std::fs::read_link(self.root.join(format!("bus/pci/devices/{pci}/driver"))).ok()?;
        Some(l.file_name()?.to_string_lossy().into_owned())
    }
    fn set_override(&self, pci: &str, drv: Option<&str>) -> Result<()> {
        self.write(&format!("bus/pci/devices/{pci}/driver_override"), drv.unwrap_or("\n"))
    }
    fn unbind(&self, pci: &str, driver: &str) -> Result<()> {
        self.write(&format!("bus/pci/drivers/{driver}/unbind"), pci)
    }
    fn probe(&self, pci: &str) -> Result<()> {
        self.write("bus/pci/drivers_probe", pci)
    }
}

/// Bind one device to vfio-pci: override, unbind from the current driver, reprobe, verify.
pub fn bind_vfio_with(ops: &dyn PciOps, pci: &str) -> Result<()> {
    let pci = norm_pci(pci);
    if ops.current_driver(&pci).as_deref() == Some("vfio-pci") {
        return Ok(());
    }
    ops.set_override(&pci, Some("vfio-pci"))?;
    if let Some(d) = ops.current_driver(&pci) {
        ops.unbind(&pci, &d)?;
    }
    ops.probe(&pci)?;
    match ops.current_driver(&pci) {
        Some(d) if d == "vfio-pci" => Ok(()),
        other => bail!("{pci} did not bind to vfio-pci (driver is {})", other.as_deref().unwrap_or("none")),
    }
}

/// Give a device back to its native driver.
pub fn unbind_vfio_with(ops: &dyn PciOps, pci: &str) -> Result<()> {
    let pci = norm_pci(pci);
    ops.set_override(&pci, None)?;
    if let Some(d) = ops.current_driver(&pci) {
        if d == "vfio-pci" {
            ops.unbind(&pci, &d)?;
        }
    }
    ops.probe(&pci)
}

pub fn bind_vfio(pci: &str) -> Result<()> {
    bind_vfio_with(&SysfsPci::real(), pci)
}
pub fn unbind_vfio(pci: &str) -> Result<()> {
    unbind_vfio_with(&SysfsPci::real(), pci)
}

/// Bind every device in order; if one fails, restore it and roll the earlier ones back in
/// reverse order, then return the error.
pub fn bind_all(ops: &dyn PciOps, devs: &[String]) -> Result<Vec<String>> {
    let mut done: Vec<&String> = vec![];
    for d in devs {
        if let Err(e) = bind_vfio_with(ops, d) {
            let mut msg = format!("binding {d}: {e:#}");
            for x in std::iter::once(d).chain(done.iter().rev().copied()) {
                if let Err(e2) = unbind_vfio_with(ops, x) {
                    msg.push_str(&format!("; rollback of {x} failed: {e2:#}"));
                }
            }
            bail!(msg);
        }
        done.push(d);
    }
    Ok(done.into_iter().map(|d| format!("{} -> vfio-pci", norm_pci(d))).collect())
}

/// Unbind every device in reverse order; all are attempted, the first error is returned.
pub fn unbind_all(ops: &dyn PciOps, devs: &[String]) -> Result<Vec<String>> {
    let mut res = vec![];
    let mut err = None;
    for d in devs.iter().rev() {
        match unbind_vfio_with(ops, d) {
            Ok(()) => res.push(format!("{} released", norm_pci(d))),
            Err(e) => err = err.or(Some(anyhow::anyhow!("unbinding {d}: {e:#}"))),
        }
    }
    match err {
        Some(e) => Err(e),
        None => Ok(res),
    }
}

// ---- cache-hash ----

const CACHE_DIRS: [&str; 3] = [
    "Users/*/AppData/Local/NVIDIA/DXCache",
    "Users/*/AppData/Local/NVIDIA/GLCache",
    "Program Files (x86)/Steam/steamapps/shadercache",
];

/// Expand `*` path components (one level each) under `root`.
fn expand(root: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut cur = vec![root.to_path_buf()];
    for comp in pattern.split('/') {
        let mut next = vec![];
        for c in &cur {
            if comp == "*" {
                for e in std::fs::read_dir(c).into_iter().flatten().flatten() {
                    if e.path().is_dir() {
                        next.push(e.path());
                    }
                }
            } else {
                next.push(c.join(comp));
            }
        }
        cur = next;
    }
    cur
}

fn walk(dir: &Path, root: &Path, out: &mut Map<String, Value>) -> Result<()> {
    for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let e = e?;
        let ft = e.file_type()?;
        if ft.is_dir() {
            walk(&e.path(), root, out)?;
        } else if ft.is_file() {
            let mut f = std::fs::File::open(e.path()).with_context(|| format!("opening {}", e.path().display()))?;
            let (mut h, mut size, mut buf) = (Sha256::new(), 0u64, vec![0u8; 1 << 20]);
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
                size += n as u64;
            }
            let sha: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
            let rel = e.path().strip_prefix(root)?.to_string_lossy().into_owned();
            out.insert(rel, json!({"size": size, "sha256": sha}));
        } // symlinks are never followed
    }
    Ok(())
}

/// `{relpath: {size, sha256}}` (sorted) for the shader caches under a Windows root. Read-only.
pub fn cache_hash(root: &Path) -> Result<Value> {
    let mut out = Map::new();
    for pat in CACHE_DIRS {
        for d in expand(root, pat) {
            if d.is_dir() {
                walk(&d, root, &mut out)?;
            }
        }
    }
    // serde_json's Map is sorted (BTreeMap) unless preserve_order is on; sort explicitly.
    let mut v: Vec<_> = out.into_iter().collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Value::Object(v.into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::Path;

    const PCI: &str = "0000:01:00.0";

    /// Fake sysfs+dev tree for an NVMe controller with p1 (EFI, FAT), p3 (NTFS), p4 (not NTFS).
    fn fake_disk(root: &Path) -> Paths {
        let ns = root.join(format!("sys/bus/pci/devices/{PCI}/nvme/nvme0/nvme0n1"));
        for (p, mm) in [("nvme0n1p1", "259:1"), ("nvme0n1p3", "259:3"), ("nvme0n1p4", "259:4")] {
            fs::create_dir_all(ns.join(p)).unwrap();
            fs::write(ns.join(p).join("dev"), format!("{mm}\n")).unwrap();
        }
        fs::create_dir_all(root.join("dev")).unwrap();
        let mut ntfs = vec![0u8; 512];
        ntfs[3..11].copy_from_slice(b"NTFS    ");
        let mut fat = vec![0u8; 512];
        fat[3..11].copy_from_slice(b"MSDOS5.0");
        fs::write(root.join("dev/nvme0n1p1"), fat).unwrap();
        fs::write(root.join("dev/nvme0n1p3"), ntfs).unwrap();
        fs::write(root.join("dev/nvme0n1p4"), vec![0u8; 512]).unwrap();
        fs::create_dir_all(root.join("proc/self")).unwrap();
        fs::write(root.join("proc/self/mountinfo"), "").unwrap();
        Paths {
            sysfs: root.join("sys"),
            dev: root.join("dev"),
            proc: root.join("proc"),
            probe: "true".into(),
        }
    }

    fn fake_probe(root: &Path, code: i32) -> String {
        let p = root.join("probe.sh");
        fs::write(&p, format!("#!/bin/sh\n[ \"$1\" = --readonly ] || exit 99\nexit {code}\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn probe_codes() {
        assert_eq!(classify_probe(0), Ntfs::Clean);
        assert_eq!(classify_probe(14), Ntfs::Hibernated);
        assert_eq!(classify_probe(15), Ntfs::Unclean);
        assert_eq!(classify_probe(13), Ntfs::Error(13));
        assert_eq!(classify_probe(16), Ntfs::Error(16));
    }

    #[test]
    fn finds_only_ntfs_partitions() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_disk(d.path());
        let parts = nvme_partitions(&p, PCI).unwrap();
        assert_eq!(parts.len(), 3);
        let ntfs = ntfs_partitions(&p, &parts);
        assert_eq!(ntfs, vec![d.path().join("dev/nvme0n1p3")]);
        assert!(nvme_partitions(&p, "0000:09:00.0").unwrap().is_empty());
    }

    #[test]
    fn short_pci_gets_domain() {
        assert_eq!(norm_pci("01:00.0"), "0000:01:00.0");
        assert_eq!(norm_pci("0000:01:00.0"), "0000:01:00.0");
    }

    #[test]
    fn mounted_partition_refuses() {
        let d = tempfile::tempdir().unwrap();
        let mut p = fake_disk(d.path());
        p.probe = fake_probe(d.path(), 0);
        fs::write(
            d.path().join("proc/self/mountinfo"),
            "36 1 259:3 / /mnt/win rw,relatime shared:1 - ntfs3 /dev/nvme0n1p3 rw\n\
             40 1 8:1 / /boot rw - vfat /dev/sda1 rw\n",
        )
        .unwrap();
        let e = preflight_with(&p, PCI).unwrap_err().to_string();
        assert!(e.contains("mounted") && e.contains("nvme0n1p3"), "{e}");
        // Same mount seen only by major:minor (e.g. via a mapper path) is still caught.
        fs::write(d.path().join("proc/self/mountinfo"), "36 1 259:3 / /x rw - ext4 /dev/mapper/foo rw\n").unwrap();
        assert!(preflight_with(&p, PCI).unwrap_err().to_string().contains("mounted"));
        // Unrelated mounts pass.
        fs::write(d.path().join("proc/self/mountinfo"), "40 1 8:1 / /boot rw - vfat /dev/sda1 rw\n").unwrap();
        preflight_with(&p, PCI).unwrap();
    }

    #[test]
    fn probe_not_clean_refuses() {
        let d = tempfile::tempdir().unwrap();
        let mut p = fake_disk(d.path());
        for (code, word) in [(14, "hibernated"), (15, "unclean"), (13, "13")] {
            p.probe = fake_probe(d.path(), code);
            let e = preflight_with(&p, PCI).unwrap_err().to_string();
            assert!(e.contains(word), "{code}: {e}");
        }
        p.probe = "/nonexistent/ntfs-3g.probe".into();
        assert!(preflight_with(&p, PCI).is_err());
    }

    #[test]
    fn no_ntfs_or_missing_controller_refuses() {
        let d = tempfile::tempdir().unwrap();
        let mut p = fake_disk(d.path());
        p.probe = fake_probe(d.path(), 0);
        assert!(preflight_with(&p, "0000:09:00.0").is_err());
        fs::write(d.path().join("dev/nvme0n1p3"), vec![0u8; 512]).unwrap();
        assert!(preflight_with(&p, PCI).unwrap_err().to_string().contains("NTFS"));
    }

    #[test]
    fn tpm_open_refuses_but_not_ourselves() {
        let d = tempfile::tempdir().unwrap();
        let mut p = fake_disk(d.path());
        p.probe = fake_probe(d.path(), 0);
        let me = std::process::id();
        let other = me + 1;
        for pid in [me, other] {
            fs::create_dir_all(d.path().join(format!("proc/{pid}/fd"))).unwrap();
        }
        std::os::unix::fs::symlink("/dev/tpmrm0", d.path().join(format!("proc/{me}/fd/3"))).unwrap();
        std::os::unix::fs::symlink("/dev/null", d.path().join(format!("proc/{other}/fd/3"))).unwrap();
        preflight_with(&p, PCI).unwrap();
        std::os::unix::fs::symlink("/dev/tpm0", d.path().join(format!("proc/{other}/fd/4"))).unwrap();
        let e = preflight_with(&p, PCI).unwrap_err().to_string();
        assert!(e.contains("tpm") && e.contains(&other.to_string()), "{e}");
    }

    #[test]
    fn checks_report_lists_all() {
        let d = tempfile::tempdir().unwrap();
        let mut p = fake_disk(d.path());
        p.probe = fake_probe(d.path(), 15);
        fs::write(d.path().join("proc/self/mountinfo"), "36 1 259:3 / /m rw - ntfs3 /dev/nvme0n1p3 rw\n").unwrap();
        let cs = preflight_checks(&p, PCI);
        let names: Vec<_> = cs.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["partitions", "mounts", "ntfs", "tpm"]);
        assert!(!cs[1].ok && !cs[2].ok && cs[3].ok);
    }

    // ---- binding ----

    fn sysfs_dev(root: &Path, driver: &str) {
        let dev = root.join(format!("bus/pci/devices/{PCI}"));
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join("driver_override"), "(null)\n").unwrap();
        fs::create_dir_all(root.join(format!("bus/pci/drivers/{driver}"))).unwrap();
        fs::write(root.join(format!("bus/pci/drivers/{driver}/unbind")), "").unwrap();
        std::os::unix::fs::symlink(format!("../../../../bus/pci/drivers/{driver}"), dev.join("driver")).unwrap();
        fs::write(root.join("bus/pci/drivers_probe"), "").unwrap();
    }

    #[test]
    fn bind_writes_driver_override() {
        let d = tempfile::tempdir().unwrap();
        sysfs_dev(d.path(), "nvme");
        let ops = SysfsPci { root: d.path().to_path_buf() };
        // A static tempdir cannot rebind, so the final verification fails; every write must still have happened.
        let e = bind_vfio_with(&ops, "01:00.0").unwrap_err().to_string();
        assert!(e.contains("vfio-pci"), "{e}");
        let rd = |p: &str| fs::read_to_string(d.path().join(p)).unwrap();
        assert_eq!(rd(&format!("bus/pci/devices/{PCI}/driver_override")), "vfio-pci");
        assert_eq!(rd("bus/pci/drivers/nvme/unbind"), PCI);
        assert_eq!(rd("bus/pci/drivers_probe"), PCI);
        assert_eq!(ops.current_driver(PCI).as_deref(), Some("nvme"));
    }

    #[test]
    fn unbind_clears_override() {
        let d = tempfile::tempdir().unwrap();
        sysfs_dev(d.path(), "vfio-pci");
        let ops = SysfsPci { root: d.path().to_path_buf() };
        unbind_vfio_with(&ops, PCI).unwrap();
        let rd = |p: &str| fs::read_to_string(d.path().join(p)).unwrap();
        assert_eq!(rd(&format!("bus/pci/devices/{PCI}/driver_override")), "\n");
        assert_eq!(rd("bus/pci/drivers/vfio-pci/unbind"), PCI);
        assert_eq!(rd("bus/pci/drivers_probe"), PCI);
    }

    /// Simulates the kernel: probing binds to the override if set, else the device's native driver.
    struct Fake {
        native: BTreeMap<String, String>,
        state: RefCell<BTreeMap<String, (Option<String>, Option<String>)>>, // pci -> (driver, override)
        fail_bind: BTreeSet<String>,
        log: RefCell<Vec<String>>,
    }
    impl Fake {
        fn new(devs: &[(&str, &str)], fail: &[&str]) -> Self {
            Fake {
                native: devs.iter().map(|(p, d)| (p.to_string(), d.to_string())).collect(),
                state: RefCell::new(devs.iter().map(|(p, d)| (p.to_string(), (Some(d.to_string()), None))).collect()),
                fail_bind: fail.iter().map(|s| s.to_string()).collect(),
                log: RefCell::new(vec![]),
            }
        }
        fn drv(&self, p: &str) -> Option<String> {
            self.state.borrow()[p].0.clone()
        }
    }
    impl PciOps for Fake {
        fn current_driver(&self, pci: &str) -> Option<String> {
            self.drv(pci)
        }
        fn set_override(&self, pci: &str, v: Option<&str>) -> anyhow::Result<()> {
            self.log.borrow_mut().push(format!("override {pci} {v:?}"));
            self.state.borrow_mut().get_mut(pci).unwrap().1 = v.map(String::from);
            Ok(())
        }
        fn unbind(&self, pci: &str, _driver: &str) -> anyhow::Result<()> {
            self.log.borrow_mut().push(format!("unbind {pci}"));
            self.state.borrow_mut().get_mut(pci).unwrap().0 = None;
            Ok(())
        }
        fn probe(&self, pci: &str) -> anyhow::Result<()> {
            self.log.borrow_mut().push(format!("probe {pci}"));
            let mut st = self.state.borrow_mut();
            let e = st.get_mut(pci).unwrap();
            if e.0.is_none() {
                e.0 = match &e.1 {
                    Some(o) if o == "vfio-pci" && self.fail_bind.contains(pci) => None,
                    Some(o) => Some(o.clone()),
                    None => Some(self.native[pci].clone()),
                };
            }
            Ok(())
        }
    }

    #[test]
    fn bind_all_binds_in_order() {
        let f = Fake::new(&[("0000:01:00.0", "nvme"), ("0000:05:00.0", "iwlwifi")], &[]);
        let r = bind_all(&f, &["0000:01:00.0".into(), "0000:05:00.0".into()]).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(f.drv("0000:01:00.0").as_deref(), Some("vfio-pci"));
        assert_eq!(f.drv("0000:05:00.0").as_deref(), Some("vfio-pci"));
        unbind_all(&f, &["0000:01:00.0".into(), "0000:05:00.0".into()]).unwrap();
        assert_eq!(f.drv("0000:01:00.0").as_deref(), Some("nvme"));
        assert_eq!(f.drv("0000:05:00.0").as_deref(), Some("iwlwifi"));
    }

    #[test]
    fn bind_rolls_back_on_failure() {
        let f = Fake::new(&[("0000:01:00.0", "nvme"), ("0000:05:00.0", "iwlwifi")], &["0000:05:00.0"]);
        let e = bind_all(&f, &["0000:01:00.0".into(), "0000:05:00.0".into()]).unwrap_err().to_string();
        assert!(e.contains("0000:05:00.0"), "{e}");
        assert_eq!(f.drv("0000:01:00.0").as_deref(), Some("nvme"), "NVMe must return to nvme");
        assert_eq!(f.drv("0000:05:00.0").as_deref(), Some("iwlwifi"), "failed device restored too");
        assert_eq!(f.state.borrow()["0000:01:00.0"].1, None, "override cleared");
    }

    // ---- cache-hash ----

    #[test]
    fn cache_hash_walks_fixed_globs_readonly() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let w = |p: &str, c: &str| {
            let f = r.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, c).unwrap();
        };
        w("Users/bob/AppData/Local/NVIDIA/DXCache/a.bin", "abc");
        w("Users/amy/AppData/Local/NVIDIA/GLCache/x/b.bin", "");
        w("Program Files (x86)/Steam/steamapps/shadercache/730/c.bin", "hello");
        w("Users/bob/Documents/secret.txt", "no");
        let out = cache_hash(r).unwrap();
        let m = out.as_object().unwrap();
        assert_eq!(m.len(), 3, "{out}");
        let a = &out["Users/bob/AppData/Local/NVIDIA/DXCache/a.bin"];
        assert_eq!(a["size"], 3);
        assert_eq!(a["sha256"], "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(out["Users/amy/AppData/Local/NVIDIA/GLCache/x/b.bin"]["sha256"], "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        let keys: Vec<_> = m.keys().cloned().collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        assert!(out.get("Program Files (x86)/Steam/steamapps/shadercache/730/c.bin").is_some());
    }
}
