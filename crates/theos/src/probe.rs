//! System probes. Pure parsers take `&str` so they can be unit-tested;
//! thin wrappers read the real files.

use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;

fn read(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

/// FS_IOC_GETFLAGS / FS_APPEND_FL, from <linux/fs.h>. Checked directly via
/// ioctl rather than by shelling out to `lsattr`, so it works regardless of
/// which PATH the caller has.
const FS_IOC_GETFLAGS: libc::c_ulong = 0x80086601;
const FS_APPEND_FL: libc::c_long = 0x00000020;

/// Whether a file has the append-only attribute set. `None` if the file
/// doesn't exist or the filesystem doesn't support the attribute.
pub fn is_append_only(path: &std::path::Path) -> Option<bool> {
    use std::os::unix::io::AsRawFd;
    let f = fs::File::open(path).ok()?;
    let mut flags: libc::c_long = 0;
    let r = unsafe { libc::ioctl(f.as_raw_fd(), FS_IOC_GETFLAGS, &mut flags) };
    (r == 0).then_some(flags & FS_APPEND_FL != 0)
}

// ───────────────────────────── CPU ─────────────────────────────

/// (busy, total) jiffies for the aggregate CPU and each core.
#[derive(Clone, Debug, Default)]
pub struct CpuTimes {
    pub all: (u64, u64),
    pub cores: Vec<(u64, u64)>,
}

pub fn parse_proc_stat(s: &str) -> CpuTimes {
    let mut out = CpuTimes::default();
    for line in s.lines() {
        if !line.starts_with("cpu") {
            continue;
        }
        let mut it = line.split_whitespace();
        let name = it.next().unwrap_or("");
        let v: Vec<u64> = it.filter_map(|x| x.parse().ok()).collect();
        if v.len() < 4 {
            continue;
        }
        // user nice system idle iowait irq softirq steal (guest is included in user)
        let idle = v[3] + v.get(4).copied().unwrap_or(0);
        let total: u64 = v.iter().take(8).sum();
        let pair = (total - idle, total);
        if name == "cpu" {
            out.all = pair;
        } else {
            out.cores.push(pair);
        }
    }
    out
}

pub fn cpu_times() -> CpuTimes {
    parse_proc_stat(&read("/proc/stat"))
}

/// Percent busy between two samples.
pub fn pct(a: (u64, u64), b: (u64, u64)) -> f64 {
    let busy = b.0.saturating_sub(a.0) as f64;
    let total = b.1.saturating_sub(a.1) as f64;
    if total <= 0.0 { 0.0 } else { (busy / total * 1000.0).round() / 10.0 }
}

pub fn cpu_model() -> String {
    read("/proc/cpuinfo")
        .lines()
        .find(|l| l.starts_with("model name"))
        .and_then(|l| l.split(':').nth(1))
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// CPU temperature from hwmon (k10temp on AMD: Tctl), in °C.
pub fn cpu_temp() -> Option<f64> {
    let dir = fs::read_dir("/sys/class/hwmon").ok()?;
    for e in dir.flatten() {
        let name = fs::read_to_string(e.path().join("name")).unwrap_or_default();
        if matches!(name.trim(), "k10temp" | "coretemp" | "zenpower") {
            let t = fs::read_to_string(e.path().join("temp1_input")).ok()?;
            return t.trim().parse::<f64>().ok().map(|m| m / 1000.0);
        }
    }
    None
}

// ──────────────────────────── memory ────────────────────────────

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Mem {
    pub total_mb: u64,
    pub available_mb: u64,
    pub used_mb: u64,
    pub swap_total_mb: u64,
    pub swap_used_mb: u64,
}

pub fn parse_meminfo(s: &str) -> Mem {
    let mut kv = HashMap::new();
    for line in s.lines() {
        let mut it = line.split_whitespace();
        if let (Some(k), Some(v)) = (it.next(), it.next()) {
            kv.insert(k.trim_end_matches(':'), v.parse::<u64>().unwrap_or(0) / 1024);
        }
    }
    let g = |k: &str| kv.get(k).copied().unwrap_or(0);
    Mem {
        total_mb: g("MemTotal"),
        available_mb: g("MemAvailable"),
        used_mb: g("MemTotal").saturating_sub(g("MemAvailable")),
        swap_total_mb: g("SwapTotal"),
        swap_used_mb: g("SwapTotal").saturating_sub(g("SwapFree")),
    }
}

pub fn mem() -> Mem {
    parse_meminfo(&read("/proc/meminfo"))
}

// ──────────────────────────── network ────────────────────────────

/// iface → (rx_bytes, tx_bytes). Loopback excluded.
pub fn parse_net_dev(s: &str) -> Vec<(String, u64, u64)> {
    s.lines()
        .skip(2)
        .filter_map(|l| {
            let (name, rest) = l.split_once(':')?;
            let name = name.trim();
            if name == "lo" {
                return None;
            }
            let v: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            Some((name.to_string(), *v.first()?, *v.get(8)?))
        })
        .collect()
}

pub fn net_dev() -> Vec<(String, u64, u64)> {
    parse_net_dev(&read("/proc/net/dev"))
}

// ───────────────────────────── disks ─────────────────────────────

/// Whole-disk name → (sectors_read, sectors_written). Partitions are skipped
/// by checking for /sys/block/<name>.
pub fn parse_diskstats(s: &str, is_disk: impl Fn(&str) -> bool) -> Vec<(String, u64, u64)> {
    s.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let name = *f.get(2)?;
            if !is_disk(name) || name.starts_with("loop") || name.starts_with("ram") {
                return None;
            }
            Some((name.to_string(), f.get(5)?.parse().ok()?, f.get(9)?.parse().ok()?))
        })
        .collect()
}

pub fn diskstats() -> Vec<(String, u64, u64)> {
    parse_diskstats(&read("/proc/diskstats"), |n| {
        std::path::Path::new(&format!("/sys/block/{n}")).exists()
    })
}

const REAL_FS: &[&str] = &["ext4", "btrfs", "xfs", "vfat", "f2fs", "zfs", "ntfs3", "exfat", "bcachefs"];

pub fn filesystems() -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    let mut out = vec![];
    for line in read("/proc/mounts").lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 3 || !REAL_FS.contains(&f[2]) || !seen.insert(f[0].to_string()) {
            continue;
        }
        let mount = f[1].replace("\\040", " ");
        let Ok(c) = std::ffi::CString::new(mount.clone()) else { continue };
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            continue;
        }
        let bs = st.f_frsize as u64;
        let total = st.f_blocks as u64 * bs / 1_048_576;
        let free = st.f_bavail as u64 * bs / 1_048_576;
        out.push(json!({"device": f[0], "mount": mount, "fs": f[2],
                        "total_mb": total, "free_mb": free, "used_mb": total.saturating_sub(free)}));
    }
    out
}

// ─────────────────────────── processes ───────────────────────────

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Proc {
    pub pid: i32,
    pub ppid: i32,
    pub uid: u32,
    pub user: String,
    pub name: String,
    pub state: String,
    pub threads: u64,
    pub rss_mb: f64,
    pub cpu_pct: f64,
    pub cmd: String,
    #[serde(skip)]
    pub ticks: u64,
}

/// Parse /proc/<pid>/stat. The comm field may contain spaces and parens, so
/// split on the *last* ')'.
pub fn parse_pid_stat(s: &str) -> Option<Proc> {
    let open = s.find('(')?;
    let close = s.rfind(')')?;
    let pid = s[..open].trim().parse().ok()?;
    let name = s[open + 1..close].to_string();
    let f: Vec<&str> = s[close + 1..].split_whitespace().collect();
    // f[0]=state f[1]=ppid ... f[11]=utime f[12]=stime ... f[17]=num_threads ... f[21]=rss(pages)
    let page_kb = 4.0; // x86-64 and aarch64 Linux default
    Some(Proc {
        pid,
        ppid: f.get(1)?.parse().ok()?,
        name,
        state: f.first()?.to_string(),
        ticks: f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?,
        threads: f.get(17)?.parse().ok()?,
        rss_mb: (f.get(21)?.parse::<f64>().ok()? * page_kb / 1024.0 * 10.0).round() / 10.0,
        ..Default::default()
    })
}

pub fn users() -> HashMap<u32, String> {
    read("/etc/passwd")
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            Some((f.get(2)?.parse().ok()?, f.first()?.to_string()))
        })
        .collect()
}

pub fn read_proc(pid: i32, users: &HashMap<u32, String>) -> Option<Proc> {
    let mut p = parse_pid_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?;
    let status = read(&format!("/proc/{pid}/status"));
    p.uid = status
        .lines()
        .find(|l| l.starts_with("Uid:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|u| u.parse().ok())
        .unwrap_or(0);
    p.user = users.get(&p.uid).cloned().unwrap_or_else(|| p.uid.to_string());
    let cmd = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    p.cmd = String::from_utf8_lossy(&cmd).replace('\0', " ").trim().to_string();
    if p.cmd.is_empty() {
        p.cmd = format!("[{}]", p.name);
    }
    Some(p)
}

pub fn pids() -> Vec<i32> {
    fs::read_dir("/proc")
        .map(|d| d.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect())
        .unwrap_or_default()
}

/// Samples processes twice-over-time to compute CPU%. Keep one around and
/// call `sample()` periodically.
#[derive(Default)]
pub struct ProcSampler {
    prev: HashMap<i32, u64>,
    prev_total: u64,
    users: HashMap<u32, String>,
}

impl ProcSampler {
    pub fn sample(&mut self) -> Vec<Proc> {
        if self.users.is_empty() {
            self.users = users();
        }
        let total = cpu_times().all.1;
        let ncpu = cpu_times().cores.len().max(1) as f64;
        let dt = total.saturating_sub(self.prev_total) as f64;
        let mut out = vec![];
        let mut next = HashMap::new();
        for pid in pids() {
            if let Some(mut p) = read_proc(pid, &self.users) {
                if let Some(prev) = self.prev.get(&pid) {
                    if dt > 0.0 {
                        // total jiffies are summed across cores; scale to "% of one core".
                        p.cpu_pct = ((p.ticks.saturating_sub(*prev)) as f64 / dt * ncpu * 1000.0).round() / 10.0;
                    }
                }
                next.insert(pid, p.ticks);
                out.push(p);
            }
        }
        self.prev = next;
        self.prev_total = total;
        out
    }
}

// ───────────────────────────── GPU ─────────────────────────────

/// NVIDIA GPUs via NVML. Holds the library handle; `None` when there is no
/// NVIDIA driver (e.g. a dev VM).
pub struct Gpu {
    nvml: nvml_wrapper::Nvml,
}

impl Gpu {
    pub fn open() -> Option<Self> {
        // NixOS puts driver libraries under /run/opengl-driver/lib.
        for p in ["libnvidia-ml.so.1", "/run/opengl-driver/lib/libnvidia-ml.so.1"] {
            if let Ok(nvml) = nvml_wrapper::Nvml::builder().lib_path(std::ffi::OsStr::new(p)).init() {
                return Some(Gpu { nvml });
            }
        }
        None
    }

    pub fn read(&self) -> Vec<Value> {
        use nvml_wrapper::enum_wrappers::device::{Clock, TemperatureSensor};
        let n = self.nvml.device_count().unwrap_or(0);
        (0..n)
            .filter_map(|i| {
                let d = self.nvml.device_by_index(i).ok()?;
                let util = d.utilization_rates().ok();
                let mem = d.memory_info().ok();
                let procs: Vec<Value> = d
                    .running_graphics_processes()
                    .unwrap_or_default()
                    .into_iter()
                    .chain(d.running_compute_processes().unwrap_or_default())
                    .map(|p| {
                        let vram = match p.used_gpu_memory {
                            nvml_wrapper::enums::device::UsedGpuMemory::Used(b) => b / 1_048_576,
                            _ => 0,
                        };
                        json!({"pid": p.pid, "vram_mb": vram})
                    })
                    .collect();
                Some(json!({
                    "index": i,
                    "name": d.name().unwrap_or_default(),
                    "util_pct": util.as_ref().map(|u| u.gpu),
                    "mem_util_pct": util.as_ref().map(|u| u.memory),
                    "vram_total_mb": mem.as_ref().map(|m| m.total / 1_048_576),
                    "vram_used_mb": mem.as_ref().map(|m| m.used / 1_048_576),
                    "temp_c": d.temperature(TemperatureSensor::Gpu).ok(),
                    "power_w": d.power_usage().ok().map(|mw| (mw as f64 / 100.0).round() / 10.0),
                    "power_limit_w": d.enforced_power_limit().ok().map(|mw| mw / 1000),
                    "fan_pct": d.fan_speed(0).ok(),
                    "clock_mhz": d.clock_info(Clock::Graphics).ok(),
                    "mem_clock_mhz": d.clock_info(Clock::Memory).ok(),
                    "driver": self.nvml.sys_driver_version().ok(),
                    "processes": procs,
                }))
            })
            .collect()
    }
}

// ───────────────────────────── host ─────────────────────────────

pub fn host() -> Value {
    let uptime = read("/proc/uptime").split_whitespace().next().and_then(|s| s.parse::<f64>().ok());
    let load: Vec<f64> = read("/proc/loadavg").split_whitespace().take(3).filter_map(|s| s.parse().ok()).collect();
    json!({
        "hostname": read("/proc/sys/kernel/hostname").trim(),
        "kernel": read("/proc/sys/kernel/osrelease").trim(),
        "uptime_s": uptime.map(|u| u as u64),
        "load": load,
        "nixos_generation": nixos_generation(),
    })
}

/// Current NixOS system generation number, if this is NixOS.
pub fn nixos_generation() -> Option<u64> {
    let link = fs::read_link("/nix/var/nix/profiles/system").ok()?;
    parse_generation(link.to_str()?)
}

pub fn parse_generation(link: &str) -> Option<u64> {
    link.strip_prefix("system-")?.strip_suffix("-link")?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_stat() {
        let s = "cpu  100 0 50 800 50 0 0 0 0 0\ncpu0 60 0 20 400 20 0 0 0 0 0\ncpu1 40 0 30 400 30 0 0 0 0 0\nintr 1";
        let t = parse_proc_stat(s);
        assert_eq!(t.all, (150, 1000));
        assert_eq!(t.cores.len(), 2);
        assert_eq!(pct((0, 0), (150, 1000)), 15.0);
        assert_eq!(pct((10, 10), (10, 10)), 0.0);
    }

    #[test]
    fn meminfo() {
        let m = parse_meminfo("MemTotal: 32768000 kB\nMemAvailable: 16384000 kB\nSwapTotal: 1024 kB\nSwapFree: 0 kB\n");
        assert_eq!(m.total_mb, 32000);
        assert_eq!(m.used_mb, 16000);
        assert_eq!(m.swap_used_mb, 1);
    }

    #[test]
    fn pid_stat_with_weird_comm() {
        let s = "1234 (Web (Content) x) S 1 1234 1234 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 7 0 100 1000000 2560 18446744073709551615";
        let p = parse_pid_stat(s).unwrap();
        assert_eq!(p.pid, 1234);
        assert_eq!(p.name, "Web (Content) x");
        assert_eq!(p.ppid, 1);
        assert_eq!(p.ticks, 300);
        assert_eq!(p.threads, 7);
        assert_eq!(p.rss_mb, 10.0);
    }

    #[test]
    fn net_dev() {
        let s = "Inter-|...\n face |...\n    lo: 100 1 0 0 0 0 0 0 100 1 0 0 0 0 0 0\n  eth0: 2000 10 0 0 0 0 0 0 3000 20 0 0 0 0 0 0\n";
        assert_eq!(parse_net_dev(s), vec![("eth0".to_string(), 2000, 3000)]);
    }

    #[test]
    fn diskstats() {
        let s = " 259 0 nvme0n1 100 0 4000 0 50 0 8000 0 0 0 0\n 259 1 nvme0n1p1 1 0 2 0 1 0 2 0 0 0 0\n";
        let d = parse_diskstats(s, |n| n == "nvme0n1");
        assert_eq!(d, vec![("nvme0n1".to_string(), 4000, 8000)]);
    }

    #[test]
    fn generation() {
        assert_eq!(parse_generation("system-42-link"), Some(42));
        assert_eq!(parse_generation("garbage"), None);
    }

    #[test]
    fn live_probes_dont_panic() {
        let _ = host();
        let _ = filesystems();
        let mut s = ProcSampler::default();
        let first = s.sample();
        assert!(first.iter().any(|p| p.pid == std::process::id() as i32));
    }

    #[test]
    fn append_only_flag_via_ioctl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"x").unwrap();
        // Freshly created file: not append-only (unless the test tmpfs doesn't
        // support chattr at all, in which case this is None, also acceptable).
        assert_ne!(is_append_only(&path), Some(true));
        let had_chattr = std::process::Command::new("chattr").arg("+a").arg(&path).status().map(|s| s.success()).unwrap_or(false);
        if had_chattr {
            assert_eq!(is_append_only(&path), Some(true));
            let _ = std::process::Command::new("chattr").arg("-a").arg(&path).status();
        }
        assert_eq!(is_append_only(&dir.path().join("missing")), None);
    }
}
