//! `theos vm`: run the owner's real Windows install as a VM.

pub mod acpi;
pub mod bridge_installer;
pub mod hands;
pub mod args;
pub mod preflight;

use clap::Subcommand;
use serde_json::json;
use std::path::PathBuf;

pub const CONFIG_PATH: &str = "/etc/theos-vm/vm-windows.json";
const SMBIOS_DIR: &str = "/run/theos/vm/smbios";
const SMBIOS_PATH: &str = "/sys/firmware/dmi/tables/DMI";
const FACP_PATH: &str = "/sys/firmware/acpi/tables/FACP";

#[derive(Subcommand)]
pub enum VmCmd {
    /// Print the QEMU argv for the Windows VM (does not start it).
    Args {
        /// VM config (written by the VM setup).
        #[arg(long, default_value = CONFIG_PATH)]
        config: PathBuf,
        /// Where the split SMBIOS structure files are written (recreated each run).
        #[arg(long, default_value = SMBIOS_DIR)]
        smbios_dir: PathBuf,
    },
    /// Parse and validate a VM config without touching the machine (used by the Nix build).
    CheckConfig {
        #[arg(long, default_value = CONFIG_PATH)]
        config: PathBuf,
    },
    /// Safety checks before the VM may take the NVMe (clean NTFS, unmounted, TPM free). Needs root.
    Preflight {
        #[arg(long, default_value = CONFIG_PATH)]
        config: PathBuf,
    },
    /// Run the preflight checks and, only if they all pass, bind the start-bound devices (NVMe,
    /// Wi-Fi if set) to vfio-pci; rolls back on failure. Refuses when preflight fails. Needs root.
    Bind {
        #[arg(long, default_value = CONFIG_PATH)]
        config: PathBuf,
    },
    /// Return the start-bound devices to their native drivers. Needs root.
    Unbind {
        #[arg(long, default_value = CONFIG_PATH)]
        config: PathBuf,
    },
    /// Write the Windows Bridge installer and its config.json (host, port, key, cert fingerprint)
    /// into DIR, for the owner to run inside the VM. config.json holds the key: mode 0600. Needs root.
    BridgeInstaller {
        /// Where to write DeskCompanionSetup.exe and config.json (created if missing).
        #[arg(long)]
        out: PathBuf,
        /// The generic installer (built by `nix build .#bridge-win`).
        #[arg(long, default_value = bridge_installer::INSTALLER_DEFAULT)]
        installer: PathBuf,
    },
    /// A screenshot of the Windows desktop (through the Bridge app). Prints {"path": PNG}.
    Shot {
        /// Scale factor, 0 < s <= 1 (smaller is cheaper to look at).
        #[arg(short, long, default_value_t = 0.5)]
        scale: f32,
    },
    /// The Windows UI Automation tree (through the Bridge app), as JSON.
    Ui {
        #[arg(long, default_value_t = 8)]
        depth: u32,
    },
    /// Run a UIA pattern on an element: PATH is a tree path from `vm ui` (e.g. 0/3/1), ACTION e.g. invoke.
    Invoke { path: String, action: String },
    /// Dump guest RAM (ELF, no paging) from outside the guest into /var/lib/theos/vm/dumps. Needs root; guest-RAM sized.
    Dump,
    /// Passive packet capture on the VM's tap into /var/lib/theos/vm/dumps. Needs root.
    Pcap {
        #[arg(long, default_value_t = 60)]
        secs: u64,
    },
    /// Hash the shader caches (NVIDIA DXCache/GLCache, Steam shadercache) under a Windows root. Read-only.
    CacheHash {
        /// Root of the Windows volume (e.g. a read-only mount).
        root: PathBuf,
    },
}

/// The `sys.warn` for a refused start: the host is headless in the `windows-vm` boot, so a refusal
/// must reach the cockpit (and HANDS), not just the journal.
pub fn refusal_event(step: &str, checks: &[preflight::Check]) -> crate::event::Event {
    let bad: Vec<String> = checks.iter().filter(|c| !c.ok).map(|c| format!("{}: {}", c.name, c.detail)).collect();
    crate::event::Event::new("sys.warn")
        .title("Windows VM refused to start")
        .text(format!("{step} refused: {}", bad.join("; ")))
        .data(json!({"step": step, "checks": checks}))
}

/// Devices handed to the VM at start: the NVMe, plus the Wi-Fi card when set.
fn start_bound(c: &args::VmConfig) -> Vec<String> {
    std::iter::once(c.nvme.clone()).chain(c.wifi.clone()).collect()
}

pub fn run(cmd: VmCmd) -> crate::cli::Out {
    match cmd {
        VmCmd::CheckConfig { config } => {
            let c = args::VmConfig::load(&config)?;
            Ok(json!({"ok": true, "gpu": c.gpu.len(), "vcpus": c.vcpus.len(), "usb": c.usb.len(), "stealth": c.stealth}))
        }
        VmCmd::Preflight { config } => {
            let c = args::VmConfig::load(&config)?;
            let checks = preflight::preflight_checks(&preflight::Paths::default(), &c.nvme);
            match checks.iter().find(|x| !x.ok) {
                None => Ok(json!({"ok": true, "checks": checks})),
                Some(bad) => {
                    crate::client::emit(refusal_event("theos vm preflight", &checks));
                    let v = json!({"ok": false, "error": format!("{}: {}", bad.name, bad.detail), "checks": checks});
                    println!("{}", serde_json::to_string_pretty(&v)?);
                    std::process::exit(1);
                }
            }
        }
        VmCmd::Bind { config } => {
            let c = args::VmConfig::load(&config)?;
            let checks = preflight::preflight_checks(&preflight::Paths::default(), &c.nvme);
            if let Some(bad) = checks.iter().find(|x| !x.ok) {
                crate::client::emit(refusal_event("theos vm bind", &checks));
                anyhow::bail!("refusing to bind: preflight {}: {}", bad.name, bad.detail);
            }
            Ok(json!({"ok": true, "bound": preflight::bind_all(&preflight::SysfsPci::real(), &start_bound(&c))?}))
        }
        VmCmd::Unbind { config } => {
            let c = args::VmConfig::load(&config)?;
            Ok(json!({"ok": true, "released": preflight::unbind_all(&preflight::SysfsPci::real(), &start_bound(&c))?}))
        }
        VmCmd::Shot { scale } => hands::shot(scale),
        VmCmd::Ui { depth } => hands::ui(depth),
        VmCmd::Invoke { path, action } => hands::invoke(&path, &action),
        VmCmd::Dump => hands::dump(),
        VmCmd::Pcap { secs } => hands::pcap(secs),
        VmCmd::BridgeInstaller { out, installer } => bridge_installer::run(&out, &installer),
        VmCmd::CacheHash { root } => preflight::cache_hash(&root),
        VmCmd::Args { config, smbios_dir } => {
            let c = args::VmConfig::load(&config)?;
            let ids = if c.stealth {
                let facp = std::fs::read(FACP_PATH).map_err(|e| anyhow::anyhow!("{FACP_PATH}: {e} (needed for the stealth profile; run as root)"))?;
                Some(acpi::host_acpi_ids(&facp))
            } else {
                None
            };
            // Needs root: the DMI table (and FACP) are root-readable only.
            let dmi = std::fs::read(SMBIOS_PATH).map_err(|e| anyhow::anyhow!("{SMBIOS_PATH}: {e} (run as root)"))?;
            let _ = std::fs::remove_dir_all(&smbios_dir);
            std::fs::create_dir_all(&smbios_dir)?;
            let mut files = vec![];
            for (i, s) in acpi::split_dmi(&dmi).iter().enumerate() {
                let p = smbios_dir.join(format!("{i}-type{}.bin", s[0]));
                std::fs::write(&p, s)?;
                files.push(p);
            }
            anyhow::ensure!(!files.is_empty(), "no SMBIOS structures found in {SMBIOS_PATH}");
            let argv = args::qemu_args(&c, &files, ids);
            Ok(json!({"argv": argv}))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_is_a_warning_naming_the_step_and_every_failed_check() {
        let checks = vec![
            preflight::Check { name: "partitions".into(), ok: true, detail: "NTFS: p3".into() },
            preflight::Check { name: "ntfs".into(), ok: false, detail: "p3 is hibernated".into() },
            preflight::Check { name: "tpm".into(), ok: false, detail: "/dev/tpm0 is open by pid 9".into() },
        ];
        let e = refusal_event("preflight", &checks);
        assert_eq!(e.kind, "sys.warn");
        assert!(e.title.contains("Windows VM"), "{}", e.title);
        assert!(e.text.contains("preflight") && e.text.contains("ntfs: p3 is hibernated") && e.text.contains("tpm: /dev/tpm0"), "{}", e.text);
        assert!(!e.text.contains("partitions"), "{}", e.text);
    }
}
