//! Safety checks before the Windows VM may take the owner's real NVMe, vfio binding of
//! the start-bound devices, and the shader-cache hash used to compare caches.
//!
//! Everything reads/writes through injectable roots so tests never touch real devices.
//! `preflight` only ever opens block devices read-only (boot sector, `ntfscat`, `ntfsinfo -m`: ntfsprogs open the volume read-only).

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Directory of the ntfsprogs binaries, fixed at build time (Task 8's Nix build sets
/// `THEOS_NTFSPROGS_BIN`). These run as root as safety checks, so there is deliberately no
/// runtime override; PATH lookup is only the fallback when the build did not set it.
const NTFSPROGS_BIN: Option<&str> = option_env!("THEOS_NTFSPROGS_BIN");

fn ntfsprog(name: &str) -> String {
    match NTFSPROGS_BIN {
        Some(d) => format!("{}/{name}", d.trim_end_matches('/')),
        None => name.to_string(),
    }
}

/// What the first 4 bytes of `hiberfil.sys` say. `ntfs-3g.probe --readonly` cannot be used:
/// ntfs-3g only checks the hiberfile and logfile for read-write mounts (volume.c), so it
/// reports a hibernated or Fast-Startup volume as fine.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Hiber {
    /// Zeroed: hibernation enabled but not hibernated.
    Clean,
    /// `hibr`/`HIBR`/`wake`/`WAKE`/`RSTR`/`rstr`: hibernated or Fast Startup.
    Hibernated,
    /// Anything else, including a short read: refuse.
    Unknown,
}

pub fn classify_hiberfil(first4: &[u8]) -> Hiber {
    match first4 {
        [0, 0, 0, 0] => Hiber::Clean,
        b"hibr" | b"HIBR" | b"wake" | b"WAKE" | b"RSTR" | b"rstr" => Hiber::Hibernated,
        _ => Hiber::Unknown,
    }
}

/// Parse `ntfsinfo -m` output: Ok(true) when the volume DIRTY flag (0x0001) is set.
/// Real lines look like `\tVolume Flags: 0x0000` or `\tVolume Flags: 0x0001 DIRTY`.
pub fn parse_volume_flags(stdout: &str) -> Result<bool> {
    let line = stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("Volume Flags:"))
        .context("no 'Volume Flags' line in ntfsinfo output")?;
    let hex = line.split_whitespace().next().unwrap_or("");
    let v = u32::from_str_radix(hex.trim_start_matches("0x"), 16).with_context(|| format!("unparseable volume flags {line:?}"))?;
    Ok(v & 1 != 0 || line.contains("DIRTY"))
}

/// Roots and tools, injectable for tests.
#[derive(Debug, Clone)]
pub struct Paths {
    pub sysfs: PathBuf,
    pub dev: PathBuf,
    pub proc: PathBuf,
    pub ntfscat: String,
    pub ntfsinfo: String,
}

impl Default for Paths {
    fn default() -> Self {
        Paths {
            sysfs: "/sys".into(),
            dev: "/dev".into(),
            proc: "/proc".into(),
            ntfscat: ntfsprog("ntfscat"),
            ntfsinfo: ntfsprog("ntfsinfo"),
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

/// `0a:00.0` -> `0000:0a:00.0` (sysfs names always carry the domain).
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
    /// Its sysfs directory (has `holders/`).
    pub sys: PathBuf,
}

fn subdirs(d: &Path, prefix: &str) -> Result<Vec<(String, PathBuf)>> {
    let rd = match std::fs::read_dir(d) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e).with_context(|| format!("reading {}", d.display())),
    };
    let mut v = vec![];
    for e in rd {
        let e = e.with_context(|| format!("reading {}", d.display()))?;
        let n = e.file_name().to_string_lossy().into_owned();
        if n.starts_with(prefix) && e.path().is_dir() {
            v.push((n, e.path()));
        }
    }
    v.sort();
    Ok(v)
}

/// Namespaces and partitions of the controller at `pci`, via
/// `<sysfs>/bus/pci/devices/<pci>/nvme/nvme*/nvme*n*[p*]`. Empty when the controller is absent.
/// Fails closed: a namespace or partition whose `dev` file cannot be read is an error, never skipped.
pub fn nvme_partitions(p: &Paths, pci: &str) -> Result<Vec<Part>> {
    let base = p.sysfs.join("bus/pci/devices").join(norm_pci(pci)).join("nvme");
    let mut out = vec![];
    for (_, cpath) in subdirs(&base, "nvme")? {
        for (ns, nspath) in subdirs(&cpath, "nvme")? {
            let mut devs = vec![(ns.clone(), nspath.clone())];
            devs.extend(subdirs(&nspath, &format!("{ns}p"))?);
            for (name, path) in devs {
                let f = path.join("dev");
                let s = std::fs::read_to_string(&f).with_context(|| format!("reading {}", f.display()))?;
                out.push(Part { name, majmin: s.trim().to_string(), sys: path });
            }
        }
    }
    Ok(out)
}

/// Device nodes (under `p.dev`) whose boot sector carries the NTFS OEM id. Read-only open.
/// Fails closed: any open/read error on a device of the controller is an error, never "not NTFS".
pub fn ntfs_partitions(p: &Paths, parts: &[Part]) -> Result<Vec<PathBuf>> {
    let mut out = vec![];
    for x in parts {
        let path = p.dev.join(&x.name);
        let mut b = [0u8; 11];
        std::fs::File::open(&path)
            .and_then(|mut f| f.read_exact(&mut b))
            .with_context(|| format!("reading boot sector of {}", path.display()))?;
        if &b[3..11] == b"NTFS    " {
            out.push(path);
        }
    }
    Ok(out)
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

/// A /proc entry of a process that exited while we looked: ENOENT, or ESRCH from its fd dir.
pub fn vanished(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH)
}

/// Pids (other than ours) holding /dev/tpm0 or /dev/tpmrm0 open.
fn tpm_holders(p: &Paths) -> Result<Vec<u32>> {
    let t = [PathBuf::from("/dev/tpm0"), PathBuf::from("/dev/tpmrm0")];
    let mut v: Vec<u32> = fd_holders(p, &t)?.into_iter().map(|(pid, _)| pid).collect();
    v.dedup();
    Ok(v)
}

/// (pid, target) for every process (other than ours) with one of `targets` open. Fails closed:
/// only a vanished pid or fd is ignored; any other unreadable entry (e.g. EACCES when not root)
/// is an error.
fn fd_holders(p: &Paths, targets: &[PathBuf]) -> Result<Vec<(u32, PathBuf)>> {
    let me = std::process::id();
    let gone = vanished;
    let mut v = vec![];
    for e in std::fs::read_dir(&p.proc).with_context(|| format!("reading {}", p.proc.display()))? {
        let e = e?;
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        if pid == me {
            continue;
        }
        let fd = e.path().join("fd");
        let rd = match std::fs::read_dir(&fd) {
            Ok(r) => r,
            Err(err) if gone(&err) => continue,
            Err(err) => return Err(err).with_context(|| format!("cannot inspect {} (run as root)", fd.display())),
        };
        for f in rd {
            let f = match f {
                Ok(f) => f,
                Err(err) if gone(&err) => continue,
                Err(err) => return Err(err).with_context(|| format!("reading {}", fd.display())),
            };
            match std::fs::read_link(f.path()) {
                Ok(t) if targets.contains(&t) => {
                    if !v.contains(&(pid, t.clone())) {
                        v.push((pid, t));
                    }
                }
                Ok(_) => {}
                Err(err) if gone(&err) => {}
                Err(err) => return Err(err).with_context(|| format!("reading {}", f.path().display())),
            }
        }
    }
    v.sort();
    Ok(v)
}

/// Who holds the disk: processes with one of its block devices open (/proc/*/fd), and devices
/// stacked on it (sysfs `holders/`: dm, md, loop…). A missing `holders` dir cannot be verified,
/// so it is an error.
fn disk_holders(p: &Paths, parts: &[Part]) -> Result<Vec<String>> {
    let mut found = vec![];
    for x in parts {
        let h = x.sys.join("holders");
        for e in std::fs::read_dir(&h).with_context(|| format!("reading {}", h.display()))? {
            let e = e.with_context(|| format!("reading {}", h.display()))?;
            found.push(format!("{} is held by {}", x.name, e.file_name().to_string_lossy()));
        }
    }
    let targets: Vec<PathBuf> = parts.iter().map(|x| Path::new("/dev").join(&x.name)).collect();
    for (pid, t) in fd_holders(p, &targets)? {
        found.push(format!("{} is open by pid {pid}", t.display()));
    }
    Ok(found)
}

/// Read-only hibernation check: first 4 bytes of `hiberfil.sys` via `ntfscat`. A missing file is clean.
fn check_hiberfil(ntfscat: &str, dev: &Path) -> Result<Hiber> {
    use std::process::Stdio;
    let mut c = Command::new(ntfscat)
        .arg(dev)
        .arg("hiberfil.sys")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("running {ntfscat} {} hiberfil.sys", dev.display()))?;
    let mut out = c.stdout.take().unwrap();
    let mut buf = [0u8; 4];
    let mut n = 0;
    while n < 4 {
        match out.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                let _ = c.kill();
                let _ = c.wait();
                return Err(e).context("reading ntfscat output");
            }
        }
    }
    if n == 4 {
        // Enough: stop the (possibly multi-GB) stream.
        drop(out);
        let _ = c.kill();
        let _ = c.wait();
        return Ok(classify_hiberfil(&buf));
    }
    let mut err = String::new();
    if let Some(mut e) = c.stderr.take() {
        let _ = e.read_to_string(&mut err);
    }
    let st = c.wait()?;
    if n == 0 && st.code() == Some(1) && err.contains("Couldn't open inode: No such file or directory") {
        return Ok(Hiber::Clean); // no hiberfil.sys: hibernation and Fast Startup are off
    }
    if !st.success() {
        bail!("ntfscat {}: {} ({})", dev.display(), err.trim(), st);
    }
    Ok(classify_hiberfil(&buf[..n])) // short read -> Unknown
}

/// Read-only dirty-flag check via `ntfsinfo -m` (it refuses a dirty volume itself, which is an error here too).
fn check_dirty(ntfsinfo: &str, dev: &Path) -> Result<bool> {
    let o = Command::new(ntfsinfo)
        .arg("-m")
        .arg(dev)
        .output()
        .with_context(|| format!("running {ntfsinfo} -m {}", dev.display()))?;
    if !o.status.success() {
        bail!("ntfsinfo {}: {} ({})", dev.display(), String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("").trim(), o.status);
    }
    parse_volume_flags(&String::from_utf8_lossy(&o.stdout))
}

/// Run every check (no short-circuit) so the report is complete:
/// partitions, mounts, ntfs, tpm.
pub fn preflight_checks(p: &Paths, nvme_pci: &str) -> Vec<Check> {
    let mut cs = vec![];
    let found = nvme_partitions(p, nvme_pci).and_then(|parts| ntfs_partitions(p, &parts).map(|n| (parts, n)));
    let unknown = |e: &anyhow::Error| format!("cannot determine the disk's partitions: {e:#}");
    cs.push(match &found {
        Err(e) => check("partitions", false, unknown(e)),
        Ok((parts, _)) if parts.is_empty() => {
            check("partitions", false, format!("no block devices found for NVMe controller {} (cannot verify the disk)", norm_pci(nvme_pci)))
        }
        Ok((_, ntfs)) if ntfs.is_empty() => check("partitions", false, "no NTFS partition on the controller (cannot verify Windows is clean)"),
        Ok((_, ntfs)) => {
            let names: Vec<_> = ntfs.iter().map(|x| x.display().to_string()).collect();
            check("partitions", true, format!("NTFS: {}", names.join(", ")))
        }
    });
    cs.push(match &found {
        Err(e) => check("mounts", false, unknown(e)),
        Ok((parts, _)) => match mounted(p, parts) {
            Err(e) => check("mounts", false, format!("{e:#}")),
            Ok(m) if m.is_empty() => check("mounts", true, "nothing on the disk is mounted on the host"),
            Ok(m) => check("mounts", false, format!("{} is mounted on the host", m.join(", "))),
        },
    });
    cs.push(match &found {
        Err(e) => check("holders", false, unknown(e)),
        Ok((parts, _)) => match disk_holders(p, parts) {
            Err(e) => check("holders", false, format!("cannot verify nothing holds the disk: {e:#}")),
            Ok(h) if h.is_empty() => check("holders", true, "no process or stacked device holds the disk"),
            Ok(h) => check("holders", false, h.join("; ")),
        },
    });
    cs.push(match &found {
        Err(e) => check("ntfs", false, unknown(e)),
        Ok((_, ntfs)) if ntfs.is_empty() => check("ntfs", false, "no NTFS partition to check"),
        Ok((_, ntfs)) => {
            let mut bad = vec![];
            for d in ntfs {
                let n = d.display();
                match check_hiberfil(&p.ntfscat, d) {
                    Ok(Hiber::Clean) => {}
                    Ok(Hiber::Hibernated) => bad.push(format!("{n} is hibernated or in Fast Startup (shut Windows down fully)")),
                    Ok(Hiber::Unknown) => bad.push(format!("{n}: unrecognised hiberfil.sys header (cannot tell if hibernated)")),
                    Err(e) => bad.push(format!("{n}: hibernation check failed: {e:#}")),
                }
                match check_dirty(&p.ntfsinfo, d) {
                    Ok(false) => {}
                    Ok(true) => bad.push(format!("{n} has the dirty flag set (unclean; boot Windows and shut down)")),
                    Err(e) => bad.push(format!("{n}: dirty-flag check failed: {e:#}")),
                }
            }
            if bad.is_empty() {
                check("ntfs", true, "no hibernation, dirty flag clear (ntfscat, ntfsinfo -m; read-only)")
            } else {
                check("ntfs", false, bad.join("; "))
            }
        }
    });
    cs.push(match tpm_holders(p) {
        Err(e) => check("tpm", false, format!("cannot verify /dev/tpm0 is free: {e:#}")),
        Ok(t) if t.is_empty() => check("tpm", true, "/dev/tpm0 is not open"),
        Ok(t) => check("tpm", false, format!("/dev/tpm0 (tpm) is open by pid {}", t.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(", "))),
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

/// Read buffer size for hashing.
const HASH_BUF: usize = 1 << 20;

fn walk(dir: &Path, root: &Path, out: &mut Map<String, Value>, buf: &mut [u8]) -> Result<()> {
    for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let e = e?;
        let ft = e.file_type()?;
        if ft.is_dir() {
            walk(&e.path(), root, out, buf)?;
        } else if ft.is_file() {
            let mut f = std::fs::File::open(e.path()).with_context(|| format!("opening {}", e.path().display()))?;
            let (mut h, mut size) = (Sha256::new(), 0u64);
            loop {
                let n = f.read(buf)?;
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
    let mut buf = vec![0u8; HASH_BUF];
    for pat in CACHE_DIRS {
        for d in expand(root, pat) {
            if d.is_dir() {
                walk(&d, root, &mut out, &mut buf)?;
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

    const PCI: &str = "0000:0a:00.0";

    /// Fake sysfs+dev tree for an NVMe controller with p1 (EFI, FAT), p3 (NTFS), p4 (not NTFS).
    fn fake_disk(root: &Path) -> Paths {
        let ns = root.join(format!("sys/bus/pci/devices/{PCI}/nvme/nvme0/nvme0n1"));
        fs::create_dir_all(&ns).unwrap();
        fs::write(ns.join("dev"), "259:0\n").unwrap();
        fs::create_dir_all(ns.join("holders")).unwrap();
        for (p, mm) in [("nvme0n1p1", "259:1"), ("nvme0n1p3", "259:3"), ("nvme0n1p4", "259:4")] {
            fs::create_dir_all(ns.join(p).join("holders")).unwrap();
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
        fs::write(root.join("dev/nvme0n1"), vec![0u8; 512]).unwrap();
        fs::create_dir_all(root.join("proc/self")).unwrap();
        fs::write(root.join("proc/self/mountinfo"), "").unwrap();
        Paths {
            sysfs: root.join("sys"),
            dev: root.join("dev"),
            proc: root.join("proc"),
            ntfscat: script(root, "ntfscat", "if [ -f \"$0.out\" ]; then cat \"$0.out\"; else echo \"ERROR: Couldn't open inode: No such file or directory\" >&2; exit 1; fi"),
            ntfsinfo: script(root, "ntfsinfo", "[ \"$1\" = -m ] || exit 99; printf 'Volume Information \\n\\tVolume Flags: %s\\n' \"$(cat \"$0.flags\")\""),
        }
    }

    fn script(root: &Path, name: &str, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(root.join("bin")).unwrap();
        let p = root.join("bin").join(name);
        fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("bin").join(format!("{name}.flags")), "0x0000").unwrap();
        fs::write(root.join("bin").join(format!("{name}.out")), [0u8; 4096]).unwrap();
        p.to_string_lossy().into_owned()
    }
    fn set_hiber(root: &Path, bytes: &[u8]) {
        fs::write(root.join("bin/ntfscat.out"), bytes).unwrap();
    }
    fn set_flags(root: &Path, f: &str) {
        fs::write(root.join("bin/ntfsinfo.flags"), f).unwrap();
    }

    #[test]
    fn hiberfil_signatures() {
        for sig in ["hibr", "HIBR", "wake", "WAKE", "RSTR", "rstr"] {
            assert_eq!(classify_hiberfil(sig.as_bytes()), Hiber::Hibernated, "{sig}");
        }
        assert_eq!(classify_hiberfil(&[0, 0, 0, 0]), Hiber::Clean);
        assert_eq!(classify_hiberfil(b"abcd"), Hiber::Unknown);
        assert_eq!(classify_hiberfil(&[0, 0, 0, 1]), Hiber::Unknown);
        // short reads never count as clean
        assert_eq!(classify_hiberfil(&[0, 0]), Hiber::Unknown);
        assert_eq!(classify_hiberfil(b"hib"), Hiber::Unknown);
        assert_eq!(classify_hiberfil(&[]), Hiber::Unknown);
    }

    // Lines captured from real `ntfsinfo -m` / `ntfsinfo -f -m` on a mkntfs image (ntfs-3g 2026.9.18).
    const INFO_CLEAN: &str = "Volume Information \n\tName of device: a.img\n\tDevice state: 3\n\tVolume Name: \n\tVolume State: 91\n\tVolume Flags: 0x0000\n\tVolume Version: 3.1\n";
    const INFO_DIRTY: &str = "WARNING: Dirty volume mount was forced by the 'force' mount option.\nVolume Information \n\tName of device: d.img\n\tDevice state: 3\n\tVolume Name: \n\tVolume State: 91\n\tVolume Flags: 0x0001 DIRTY\n\tVolume Version: 3.1\n";

    #[test]
    fn volume_flags_parsing() {
        assert!(!parse_volume_flags(INFO_CLEAN).unwrap());
        assert!(parse_volume_flags(INFO_DIRTY).unwrap());
        assert!(parse_volume_flags("\tVolume Flags: 0x0001\n").unwrap());
        assert!(parse_volume_flags("\tVolume Flags: 0x0081 DIRTY\n").unwrap());
        assert!(parse_volume_flags("").is_err());
        assert!(parse_volume_flags("\tVolume Flags: banana\n").is_err());
    }

    #[test]
    fn finds_only_ntfs_partitions() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_disk(d.path());
        let parts = nvme_partitions(&p, PCI).unwrap();
        assert_eq!(parts.len(), 4);
        let ntfs = ntfs_partitions(&p, &parts).unwrap();
        assert_eq!(ntfs, vec![d.path().join("dev/nvme0n1p3")]);
        assert!(nvme_partitions(&p, "0000:09:00.0").unwrap().is_empty());
    }

    #[test]
    fn short_pci_gets_domain() {
        assert_eq!(norm_pci("0a:00.0"), "0000:0a:00.0");
        assert_eq!(norm_pci("0000:0a:00.0"), "0000:0a:00.0");
    }

    #[test]
    fn mounted_partition_refuses() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_disk(d.path());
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
    fn hibernated_or_dirty_refuses() {
        let d = tempfile::tempdir().unwrap();
        let mut p = fake_disk(d.path());
        let orig = p.clone();
        preflight_with(&p, PCI).unwrap();
        for (sig, word) in [(&b"hibr"[..], "hibernated"), (b"WAKE", "hibernated"), (b"RSTR", "Fast Startup"), (b"zzzz", "unrecognised"), (b"ab", "unrecognised")] {
            set_hiber(d.path(), sig);
            let e = preflight_with(&p, PCI).unwrap_err().to_string();
            assert!(e.contains(word), "{sig:?}: {e}");
        }
        set_hiber(d.path(), &[0u8; 4096]);
        set_flags(d.path(), "0x0001 DIRTY");
        let e = preflight_with(&p, PCI).unwrap_err().to_string();
        assert!(e.contains("dirty"), "{e}");
        set_flags(d.path(), "0x0000");
        preflight_with(&p, PCI).unwrap();
        // missing hiberfil.sys is clean
        fs::remove_file(d.path().join("bin/ntfscat.out")).unwrap();
        preflight_with(&p, PCI).unwrap();
        // tool failure / missing tool fails closed
        p.ntfsinfo = "/nonexistent/ntfsinfo".into();
        assert!(preflight_with(&p, PCI).unwrap_err().to_string().contains("dirty-flag check failed"));
        p.ntfsinfo = "false".into();
        assert!(preflight_with(&p, PCI).is_err());
        p.ntfsinfo = orig.ntfsinfo.clone();
        p.ntfscat = "false".into();
        assert!(preflight_with(&p, PCI).unwrap_err().to_string().contains("hibernation check failed"));
    }

    #[test]
    fn large_hiberfil_is_not_read_fully() {
        let d = tempfile::tempdir().unwrap();
        let mut p = fake_disk(d.path());
        p.ntfscat = script(d.path(), "cat2", "printf hibr; exec yes");
        let t = std::time::Instant::now();
        let e = preflight_with(&p, PCI).unwrap_err().to_string();
        assert!(e.contains("hibernated"), "{e}");
        assert!(t.elapsed().as_secs() < 10, "should kill ntfscat after 4 bytes");
    }

    #[test]
    fn no_ntfs_or_missing_controller_refuses() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_disk(d.path());
        assert!(preflight_with(&p, "0000:09:00.0").is_err());
        fs::write(d.path().join("dev/nvme0n1p3"), vec![0u8; 512]).unwrap();
        assert!(preflight_with(&p, PCI).unwrap_err().to_string().contains("NTFS"));
    }

    #[test]
    fn tpm_open_refuses_but_not_ourselves() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_disk(d.path());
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
    fn unreadable_proc_entry_fails_closed() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_disk(d.path());
        // `fd` is a plain file: read_dir fails with ENOTDIR (not ENOENT), independent of uid.
        fs::create_dir_all(d.path().join("proc/99999999")).unwrap();
        fs::write(d.path().join("proc/99999999/fd"), "").unwrap();
        let cs = preflight_checks(&p, PCI);
        let t = cs.iter().find(|c| c.name == "tpm").unwrap();
        assert!(!t.ok && t.detail.contains("cannot verify"), "{t:?}");
        // an exited pid (no fd dir at all) is fine
        fs::remove_file(d.path().join("proc/99999999/fd")).unwrap();
        preflight_with(&p, PCI).unwrap();
    }

    #[test]
    fn unreadable_device_fails_partitions() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_disk(d.path());
        // a directory opens read-only but cannot be read (EISDIR), like an EIO/EACCES device
        fs::remove_file(d.path().join("dev/nvme0n1p4")).unwrap();
        fs::create_dir(d.path().join("dev/nvme0n1p4")).unwrap();
        let cs = preflight_checks(&p, PCI);
        assert!(!cs[0].ok && cs[0].detail.contains("nvme0n1p4"), "{:?}", cs[0]);
        assert!(!cs[1].ok && !cs[2].ok);
        // a missing node for a partition of the controller also fails
        fs::remove_dir(d.path().join("dev/nvme0n1p4")).unwrap();
        assert!(!preflight_checks(&p, PCI)[0].ok);
    }

    #[test]
    fn partition_without_dev_file_fails_closed() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_disk(d.path());
        let ns = d.path().join(format!("sys/bus/pci/devices/{PCI}/nvme/nvme0/nvme0n1"));
        fs::create_dir_all(ns.join("nvme0n1p5")).unwrap(); // no `dev` file
        assert!(nvme_partitions(&p, PCI).is_err());
        let cs = preflight_checks(&p, PCI);
        assert!(!cs[0].ok && cs[0].detail.contains("nvme0n1p5"), "{:?}", cs[0]);
        assert!(preflight_with(&p, PCI).is_err());
    }

    #[test]
    fn checks_report_lists_all() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_disk(d.path());
        set_flags(d.path(), "0x0001 DIRTY");
        fs::write(d.path().join("proc/self/mountinfo"), "36 1 259:3 / /m rw - ntfs3 /dev/nvme0n1p3 rw\n").unwrap();
        let cs = preflight_checks(&p, PCI);
        let names: Vec<_> = cs.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["partitions", "mounts", "holders", "ntfs", "tpm"]);
        assert!(!cs[1].ok && cs[2].ok && !cs[3].ok && cs[4].ok);
    }

    #[test]
    fn an_exited_process_is_not_an_error() {
        // Reading /proc/<pid>/fd of a process that just exited gives ENOENT or ESRCH.
        assert!(vanished(&std::io::Error::from_raw_os_error(libc::ESRCH)));
        assert!(vanished(&std::io::Error::from_raw_os_error(libc::ENOENT)));
        assert!(!vanished(&std::io::Error::from_raw_os_error(libc::EACCES)));
    }

    #[test]
    fn an_open_nvme_block_device_refuses() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_disk(d.path());
        let other = std::process::id() + 1;
        fs::create_dir_all(d.path().join(format!("proc/{other}/fd"))).unwrap();
        std::os::unix::fs::symlink("/dev/nvme0n1p4", d.path().join(format!("proc/{other}/fd/7"))).unwrap();
        let cs = preflight_checks(&p, PCI);
        let h = cs.iter().find(|c| c.name == "holders").unwrap();
        assert!(!h.ok && h.detail.contains("nvme0n1p4") && h.detail.contains(&other.to_string()), "{h:?}");
        assert!(preflight_with(&p, PCI).is_err());
    }

    #[test]
    fn a_stacked_device_on_the_disk_refuses() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_disk(d.path());
        preflight_with(&p, PCI).unwrap();
        let ns = d.path().join(format!("sys/bus/pci/devices/{PCI}/nvme/nvme0/nvme0n1"));
        fs::create_dir_all(ns.join("nvme0n1p3/holders/dm-0")).unwrap();
        let cs = preflight_checks(&p, PCI);
        let h = cs.iter().find(|c| c.name == "holders").unwrap();
        assert!(!h.ok && h.detail.contains("dm-0") && h.detail.contains("nvme0n1p3"), "{h:?}");
        // A whole-disk holder (e.g. a loop or md on nvme0n1) too.
        fs::remove_dir(ns.join("nvme0n1p3/holders/dm-0")).unwrap();
        fs::create_dir_all(ns.join("holders/md127")).unwrap();
        assert!(preflight_with(&p, PCI).unwrap_err().to_string().contains("md127"));
        // No holders directory at all: cannot verify, so refuse.
        fs::remove_dir_all(ns.join("holders")).unwrap();
        assert!(preflight_with(&p, PCI).is_err());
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
        let e = bind_vfio_with(&ops, "0a:00.0").unwrap_err().to_string();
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
        let f = Fake::new(&[("0000:0a:00.0", "nvme"), ("0000:05:00.0", "iwlwifi")], &[]);
        let r = bind_all(&f, &["0000:0a:00.0".into(), "0000:05:00.0".into()]).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(f.drv("0000:0a:00.0").as_deref(), Some("vfio-pci"));
        assert_eq!(f.drv("0000:05:00.0").as_deref(), Some("vfio-pci"));
        unbind_all(&f, &["0000:0a:00.0".into(), "0000:05:00.0".into()]).unwrap();
        assert_eq!(f.drv("0000:0a:00.0").as_deref(), Some("nvme"));
        assert_eq!(f.drv("0000:05:00.0").as_deref(), Some("iwlwifi"));
    }

    #[test]
    fn bind_rolls_back_on_failure() {
        let f = Fake::new(&[("0000:0a:00.0", "nvme"), ("0000:05:00.0", "iwlwifi")], &["0000:05:00.0"]);
        let e = bind_all(&f, &["0000:0a:00.0".into(), "0000:05:00.0".into()]).unwrap_err().to_string();
        assert!(e.contains("0000:05:00.0"), "{e}");
        assert_eq!(f.drv("0000:0a:00.0").as_deref(), Some("nvme"), "NVMe must return to nvme");
        assert_eq!(f.drv("0000:05:00.0").as_deref(), Some("iwlwifi"), "failed device restored too");
        assert_eq!(f.state.borrow()["0000:0a:00.0"].1, None, "override cleared");
    }

    /// Real ntfsprogs on real NTFS images (made with mkntfs/ntfscp/ntfsfix in a tempdir; never a device).
    /// Skipped when the tools are not on PATH.
    #[test]
    fn real_tools_on_images() {
        let have = |t: &str| Command::new(t).arg("--version").output().is_ok();
        if !["mkntfs", "ntfscp", "ntfsfix", "ntfscat", "ntfsinfo"].iter().all(|t| have(t)) {
            eprintln!("SKIP real_tools_on_images: ntfsprogs not on PATH");
            return;
        }
        let run = |c: &str, a: &[&str]| {
            let o = Command::new(c).args(a).output().unwrap();
            assert!(o.status.success(), "{c} {a:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        let d = tempfile::tempdir().unwrap();
        let mut p = fake_disk(d.path());
        p.ntfscat = "ntfscat".into();
        p.ntfsinfo = "ntfsinfo".into();
        let img = d.path().join("dev/nvme0n1p3");
        let fresh = |img: &Path| {
            let f = fs::File::create(img).unwrap();
            f.set_len(16 << 20).unwrap();
            run("mkntfs", &["-F", "-f", "-q", img.to_str().unwrap()]);
        };
        let put = |img: &Path, bytes: &[u8]| {
            let src = img.with_extension("src");
            fs::write(&src, bytes).unwrap();
            run("ntfscp", &["-f", img.to_str().unwrap(), src.to_str().unwrap(), "hiberfil.sys"]);
        };
        fresh(&img);
        preflight_with(&p, PCI).expect("fresh volume, no hiberfil.sys");
        put(&img, &[0u8; 8192]);
        preflight_with(&p, PCI).expect("zeroed hiberfil.sys");
        fresh(&img);
        put(&img, b"hibrXXXXXXXXXXXX");
        assert!(preflight_with(&p, PCI).unwrap_err().to_string().contains("hibernated"));
        fresh(&img);
        put(&img, b"WAKEXXXXXXXXXXXX");
        assert!(preflight_with(&p, PCI).unwrap_err().to_string().contains("hibernated"));
        fresh(&img);
        run("ntfsfix", &[img.to_str().unwrap()]); // schedules a check: sets the dirty flag
        let e = preflight_with(&p, PCI).unwrap_err().to_string();
        assert!(e.contains("dirty"), "{e}");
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
