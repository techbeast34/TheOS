//! Pure QEMU argv generation for the Windows VM. No I/O except `load`.

use anyhow::Context;
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// QMP control socket (Task 8's wrapper and `theos vm` talk to it).
pub const QMP_SOCK: &str = "/run/theos/vm/qmp.sock";
/// Second QMP monitor used only by the unit's ExecStop script. QMP serves one
/// client per socket, so a stop during `theos vm dump` or vCPU pinning would
/// otherwise fall back to SIGTERM (a hard power-off of Windows).
pub const QMP_STOP_SOCK: &str = "/run/theos/vm/qmp-stop.sock";

#[derive(Debug, Clone, Deserialize)]
pub struct PciDev {
    /// Host PCI address, e.g. `01:00.0`.
    pub addr: String,
    /// Subsystem ids to present (e.g. `0x1234`); only set on the VGA function.
    #[serde(default)]
    pub sub_vendor: Option<String>,
    #[serde(default)]
    pub sub_device: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RelayDev {
    pub name: String,
    pub sock: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VmConfig {
    /// GPU functions; the first is the VGA function, the rest (audio) share its slot.
    pub gpu: Vec<PciDev>,
    pub nvme: String,
    pub mem_gib: u32,
    /// Host CPUs the vCPUs are pinned to (pinning itself is done by the wrapper).
    pub vcpus: Vec<u32>,
    #[serde(default)]
    pub usb: Vec<RelayDev>,
    #[serde(default)]
    pub wifi: Option<String>,
    /// Host (bus, port path) of the Bluetooth adapter.
    #[serde(default)]
    pub bt_port: Option<(u8, String)>,
    pub nic_mac: String,
    /// Name of the tap device (created and bridged to the LAN by the wrapper).
    pub tap: String,
    pub ovmf_code: String,
    pub ovmf_vars: String,
    pub stealth: bool,
    /// Exe names (e.g. `Fortnite.exe`) of online games: `theos input --vm` refuses while one is in the foreground.
    #[serde(default)]
    pub online_games: Vec<String>,
}

impl VmConfig {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let s = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let c: Self = serde_json::from_str(&s).with_context(|| format!("parsing {}", path.display()))?;
        c.validate()?;
        Ok(c)
    }

    /// Reject configs that would produce a broken or injectable argv.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.vcpus.is_empty(), "vcpus is empty: the VM needs at least one pinned CPU");
        for u in &self.usb {
            anyhow::ensure!(
                !u.name.is_empty() && u.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
                "usb relay name {:?}: only ASCII letters, digits, '-' and '_' are allowed",
                u.name
            );
        }
        Ok(())
    }
}

/// Escape a value for a comma-separated QEMU option.
fn esc(s: &str) -> String {
    s.replace(',', ",,")
}

struct Argv(Vec<String>);
impl Argv {
    fn p(&mut self, flag: &str, val: impl Into<String>) {
        self.0.push(flag.to_string());
        self.0.push(val.into());
    }
    fn flag(&mut self, flag: &str) {
        self.0.push(flag.to_string());
    }
}

pub fn qemu_args(c: &VmConfig, smbios: &[PathBuf], acpi_ids: Option<(String, String)>) -> Vec<String> {
    let mut a = Argv(vec![]);
    let st = c.stealth;

    a.flag("-nodefaults");
    a.flag("-no-user-config");
    a.p("-vga", "none");
    a.p("-display", "none");
    a.p("-monitor", "none");
    a.p("-qmp", format!("unix:{QMP_SOCK},server=on,wait=off"));
    a.p("-qmp", format!("unix:{QMP_STOP_SOCK},server=on,wait=off"));
    a.p("-rtc", "base=localtime");

    let mut machine = String::from("q35,accel=kvm,smm=on,kernel-irqchip=on");
    if let (true, Some((oem, table))) = (st, &acpi_ids) {
        machine += &format!(",x-oem-id={},x-oem-table-id={}", esc(oem), esc(table));
    }
    machine += ",memory-backend=mem";
    a.p("-machine", machine);

    if st {
        a.p("-cpu", "host,-hypervisor,kvm=off,topoext=on,migratable=no,+invtsc");
    } else {
        a.p("-cpu", "host,topoext=on,hv_relaxed,hv_vapic,hv_spinlocks=0x1fff,hv_time,hv_stimer,hv_synic,hv_vpindex");
    }

    let n = c.vcpus.len();
    let threads = if n % 2 == 0 { 2 } else { 1 };
    a.p("-smp", format!("{n},sockets=1,cores={},threads={threads}", n / threads));
    a.p("-m", format!("{}G", c.mem_gib));
    a.p("-object", format!("memory-backend-file,id=mem,size={}G,mem-path=/dev/hugepages1G,share=off,prealloc=on", c.mem_gib));

    a.p("-drive", format!("if=pflash,format=raw,unit=0,readonly=on,file={}", esc(&c.ovmf_code)));
    a.p("-drive", format!("if=pflash,format=raw,unit=1,file={}", esc(&c.ovmf_vars)));
    a.p("-global", "driver=cfi.pflash01,property=secure,value=on");
    // QEMU takes one SMBIOS structure per file.
    for p in smbios {
        a.p("-smbios", format!("file={}", p.display()));
    }

    // Passthrough PCI devices, each behind its own root port.
    let rp = if st { "ioh3420" } else { "pcie-root-port" };
    let mut port = 0u32;
    let mut root_port = |a: &mut Argv| -> String {
        port += 1;
        let id = format!("rp{port}");
        a.p("-device", format!("{rp},id={id},bus=pcie.0,chassis={port},slot={port}"));
        id
    };

    let gpu_rp = root_port(&mut a);
    let multi = c.gpu.len() > 1;
    for (i, g) in c.gpu.iter().enumerate() {
        let mut d = format!("vfio-pci,host={},bus={gpu_rp},addr=0.{i}", g.addr);
        if multi && i == 0 {
            d += ",multifunction=on";
        }
        if let Some(v) = &g.sub_vendor {
            d += &format!(",x-pci-sub-vendor-id={v}");
        }
        if let Some(v) = &g.sub_device {
            d += &format!(",x-pci-sub-device-id={v}");
        }
        a.p("-device", d);
    }
    let r = root_port(&mut a);
    a.p("-device", format!("vfio-pci,host={},bus={r}", c.nvme));
    if let Some(w) = &c.wifi {
        let r = root_port(&mut a);
        a.p("-device", format!("vfio-pci,host={w},bus={r}"));
    }

    // USB: one xHCI; keyboard/mouse arrive through usb-redir relays (QEMU is
    // the socket client), Bluetooth is a host device picked by its port.
    a.p("-device", format!("{},id=xhci", if st { "nec-usb-xhci" } else { "qemu-xhci" }));
    for u in &c.usb {
        a.p("-chardev", format!("socket,id={},path={},reconnect-ms=1000", esc(&u.name), esc(&u.sock)));
        a.p("-device", format!("usb-redir,chardev={},bus=xhci.0", u.name));
    }
    if let Some((bus, port)) = &c.bt_port {
        a.p("-device", format!("usb-host,bus=xhci.0,hostbus={bus},hostport={port}"));
    }

    // One NIC on a tap bridged to the LAN.
    a.p("-netdev", format!("tap,id=lan,ifname={},script=no,downscript=no", esc(&c.tap)));
    if st {
        a.p("-device", format!("e1000e,netdev=lan,mac={}", c.nic_mac));
    } else {
        a.p("-device", format!("virtio-net-pci,netdev=lan,mac={}", c.nic_mac));
    }

    // fTPM passthrough. TPM 2.0 has no sysfs `cancel` file (QEMU's default
    // cancel path), so point it at /dev/null or QEMU refuses to start.
    a.p("-tpmdev", "passthrough,id=tpm0,path=/dev/tpm0,cancel-path=/dev/null");
    a.p("-device", "tpm-tis,tpmdev=tpm0");

    a.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn cfg(stealth: bool) -> VmConfig {
        VmConfig {
            gpu: vec![
                PciDev { addr: "01:00.0".into(), sub_vendor: Some("0x1234".into()), sub_device: Some("0x5678".into()) },
                PciDev { addr: "01:00.1".into(), sub_vendor: None, sub_device: None },
            ],
            nvme: "02:00.0".into(),
            mem_gib: 24,
            vcpus: (2..14).collect(),
            usb: vec![
                RelayDev { name: "kbd".into(), sock: "/run/theos/vm/kbd.sock".into() },
                RelayDev { name: "mouse".into(), sock: "/run/theos/vm/mouse.sock".into() },
            ],
            wifi: Some("08:00.0".into()),
            bt_port: Some((1, "8".into())),
            nic_mac: "00:11:22:33:44:55".into(),
            tap: "tap-win".into(),
            ovmf_code: "/var/lib/theos/vm/OVMF_CODE.fd".into(),
            ovmf_vars: "/var/lib/theos/vm/OVMF_VARS.fd".into(),
            stealth,
            online_games: vec![],
        }
    }
    fn argv(c: &VmConfig, ids: Option<(String, String)>) -> String {
        qemu_args(c, &[PathBuf::from("/tmp/0-type0.bin"), PathBuf::from("/tmp/1-type4.bin"), PathBuf::from("/tmp/2-type4.bin")], ids).join(" ")
    }

    #[test]
    fn memory_is_24g_hugepages() {
        let s = argv(&cfg(true), None);
        assert!(s.contains("memory-backend-file,id=mem,size=24G,mem-path=/dev/hugepages1G,share=off,prealloc=on"), "{s}");
        assert!(s.contains("memory-backend=mem"));
    }

    #[test]
    fn gpu_subids_passed() {
        let s = argv(&cfg(true), None);
        assert!(s.contains("vfio-pci,host=01:00.0,bus=rp1,addr=0.0,multifunction=on,x-pci-sub-vendor-id=0x1234,x-pci-sub-device-id=0x5678"), "{s}");
        assert!(s.contains("vfio-pci,host=01:00.1,bus=rp1,addr=0.1"));
    }

    #[test]
    fn wifi_passthrough() {
        assert!(argv(&cfg(true), None).contains("vfio-pci,host=08:00.0"));
        let mut c = cfg(true);
        c.wifi = None;
        assert!(!argv(&c, None).contains("08:00.0"));
    }

    #[test]
    fn bt_usb_host_by_port() {
        let s = argv(&cfg(true), None);
        assert!(s.contains("usb-host,bus=xhci.0,hostbus=1,hostport=8"));
        assert!(!s.contains("chardev socket,id=bt"));
        assert_eq!(s.matches("-chardev").count(), 2);
    }

    #[test]
    fn relay_chardevs_are_clients_with_reconnect() {
        let s = argv(&cfg(false), None);
        assert!(s.contains("-chardev socket,id=kbd,path=/run/theos/vm/kbd.sock,reconnect-ms=1000"));
        assert!(s.contains("-device usb-redir,chardev=kbd,bus=xhci.0"));
        assert!(!s.contains("server=on,path"));
    }

    #[test]
    fn tpm_passthrough() {
        let s = argv(&cfg(true), None);
        // TPM 2.0 has no sysfs cancel file; without cancel-path QEMU exits.
        assert!(s.contains("-tpmdev passthrough,id=tpm0,path=/dev/tpm0,cancel-path=/dev/null"));
        assert!(s.contains("tpm-tis,tpmdev=tpm0"));
    }

    #[test]
    fn smbios_one_file_per_structure() {
        let s = argv(&cfg(true), None);
        assert!(s.contains("-smbios file=/tmp/0-type0.bin -smbios file=/tmp/1-type4.bin -smbios file=/tmp/2-type4.bin"));
        assert_eq!(s.matches("-smbios").count(), 3);
    }

    #[test]
    fn validate_rejects_bad_config() {
        let mut c = cfg(true);
        assert!(c.validate().is_ok());
        c.vcpus.clear();
        assert!(c.validate().is_err());
        let mut c = cfg(true);
        c.usb[0].name = "k,id=x".into();
        assert!(c.validate().is_err());
    }

    #[test]
    fn qmp_socket_present() {
        for st in [true, false] {
            let a = argv(&cfg(st), None);
            assert!(a.contains("-qmp unix:/run/theos/vm/qmp.sock,server=on,wait=off"));
            // A second monitor reserved for ExecStop, so a busy main QMP
            // client (dump, pinning) can never force a SIGTERM power-off.
            assert!(a.contains("-qmp unix:/run/theos/vm/qmp-stop.sock,server=on,wait=off"));
            assert_eq!(a.matches("-qmp ").count(), 2);
        }
    }

    #[test]
    fn stealth_cpu() {
        let s = argv(&cfg(true), None);
        assert!(s.contains("-cpu host,-hypervisor,kvm=off,topoext=on"));
        assert!(!s.contains("hv_"));
        let n = argv(&cfg(false), None);
        for k in ["hv_time", "hv_stimer", "hv_relaxed"] {
            assert!(n.contains(k), "{k}");
        }
    }

    #[test]
    fn stealth_devices() {
        let s = argv(&cfg(true), None);
        for bad in ["virtio", "qemu-xhci", "pcie-root-port"] {
            assert!(!s.contains(bad), "{bad}: {s}");
        }
        for good in ["nec-usb-xhci", "e1000e", "ioh3420"] {
            assert!(s.contains(good), "{good}");
        }
        let n = argv(&cfg(false), None);
        assert!(n.contains("qemu-xhci") && n.contains("virtio-net-pci") && n.contains("pcie-root-port"));
    }

    #[test]
    fn single_tap_nic() {
        let s = argv(&cfg(true), None);
        assert!(s.contains("-netdev tap,id=lan,ifname=tap-win,script=no,downscript=no"));
        assert!(s.contains("e1000e,netdev=lan,mac=00:11:22:33:44:55"));
        assert_eq!(s.matches("-netdev").count(), 1);
    }

    #[test]
    fn no_qemu_input_devices() {
        for st in [true, false] {
            let s = argv(&cfg(st), None);
            for bad in ["usb-kbd", "usb-tablet", "usb-mouse"] {
                assert!(!s.contains(bad), "{bad}");
            }
        }
    }

    #[test]
    fn stealth_acpi_ids() {
        let s = argv(&cfg(true), Some(("ALASKA".into(), "A M I   ".into())));
        assert!(s.contains("q35,accel=kvm,smm=on,kernel-irqchip=on,x-oem-id=ALASKA,x-oem-table-id=A M I   ,memory-backend=mem"), "{s}");
        assert!(!argv(&cfg(true), None).contains("x-oem"));
        assert!(!argv(&cfg(false), Some(("ALASKA".into(), "A M I   ".into()))).contains("x-oem"));
    }

    #[test]
    fn base_and_firmware() {
        let s = argv(&cfg(true), None);
        assert!(s.starts_with("-nodefaults -no-user-config -vga none -display none -monitor none"));
        assert!(s.contains("-smp 12,sockets=1,cores=6,threads=2"));
        assert!(s.contains("readonly=on,file=/var/lib/theos/vm/OVMF_CODE.fd"));
        assert!(s.contains("-global driver=cfi.pflash01,property=secure,value=on"));
    }
}
