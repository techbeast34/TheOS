//! `theos vm bridge-installer`: put the generic Desk Companion installer (built
//! on demand by `theos-vm-prepare`, never by a system rebuild) next to a `config.json` holding this host's Bridge address,
//! key and certificate fingerprint. The installer copies that file into
//! `%ProgramData%\DeskCompanion`. The key never enters the Nix store (R17).

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::net::Ipv4Addr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// The generic installer, where `sudo theos-vm-prepare` links it (a GC root). It is not part of
/// any system closure, so a cross-toolchain failure can never block `theos gen switch`.
pub const INSTALLER_DEFAULT: &str = "/var/lib/theos/vm/desk-companion/share/desk-companion/DeskCompanionSetup.exe";
pub const INSTALLER_NAME: &str = "DeskCompanionSetup.exe";

/// SHA-256 of the first certificate's DER in `pem`, as lowercase hex (no colons).
/// The Windows app pins exactly this.
pub fn cert_fingerprint(pem: &[u8]) -> Result<String> {
    use rustls_pki_types::{pem::PemObject, CertificateDer};
    let der = CertificateDer::pem_slice_iter(pem).next().context("no certificate in the PEM")?.context("reading the certificate PEM")?;
    Ok(Sha256::digest(der.as_ref()).iter().map(|b| format!("{b:02x}")).collect())
}

/// Write `out/DeskCompanionSetup.exe` (a copy of `installer`) and `out/config.json` (0600).
/// Returns a summary without the key.
pub fn write_bundle(out: &Path, installer: &Path, key: &str, cert_pem: &[u8], host: Ipv4Addr, port: u16) -> Result<Value> {
    ensure!(key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()), "the Bridge key is not 64 hex characters");
    let fingerprint = cert_fingerprint(cert_pem)?;
    std::fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    let setup = out.join(INSTALLER_NAME);
    let mut src = std::fs::File::open(installer).with_context(|| format!("opening {}", installer.display()))?;
    std::io::copy(&mut src, &mut create_fresh(&setup, 0o644)?).with_context(|| format!("copying {}", installer.display()))?;
    let cfg = json!({"host": host.to_string(), "port": port, "key": key, "fingerprint": fingerprint});
    let path = out.join("config.json");
    std::io::Write::write_all(&mut create_fresh(&path, 0o600)?, serde_json::to_string_pretty(&cfg)?.as_bytes())?;
    Ok(json!({"ok": true, "installer": setup, "config": path, "host": host.to_string(), "port": port, "fingerprint": fingerprint}))
}

/// A new file at `path`: whatever was there (a symlink included) is removed
/// first, and `create_new` refuses to follow anything that reappears.
fn create_fresh(path: &Path, mode: u32) -> Result<std::fs::File> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).with_context(|| format!("removing {}", path.display())),
        _ => {}
    }
    std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(path).with_context(|| format!("creating {}", path.display()))
}

/// The CLI: read the key and certificate theosd made, and br0's address. Needs root.
pub fn run(out: &Path, installer: &Path) -> Result<Value> {
    ensure!(installer.exists(), "{} is missing: build it with `sudo theos-vm-prepare` (or pass --installer)", installer.display());
    let dir = crate::paths::state_dir().join("vm");
    let key = std::fs::read_to_string(dir.join("bridge.key"))
        .with_context(|| format!("{}/bridge.key (run as root, with theosd's Bridge started once)", dir.display()))?;
    let pem = std::fs::read(dir.join("bridge-cert.pem")).with_context(|| format!("{}/bridge-cert.pem", dir.display()))?;
    let host = crate::daemon::bridge::iface_ipv4("br0").context("br0 has no IPv4 address (boot the windows-vm specialisation)")?;
    write_bundle(out, installer, key.trim(), &pem, host, crate::daemon::bridge::PORT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn bundle_has_installer_and_private_config() {
        let tmp = tempfile::tempdir().unwrap();
        let setup = tmp.path().join("store-setup.exe");
        std::fs::write(&setup, b"MZ fake installer").unwrap();
        let ck = rcgen::generate_simple_self_signed(vec!["192.0.2.10".into()]).unwrap();
        let want_fp: String = Sha256::digest(ck.cert.der()).iter().map(|b| format!("{b:02x}")).collect();
        let key = "ab".repeat(32);
        let out = tmp.path().join("bundle");

        let v = write_bundle(&out, &setup, &key, ck.cert.pem().as_bytes(), "192.0.2.10".parse().unwrap(), 7443).unwrap();

        assert_eq!(std::fs::read(out.join(INSTALLER_NAME)).unwrap(), b"MZ fake installer");
        let cfg_path = out.join("config.json");
        assert_eq!(std::fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777, 0o600);
        let cfg: serde_json::Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
        assert_eq!(cfg, serde_json::json!({"host": "192.0.2.10", "port": 7443, "key": key, "fingerprint": want_fp}));
        // The JSON result never echoes the key.
        assert!(!v.to_string().contains(&key));
        assert_eq!(v["fingerprint"], want_fp);
    }

    #[test]
    fn rewriting_replaces_an_old_config() {
        let tmp = tempfile::tempdir().unwrap();
        let setup = tmp.path().join("s.exe");
        std::fs::write(&setup, b"MZ").unwrap();
        let pem = rcgen::generate_simple_self_signed(vec!["10.0.0.1".into()]).unwrap().cert.pem();
        let out = tmp.path().join("b");
        write_bundle(&out, &setup, &"11".repeat(32), pem.as_bytes(), "10.0.0.1".parse().unwrap(), 7443).unwrap();
        write_bundle(&out, &setup, &"22".repeat(32), pem.as_bytes(), "10.0.0.1".parse().unwrap(), 7443).unwrap();
        let cfg: serde_json::Value = serde_json::from_slice(&std::fs::read(out.join("config.json")).unwrap()).unwrap();
        assert_eq!(cfg["key"], "22".repeat(32));
    }

    #[test]
    fn symlinks_in_the_bundle_are_replaced_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let setup = tmp.path().join("s.exe");
        std::fs::write(&setup, b"MZ new").unwrap();
        let victim = tmp.path().join("victim");
        std::fs::write(&victim, b"keep me").unwrap();
        let out = tmp.path().join("b");
        std::fs::create_dir(&out).unwrap();
        std::os::unix::fs::symlink(&victim, out.join(INSTALLER_NAME)).unwrap();
        std::os::unix::fs::symlink(&victim, out.join("config.json")).unwrap();
        let pem = rcgen::generate_simple_self_signed(vec!["10.0.0.1".into()]).unwrap().cert.pem();
        write_bundle(&out, &setup, &"ab".repeat(32), pem.as_bytes(), "10.0.0.1".parse().unwrap(), 7443).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep me");
        assert!(!std::fs::symlink_metadata(out.join(INSTALLER_NAME)).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(out.join(INSTALLER_NAME)).unwrap(), b"MZ new");
    }

    #[test]
    fn bad_inputs_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let setup = tmp.path().join("s.exe");
        std::fs::write(&setup, b"MZ").unwrap();
        let pem = rcgen::generate_simple_self_signed(vec!["10.0.0.1".into()]).unwrap().cert.pem();
        let ip = "10.0.0.1".parse().unwrap();
        assert!(write_bundle(&tmp.path().join("a"), &setup, "short", pem.as_bytes(), ip, 7443).is_err());
        assert!(write_bundle(&tmp.path().join("b"), &setup, &"ab".repeat(32), b"not a cert", ip, 7443).is_err());
        assert!(write_bundle(&tmp.path().join("c"), &tmp.path().join("missing.exe"), &"ab".repeat(32), pem.as_bytes(), ip, 7443).is_err());
    }
}
