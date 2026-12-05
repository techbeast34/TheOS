//! Does every boot entry on the EFI system partition have the files it loads?
//!
//! On 2026-12-05 the brain "tidied" /boot after moving to lanzaboote and
//! deleted /boot/EFI/nixos, thinking it was systemd-boot leftovers. Lanzaboote
//! keeps the real kernels and initrds there; its signed entries in
//! /boot/EFI/Linux are thin stubs that load them by path. Every generation in
//! the boot menu then panicked with NOT_FOUND, and nothing noticed until the
//! owner rebooted. This check looks for exactly that.
//!
//! Two kinds of entries are checked:
//! - Boot Loader Spec type 1 (`loader/entries/*.conf`): `linux`, `initrd`, `efi`
//!   lines name ESP-relative files.
//! - Type 2 (`EFI/Linux/*.efi`): a full UKI carries its kernel inside and needs
//!   nothing; a lanzaboote thin stub (small) embeds `\EFI\...\*.efi` paths, which
//!   we find by scanning its bytes (UTF-8 and UTF-16LE).

use regex::bytes::Regex;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Stubs above this size are treated as self-contained UKIs.
const THIN_STUB_MAX: u64 = 4 * 1024 * 1024;

/// Paths an entry file refers to, ESP-relative, `/`-separated, no leading slash.
pub fn stub_refs(bytes: &[u8]) -> Vec<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i-u)\\EFI\\[A-Za-z0-9._+\-\\]{1,200}?\.efi").unwrap());
    let mut out = vec![];
    let mut add = |s: &str| {
        let p = s.trim_start_matches('\\').replace('\\', "/");
        if !out.contains(&p) {
            out.push(p);
        }
    };
    for m in re.find_iter(bytes) {
        add(&String::from_utf8_lossy(m.as_bytes()));
    }
    // UTF-16LE: keep the low bytes of (ASCII, 0) pairs, then scan again.
    for start in 0..2 {
        let narrowed: Vec<u8> = bytes[start..]
            .chunks_exact(2)
            .map(|c| if c[1] == 0 && c[0].is_ascii() && c[0] != 0 { c[0] } else { 0xff })
            .collect();
        for m in re.find_iter(&narrowed) {
            add(&String::from_utf8_lossy(m.as_bytes()));
        }
    }
    out
}

/// Files a type 1 entry needs.
pub fn conf_refs(conf: &str) -> Vec<String> {
    conf.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            match it.next()? {
                "linux" | "initrd" | "efi" | "devicetree" => it.next(),
                _ => None,
            }
        })
        .map(|p| p.trim_start_matches('/').replace('\\', "/"))
        .collect()
}

/// FAT is case-insensitive; resolve each component ignoring case.
fn exists_ci(esp: &Path, rel: &str) -> bool {
    let mut cur = esp.to_path_buf();
    for part in rel.split('/').filter(|p| !p.is_empty()) {
        let direct = cur.join(part);
        if direct.exists() {
            cur = direct;
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&cur) else { return false };
        match rd.flatten().find(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(part)) {
            Some(e) => cur = e.path(),
            None => return false,
        }
    }
    true
}

fn files_in(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext)))
            .collect())
        .unwrap_or_default();
    v.sort();
    v
}

/// Check every entry on the ESP. `ok` is false if any entry's file is missing,
/// or if there are no entries at all.
pub fn check(esp: &Path) -> anyhow::Result<Value> {
    std::fs::read_dir(esp).map_err(|e| anyhow::anyhow!("{}: {e}", esp.display()))?;
    let mut entries = vec![];
    for conf in files_in(&esp.join("loader/entries"), "conf") {
        let text = std::fs::read_to_string(&conf).unwrap_or_default();
        entries.push((conf, conf_refs(&text)));
    }
    for stub in files_in(&esp.join("EFI/Linux"), "efi") {
        let small = std::fs::metadata(&stub).map(|m| m.len() <= THIN_STUB_MAX).unwrap_or(false);
        let refs = if small { stub_refs(&std::fs::read(&stub).unwrap_or_default()) } else { vec![] };
        entries.push((stub, refs));
    }
    let mut broken = vec![];
    for (entry, refs) in &entries {
        let missing: Vec<&String> = refs.iter().filter(|r| !exists_ci(esp, r)).collect();
        if !missing.is_empty() {
            broken.push(json!({
                "entry": entry.strip_prefix(esp).unwrap_or(entry).display().to_string(),
                "missing": missing,
            }));
        }
    }
    let ok = !entries.is_empty() && broken.is_empty();
    Ok(json!({
        "ok": ok,
        "esp": esp.display().to_string(),
        "entries": entries.len(),
        "broken": broken,
        "fix": if ok { Value::Null } else {
            json!("sudo /nix/var/nix/profiles/system/bin/switch-to-configuration boot   (rewrites every boot file)")
        },
    }))
}

/// `check`, escalating with `sudo -n` when the ESP is root-only (it is
/// mounted umask=0077). Runs this same binary as `theos boot-check`.
pub fn check_privileged(esp: &Path) -> anyhow::Result<Value> {
    if unsafe { libc::geteuid() } == 0 || std::fs::read_dir(esp).is_ok() {
        return check(esp);
    }
    let me = std::env::current_exe()?;
    let out = std::process::Command::new("sudo")
        .args(["-n"]).arg(&me).args(["boot-check", "--esp"]).arg(esp)
        .output()?;
    serde_json::from_slice(&out.stdout)
        .map_err(|_| anyhow::anyhow!("sudo boot-check: {}", String::from_utf8_lossy(&out.stderr).trim()))
}

/// One line for `theos doctor` and the post-switch check.
pub fn summary(v: &Value) -> String {
    match v["broken"].as_array() {
        Some(b) if !b.is_empty() => format!(
            "{} of {} boot entries are missing files (first: {} needs {}). Fix: {}",
            b.len(), v["entries"], b[0]["entry"].as_str().unwrap_or("?"),
            b[0]["missing"][0].as_str().unwrap_or("?"), v["fix"].as_str().unwrap_or("")),
        _ if v["ok"] == true => format!("{} boot entries, all files present on {}", v["entries"], v["esp"].as_str().unwrap_or("?")),
        _ => format!("no boot entries found on {}", v["esp"].as_str().unwrap_or("?")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(|c| c.to_le_bytes()).collect()
    }

    #[test]
    fn finds_paths_in_stubs() {
        let mut b = b"MZ\x00junk.linux\x00\\EFI\\nixos\\kernel-6.18.65-abc.efi\x00more".to_vec();
        b.extend(utf16("\\EFI\\nixos\\initrd-6.18.65-xyz.efi"));
        b.extend(b"\x00\x00tail");
        assert_eq!(stub_refs(&b), vec!["EFI/nixos/kernel-6.18.65-abc.efi", "EFI/nixos/initrd-6.18.65-xyz.efi"]);
        assert!(stub_refs(b"MZ plain kernel, no paths").is_empty());
    }

    #[test]
    fn reads_type1_entries() {
        let conf = "title NixOS\nversion Generation 3\nlinux /EFI/nixos/k-bzImage.efi\ninitrd /EFI/nixos/i-initrd.efi\noptions init=/nix/store/x/init\n";
        assert_eq!(conf_refs(conf), vec!["EFI/nixos/k-bzImage.efi", "EFI/nixos/i-initrd.efi"]);
    }

    #[test]
    fn notices_a_deleted_kernel_folder() {
        let esp = tempfile::tempdir().unwrap();
        let p = esp.path();
        std::fs::create_dir_all(p.join("EFI/Linux")).unwrap();
        std::fs::create_dir_all(p.join("EFI/nixos")).unwrap();
        std::fs::write(p.join("EFI/nixos/kernel-a.efi"), b"k").unwrap();
        std::fs::write(p.join("EFI/nixos/initrd-a.efi"), b"i").unwrap();
        std::fs::write(p.join("EFI/Linux/nixos-generation-54-x.efi"),
                       b"MZ..\\EFI\\nixos\\kernel-a.efi\0\\EFI\\nixos\\initrd-a.efi\0").unwrap();
        let ok = check(p).unwrap();
        assert_eq!(ok["ok"], true, "{ok}");
        assert_eq!(ok["entries"], 1);

        // FAT ignores case.
        std::fs::rename(p.join("EFI/nixos"), p.join("EFI/NIXOS")).unwrap();
        assert_eq!(check(p).unwrap()["ok"], true);

        // What happened on 2026-12-05.
        std::fs::remove_dir_all(p.join("EFI/NIXOS")).unwrap();
        let bad = check(p).unwrap();
        assert_eq!(bad["ok"], false);
        assert_eq!(bad["broken"][0]["missing"].as_array().unwrap().len(), 2);
        assert!(bad["fix"].as_str().unwrap().contains("switch-to-configuration boot"));
    }

    #[test]
    fn an_empty_esp_is_not_ok() {
        let esp = tempfile::tempdir().unwrap();
        assert_eq!(check(esp.path()).unwrap()["ok"], false);
    }
}
