//! The MEMORY page's physical RAM map (`GET /api/memmap`).
//!
//! Every 2 MiB block of physical address space, classified from
//! /proc/kpageflags (one 64-bit flag word per 4 KiB page; root only, and
//! theosd runs as root). Holes in the address space (the PCI window below
//! 4 GiB, firmware areas) come from /proc/iomem's "System RAM" ranges.
//!
//! A full scan costs ~0.3 s of kernel time on 32 GiB, so it only runs while
//! a page asks for it, and at most every `MIN_INTERVAL`; concurrent viewers
//! share one result.

use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 4 KiB pages per block: 2 MiB.
pub const BLOCK_PAGES: u64 = 512;
const MIN_INTERVAL: Duration = Duration::from_secs(3);

/// Block categories, in the order the page's legend lists them. The page
/// gets one letter per block (see `LETTERS`).
pub const CATEGORIES: [&str; 8] = ["hole", "free", "apps", "cache", "kernel", "pagetables", "hugepages", "reserved"];
const LETTERS: &[u8; 8] = b"-fackphr";
const HOLE: usize = 0;

// /proc/kpageflags bits (Documentation/admin-guide/mm/pagemap.rst).
const KPF_LRU: u64 = 1 << 5;
const KPF_SLAB: u64 = 1 << 7;
const KPF_BUDDY: u64 = 1 << 10;
const KPF_ANON: u64 = 1 << 12;
const KPF_SWAPBACKED: u64 = 1 << 14;
const KPF_HUGE: u64 = 1 << 17;
const KPF_NOPAGE: u64 = 1 << 20;
const KPF_THP: u64 = 1 << 22;
const KPF_OFFLINE: u64 = 1 << 23;
const KPF_PGTABLE: u64 = 1 << 26;
const KPF_RESERVED: u64 = 1 << 32;

/// Category index for one page's flags.
pub fn classify(f: u64) -> usize {
    if f & (KPF_NOPAGE | KPF_OFFLINE) != 0 {
        HOLE
    } else if f & KPF_HUGE != 0 {
        6 // hugetlbfs: e.g. a VM's RAM
    } else if f & KPF_BUDDY != 0 {
        1
    } else if f & KPF_RESERVED != 0 {
        7
    } else if f & KPF_PGTABLE != 0 {
        5
    } else if f & KPF_SLAB != 0 {
        4
    } else if f & (KPF_ANON | KPF_SWAPBACKED | KPF_THP) != 0 {
        2 // process memory, tmpfs/shm
    } else if f & KPF_LRU != 0 {
        3 // file cache
    } else {
        4 // no LRU/anon flags: drivers, vmalloc, GPU buffers, …
    }
}

/// "System RAM" page-frame ranges `[start, end)` from /proc/iomem (top-level
/// lines only; nested lines are kernel code/data inside RAM).
pub fn ram_ranges(iomem: &str) -> Vec<(u64, u64)> {
    iomem.lines()
        .filter(|l| !l.starts_with(' '))
        .filter_map(|l| {
            let (range, name) = l.split_once(" : ")?;
            if name.trim() != "System RAM" {
                return None;
            }
            let (a, b) = range.split_once('-')?;
            let (a, b) = (u64::from_str_radix(a.trim(), 16).ok()?, u64::from_str_radix(b.trim(), 16).ok()?);
            (b > a).then_some((a >> 12, (b >> 12) + 1))
        })
        .collect()
}

/// Dominant category of each block, given per-page categories.
pub fn dominant(counts: &[u32; 8]) -> usize {
    // Ties and empty blocks fall to the earliest category (hole).
    (0..8).max_by_key(|&i| (counts[i], std::cmp::Reverse(i))).unwrap_or(HOLE)
}

fn scan() -> anyhow::Result<Value> {
    let t0 = Instant::now();
    let ranges = ram_ranges(&std::fs::read_to_string("/proc/iomem")?);
    anyhow::ensure!(!ranges.is_empty(), "no System RAM in /proc/iomem (not root?)");
    let max_pfn = ranges.iter().map(|r| r.1).max().unwrap_or(0);
    let nblocks = max_pfn.div_ceil(BLOCK_PAGES) as usize;
    let mut counts = vec![[0u32; 8]; nblocks];
    // Everything starts as hole; RAM ranges overwrite their pages.
    for (b, c) in counts.iter_mut().enumerate() {
        let start = b as u64 * BLOCK_PAGES;
        c[HOLE] = (max_pfn.saturating_sub(start)).min(BLOCK_PAGES) as u32;
    }
    let mut totals = [0u64; 8];
    let mut f = std::fs::File::open("/proc/kpageflags")?;
    let mut buf = vec![0u8; 8 * 65536];
    for &(start, end) in &ranges {
        f.seek(SeekFrom::Start(start * 8))?;
        let mut pfn = start;
        while pfn < end {
            let n = ((end - pfn) as usize).min(65536);
            f.read_exact(&mut buf[..n * 8])?;
            for (i, w) in buf[..n * 8].chunks_exact(8).enumerate() {
                let cat = classify(u64::from_ne_bytes(w.try_into().unwrap()));
                let p = pfn + i as u64;
                let c = &mut counts[(p / BLOCK_PAGES) as usize];
                c[HOLE] -= 1;
                c[cat] += 1;
                totals[cat] += 1;
            }
            pfn += n as u64;
        }
    }
    let map: String = counts.iter().map(|c| LETTERS[dominant(c)] as char).collect();
    let mb = |pages: u64| pages * 4 / 1024;
    Ok(json!({
        "block_mb": BLOCK_PAGES * 4 / 1024,
        "blocks": nblocks,
        "map": map,
        "letters": std::str::from_utf8(LETTERS).unwrap(),
        "categories": CATEGORIES,
        "totals_mb": CATEGORIES.iter().zip(totals).map(|(n, p)| (n.to_string(), json!(mb(p)))).collect::<serde_json::Map<_, _>>(),
        "ram_mb": mb(ranges.iter().map(|r| r.1 - r.0).sum()),
        "top": top_processes(&std::path::Path::new("/proc"), 10),
        "scan_ms": t0.elapsed().as_millis() as u64,
        "ts": crate::event::now_ts(),
    }))
}

/// Resident memory grouped by command name (RSS; shared pages count once
/// per process), largest first.
pub fn top_processes(proc_root: &std::path::Path, n: usize) -> Vec<Value> {
    let mut by: std::collections::HashMap<String, (u64, u32)> = Default::default();
    for e in std::fs::read_dir(proc_root).into_iter().flatten().flatten() {
        if !e.file_name().to_str().is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit())) {
            continue;
        }
        let Ok(statm) = std::fs::read_to_string(e.path().join("statm")) else { continue };
        let Some(rss) = statm.split_whitespace().nth(1).and_then(|x| x.parse::<u64>().ok()) else { continue };
        if rss == 0 {
            continue; // kernel threads
        }
        let ent = by.entry(display_name(&e.path())).or_default();
        ent.0 += rss;
        ent.1 += 1;
    }
    let mut v: Vec<(String, (u64, u32))> = by.into_iter().collect();
    v.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
    v.into_iter().take(n).map(|(name, (pages, count))| json!({"name": name, "rss_mb": pages * 4 / 1024, "procs": count})).collect()
}

/// A process's name for people: the program file from argv[0] (`comm` is
/// cut at 15 characters), without Nix's wrapper decoration
/// (".Hyprland-wrapped" → "Hyprland").
pub fn display_name(proc_dir: &std::path::Path) -> String {
    let argv0 = std::fs::read(proc_dir.join("cmdline")).ok()
        .and_then(|c| c.split(|b| *b == 0).next().map(|a| String::from_utf8_lossy(a).into_owned()))
        .unwrap_or_default();
    // Some programs (Chromium) rewrite their command line into one
    // space-separated string: take the first word, then its file name.
    let base = argv0.split_whitespace().next().unwrap_or("").rsplit('/').next().unwrap_or("").to_string();
    let name = if base.is_empty() {
        std::fs::read_to_string(proc_dir.join("comm")).unwrap_or_default().trim().to_string()
    } else {
        base
    };
    let unwrapped = name.strip_prefix('.').and_then(|n| n.strip_suffix("-wrapped")).unwrap_or(&name);
    unwrapped.to_string()
}

static CACHE: Mutex<Option<(Instant, Value)>> = Mutex::new(None);

/// The latest scan, rescanning if it's older than `MIN_INTERVAL`. Blocking.
pub fn cached() -> Value {
    let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((t, v)) = g.as_ref() {
        if t.elapsed() < MIN_INTERVAL {
            return v.clone();
        }
    }
    let v = scan().unwrap_or_else(|e| json!({"error": format!("{e:#}")}));
    *g = Some((Instant::now(), v.clone()));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_pages() {
        assert_eq!(CATEGORIES[classify(KPF_NOPAGE)], "hole");
        assert_eq!(CATEGORIES[classify(KPF_BUDDY)], "free");
        assert_eq!(CATEGORIES[classify(KPF_ANON | KPF_LRU)], "apps");
        assert_eq!(CATEGORIES[classify(KPF_LRU)], "cache");
        assert_eq!(CATEGORIES[classify(KPF_SLAB)], "kernel");
        assert_eq!(CATEGORIES[classify(0)], "kernel");
        assert_eq!(CATEGORIES[classify(KPF_PGTABLE)], "pagetables");
        assert_eq!(CATEGORIES[classify(KPF_HUGE | KPF_ANON)], "hugepages");
        assert_eq!(CATEGORIES[classify(KPF_RESERVED)], "reserved");
    }

    #[test]
    fn parses_iomem() {
        let s = "00000000-00000fff : Reserved\n00001000-0009ffff : System RAM\n00100000-09afefff : System RAM\n  01000000-01ffffff : Kernel code\n100000000-83de7ffff : System RAM\n";
        assert_eq!(ram_ranges(s), vec![(1, 0xa0), (0x100, 0x9aff), (0x100000, 0x83de80)]);
        // Unprivileged readers see zeros: ranges collapse and are dropped.
        assert!(ram_ranges("00000000-00000000 : System RAM\n").is_empty());
    }

    #[test]
    fn dominant_category() {
        let mut c = [0u32; 8];
        assert_eq!(dominant(&c), 0);
        c[1] = 100;
        c[2] = 412;
        assert_eq!(dominant(&c), 2);
        c[3] = 412;
        assert_eq!(dominant(&c), 2); // tie: earlier wins
    }

    #[test]
    fn groups_processes() {
        let d = tempfile::tempdir().unwrap();
        for (pid, comm, argv0, rss) in [
            ("1", "a", "/usr/bin/a", 256),
            ("2", "a", "a", 256),
            ("3", ".claude-wrappe", "/nix/store/x/bin/.claude-wrapped", 1024),
            ("4", "kthread", "", 0),
            ("5", "chromium", "/nix/store/y/chromium --type=renderer --user-data-dir=/run/user/1000/theos-cockpit-mind", 128),
        ] {
            let p = d.path().join(pid);
            std::fs::create_dir(&p).unwrap();
            std::fs::write(p.join("statm"), format!("9999 {rss} 0 0 0 0 0")).unwrap();
            std::fs::write(p.join("comm"), format!("{comm}\n")).unwrap();
            std::fs::write(p.join("cmdline"), format!("{argv0}\0--flag\0")).unwrap();
        }
        let t = top_processes(d.path(), 10);
        assert_eq!(t[0]["name"], "claude");
        assert_eq!(t[0]["rss_mb"], 4);
        assert_eq!(t[1]["name"], "a");
        assert_eq!(t[1]["procs"], 2);
        assert_eq!(t[2]["name"], "chromium");
        assert_eq!(t.len(), 3);
    }
}
