//! `theos vm`: run the owner's real Windows install as a VM.

pub mod acpi;
pub mod args;

use clap::Subcommand;
use serde_json::json;
use std::path::PathBuf;

pub const CONFIG_PATH: &str = "/etc/theos/vm-windows.json";
const SMBIOS_PATH: &str = "/sys/firmware/dmi/tables/DMI";
const FACP_PATH: &str = "/sys/firmware/acpi/tables/FACP";

#[derive(Subcommand)]
pub enum VmCmd {
    /// Print the QEMU argv for the Windows VM (does not start it).
    Args {
        /// VM config (written by the VM setup).
        #[arg(long, default_value = CONFIG_PATH)]
        config: PathBuf,
    },
}

pub fn run(cmd: VmCmd) -> crate::cli::Out {
    match cmd {
        VmCmd::Args { config } => {
            let c = args::VmConfig::load(&config)?;
            let ids = if c.stealth {
                let facp = std::fs::read(FACP_PATH).map_err(|e| anyhow::anyhow!("{FACP_PATH}: {e} (needed for the stealth profile; run as root)"))?;
                Some(acpi::host_acpi_ids(&facp))
            } else {
                None
            };
            let argv = args::qemu_args(&c, std::path::Path::new(SMBIOS_PATH), ids);
            Ok(json!({"argv": argv}))
        }
    }
}
