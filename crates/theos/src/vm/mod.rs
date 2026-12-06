//! `theos vm`: run the owner's real Windows install as a VM.

pub mod acpi;
pub mod args;

use clap::Subcommand;
use serde_json::json;
use std::path::PathBuf;

pub const CONFIG_PATH: &str = "/etc/theos/vm-windows.json";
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
}

pub fn run(cmd: VmCmd) -> crate::cli::Out {
    match cmd {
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
