//! Process memory: maps, read, write, find.
//!
//! Reads use process_vm_readv (fast, no ptrace stop). Writes go through
//! /proc/<pid>/mem, which (as root) can also patch read-only pages such as
//! code. Every write is read back and reported to the bus with before/after.

use super::Out;
use crate::client::emit;
use crate::event::Event;
use anyhow::{anyhow, bail, Context, Result};
use clap::Subcommand;
use serde::Serialize;
use serde_json::{json, Value};
use std::os::unix::fs::FileExt;

#[derive(Subcommand)]
pub enum MemCmd {
    /// Memory regions of a process.
    Maps {
        pid: i32,
        /// Only regions whose path contains this (e.g. "heap", "libc", the exe name).
        #[arg(short, long)]
        filter: Option<String>,
    },
    /// Read bytes. ADDR is hex (0x…) or decimal.
    Read {
        pid: i32,
        addr: String,
        len: usize,
        /// Decode as: hex | str | u8 | u16 | u32 | u64 | i32 | i64 | f32 | f64
        #[arg(long = "as", default_value = "hex")]
        ty: String,
    },
    /// Write a value. VALUE is interpreted per --as (hex bytes by default).
    Write {
        pid: i32,
        addr: String,
        value: String,
        #[arg(long = "as", default_value = "hex")]
        ty: String,
    },
    /// Search readable memory for a value.
    Find {
        pid: i32,
        value: String,
        #[arg(long = "as", default_value = "str")]
        ty: String,
        /// Only writable regions (where live data such as game state lives).
        #[arg(short, long)]
        writable: bool,
        #[arg(long, default_value_t = 100)]
        max: usize,
    },
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Region {
    #[serde(serialize_with = "hex_ser")]
    pub start: u64,
    #[serde(serialize_with = "hex_ser")]
    pub end: u64,
    pub size: u64,
    pub perms: String,
    pub path: String,
}

fn hex_ser<S: serde::Serializer>(v: &u64, s: S) -> std::result::Result<S::Ok, S::Error> {
    s.serialize_str(&format!("{v:#x}"))
}

pub fn parse_maps(s: &str) -> Vec<Region> {
    s.lines()
        .filter_map(|l| {
            // 5 whitespace-separated fields, then the path (which may contain spaces).
            let mut rest = l;
            let mut f = Vec::with_capacity(5);
            for _ in 0..5 {
                rest = rest.trim_start();
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                f.push(&rest[..end]);
                rest = &rest[end..];
            }
            let (a, b) = f[0].split_once('-')?;
            let start = u64::from_str_radix(a, 16).ok()?;
            let end = u64::from_str_radix(b, 16).ok()?;
            Some(Region { start, end, size: end - start, perms: f[1].to_string(), path: rest.trim().to_string() })
        })
        .collect()
}

pub fn read_maps(pid: i32) -> Result<Vec<Region>> {
    Ok(parse_maps(&std::fs::read_to_string(format!("/proc/{pid}/maps")).with_context(|| format!("read maps of {pid}"))?))
}

pub fn parse_addr(s: &str) -> Result<u64> {
    let t = s.trim();
    match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(h) => u64::from_str_radix(h, 16),
        None => t.parse(),
    }
    .map_err(|_| anyhow!("bad address {s:?} (use 0x… hex or decimal)"))
}

/// Encode a value to bytes (little-endian for numbers).
pub fn encode(value: &str, ty: &str) -> Result<Vec<u8>> {
    let v = value.trim();
    Ok(match ty {
        "hex" => {
            let h: String = v.trim_start_matches("0x").chars().filter(|c| !c.is_whitespace()).collect();
            if h.len() % 2 != 0 {
                bail!("hex needs an even number of digits");
            }
            (0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16)).collect::<Result<_, _>>()?
        }
        "str" => v.as_bytes().to_vec(),
        "u8" => vec![v.parse::<u8>()?],
        "u16" => v.parse::<u16>()?.to_le_bytes().to_vec(),
        "u32" => v.parse::<u32>()?.to_le_bytes().to_vec(),
        "u64" => v.parse::<u64>()?.to_le_bytes().to_vec(),
        "i32" => v.parse::<i32>()?.to_le_bytes().to_vec(),
        "i64" => v.parse::<i64>()?.to_le_bytes().to_vec(),
        "f32" => v.parse::<f32>()?.to_le_bytes().to_vec(),
        "f64" => v.parse::<f64>()?.to_le_bytes().to_vec(),
        other => bail!("unknown type {other}"),
    })
}

/// Decode bytes into a JSON view.
pub fn decode(b: &[u8], ty: &str) -> Value {
    macro_rules! nums {
        ($t:ty, $n:expr) => {
            json!(b.chunks_exact($n).map(|c| <$t>::from_le_bytes(c.try_into().unwrap())).collect::<Vec<_>>())
        };
    }
    match ty {
        "str" => json!(String::from_utf8_lossy(b.split(|x| *x == 0).next().unwrap_or(b))),
        "u8" => json!(b),
        "u16" => nums!(u16, 2),
        "u32" => nums!(u32, 4),
        "u64" => nums!(u64, 8),
        "i32" => nums!(i32, 4),
        "i64" => nums!(i64, 8),
        "f32" => nums!(f32, 4),
        "f64" => nums!(f64, 8),
        _ => json!(hex(b)),
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" ")
}

fn ascii(b: &[u8]) -> String {
    b.iter().map(|&c| if (0x20..0x7f).contains(&c) { c as char } else { '.' }).collect()
}

pub fn read_bytes(pid: i32, addr: u64, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    let local = libc::iovec { iov_base: buf.as_mut_ptr() as *mut _, iov_len: len };
    let remote = libc::iovec { iov_base: addr as *mut _, iov_len: len };
    let n = unsafe { libc::process_vm_readv(pid, &local, 1, &remote, 1, 0) };
    if n == len as isize {
        return Ok(buf);
    }
    // Fallback (e.g. partially mapped ranges): /proc/<pid>/mem.
    let f = std::fs::File::open(format!("/proc/{pid}/mem")).with_context(|| format!("open memory of {pid} (need root?)"))?;
    let got = f.read_at(&mut buf, addr).with_context(|| format!("read {len} bytes at {addr:#x}"))?;
    buf.truncate(got);
    Ok(buf)
}

fn proc_name(pid: i32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default().trim().to_string()
}

pub fn run(cmd: MemCmd) -> Out {
    match cmd {
        MemCmd::Maps { pid, filter } => {
            let mut m = read_maps(pid)?;
            if let Some(f) = filter {
                m.retain(|r| r.path.contains(&f));
            }
            Ok(json!({"pid": pid, "name": proc_name(pid), "count": m.len(), "regions": m}))
        }
        MemCmd::Read { pid, addr, len, ty } => {
            if len > 1 << 20 {
                bail!("read at most 1 MiB at a time");
            }
            let a = parse_addr(&addr)?;
            let b = read_bytes(pid, a, len)?;
            emit(Event::new("act.mem.read").title("memory read")
                .text(format!("{} ({pid}) {a:#x} +{}", proc_name(pid), b.len()))
                .data(json!({"pid": pid, "addr": format!("{a:#x}"), "len": b.len()})));
            let mut out = json!({"pid": pid, "addr": format!("{a:#x}"), "len": b.len(), "value": decode(&b, &ty)});
            if ty == "hex" {
                out["ascii"] = json!(ascii(&b));
            }
            Ok(out)
        }
        MemCmd::Write { pid, addr, value, ty } => {
            let a = parse_addr(&addr)?;
            let bytes = encode(&value, &ty)?;
            let before = read_bytes(pid, a, bytes.len()).unwrap_or_default();
            let f = std::fs::OpenOptions::new().write(true).open(format!("/proc/{pid}/mem"))
                .with_context(|| format!("open memory of {pid} for writing (need root?)"))?;
            f.write_all_at(&bytes, a).with_context(|| format!("write {} bytes at {a:#x}", bytes.len()))?;
            let after = read_bytes(pid, a, bytes.len())?;
            let ok = after == bytes;
            emit(Event::new("act.mem.write").title("MEMORY WRITE")
                .text(format!("{} ({pid}) {a:#x}: {} → {}", proc_name(pid), hex(&before), hex(&after)))
                .data(json!({"pid": pid, "addr": format!("{a:#x}"), "before": hex(&before), "after": hex(&after), "as": ty, "value": value})));
            Ok(json!({"ok": ok, "pid": pid, "addr": format!("{a:#x}"), "before": hex(&before), "after": hex(&after)}))
        }
        MemCmd::Find { pid, value, ty, writable, max } => {
            let needle = encode(&value, &ty)?;
            if needle.is_empty() {
                bail!("empty pattern");
            }
            let hits = find(pid, &needle, writable, max)?;
            emit(Event::new("act.mem.find").title("memory scan")
                .text(format!("{} ({pid}): {:?} as {ty} → {} hits", proc_name(pid), value, hits.len()))
                .data(json!({"pid": pid, "value": value, "as": ty, "hits": hits.len()})));
            Ok(json!({"pid": pid, "pattern": hex(&needle), "count": hits.len(), "truncated": hits.len() >= max, "hits": hits}))
        }
    }
}

pub fn find(pid: i32, needle: &[u8], writable: bool, max: usize) -> Result<Vec<Value>> {
    let pat: String = std::iter::once("(?s-u)".to_string()).chain(needle.iter().map(|b| format!("\\x{b:02x}"))).collect();
    let re = regex::bytes::Regex::new(&pat)?;
    const CHUNK: u64 = 4 << 20;
    let mut hits = vec![];
    for r in read_maps(pid)? {
        if !r.perms.starts_with('r') || (writable && r.perms.as_bytes().get(1) != Some(&b'w'))
            || r.path.starts_with("[vvar") || r.path == "[vsyscall]" {
            continue;
        }
        let mut at = r.start;
        while at < r.end && hits.len() < max {
            let len = (CHUNK + needle.len() as u64 - 1).min(r.end - at) as usize;
            let Ok(buf) = read_bytes(pid, at, len) else { break };
            for m in re.find_iter(&buf) {
                hits.push(json!({"addr": format!("{:#x}", at + m.start() as u64), "region": r.path, "perms": r.perms}));
                if hits.len() >= max {
                    break;
                }
            }
            at += CHUNK;
        }
        if hits.len() >= max {
            break;
        }
    }
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_parsing() {
        let s = "55d0c0a00000-55d0c0a21000 rw-p 00000000 00:00 0                          [heap]\n\
                 7f1c2b400000-7f1c2b428000 r--p 00000000 103:02 1234   /usr/lib/libc.so.6\n\
                 7ffd1e3f0000-7ffd1e411000 rw-p 00000000 00:00 0\n";
        let m = parse_maps(s);
        assert_eq!(m.len(), 3);
        assert_eq!(m[0].path, "[heap]");
        assert_eq!(m[0].size, 0x21000);
        assert_eq!(m[1].path, "/usr/lib/libc.so.6");
        assert_eq!(m[2].path, "");
    }

    #[test]
    fn encode_decode() {
        assert_eq!(encode("de ad BE ef", "hex").unwrap(), vec![0xde, 0xad, 0xbe, 0xef]);
        assert!(encode("abc", "hex").is_err());
        assert_eq!(encode("100", "u32").unwrap(), vec![100, 0, 0, 0]);
        assert_eq!(decode(&encode("1.5", "f32").unwrap(), "f32"), json!([1.5]));
        assert_eq!(decode(b"hi\0junk", "str"), json!("hi"));
        assert_eq!(parse_addr("0x10").unwrap(), 16);
        assert_eq!(parse_addr("16").unwrap(), 16);
        assert!(parse_addr("zz").is_err());
    }

    /// Read, find and write our own memory through the real kernel paths.
    #[test]
    fn self_memory_roundtrip() {
        let pid = std::process::id() as i32;
        let mut secret = Box::new(*b"THEOS-MEMORY-PROBE-7731\0");
        let addr = secret.as_ptr() as u64;
        let got = read_bytes(pid, addr, 23).unwrap();
        assert_eq!(&got, b"THEOS-MEMORY-PROBE-7731");
        let hits = find(pid, b"THEOS-MEMORY-PROBE-7731", true, 10).unwrap();
        assert!(hits.iter().any(|h| h["addr"] == format!("{addr:#x}")));
        let f = std::fs::OpenOptions::new().write(true).open(format!("/proc/{pid}/mem")).unwrap();
        f.write_all_at(b"theos", addr).unwrap();
        assert_eq!(&std::hint::black_box(&mut secret)[..5], b"theos");
    }
}
