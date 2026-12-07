# Windows VM with full passthrough: design

Status: approved by the owner (2026-12-06)

## Intent

The owner wants to run their **existing** Windows install (the NVMe) as a VM while TheOS
and Claude keep running. The VM gets the whole RTX 5070 at native speed. Windows has to see
the same hardware it sees on bare metal, so that:

- games keep their shader caches;
- activation holds;
- SteelSeries GG works normally, including firmware updates.

Claude's terminal and cockpit reach the owner through a small Windows program, because the
GPU and every monitor belong to Windows while the VM runs.

## Goals

- Boot the same Windows install from the NVMe in a VM, and keep it bootable on bare metal.
- Pass through the 5070 (video and HDMI audio) and the NVMe controller with vfio-pci.
- Give the VM the host's identity: CPU model (`-cpu host`), SMBIOS tables copied from
  `/sys/firmware/dmi/tables`, Secure Boot with Microsoft keys (OVMF), and the **real fTPM
  passed through**.
- **Stealth:** the VM should not be identifiable as a VM to the common checks
  (owner, 12-06). That lets an infection behave normally, so a live sample can be captured
  from the host (memory over QMP, traffic on the tap).
- Input relay: real USB devices are proxied into the VM byte-for-byte (same descriptors,
  endpoints and vendor traffic), while TheOS still reads them, so Super+Escape always
  reaches TheOS.
- Windows companion app ("TheOS Bridge"):
  - shows Claude's terminal, the HANDS action log, vitals and a pause button;
  - gives Claude eyes in Windows (screenshots and the UI Automation tree);
  - always shows a visible "Claude is looking" indicator.
- Claude can drive the VM through the human's own relayed keyboard and mouse, under the same human-input lockout as on
  Linux.

## Non-goals

- Beating timing-based VM detection (CPUID/RDTSC exit timing) in the first version. That needs
  KVM patches. It may come later.
- Turning the owner's real install into a honeypot. A deliberate honeypot gets its own
  disposable install (see Stealth).
- Snapshots of the Windows disk. It's the owner's data on a passed-through raw device.
- Looking Glass or a host-side viewer. The monitors are on the 5070 and go to Windows.

## Anti-goals (failure even if it "works")

- Windows can no longer boot on bare metal, loses activation, or rebuilds shader caches.
- The keyboard gets bricked during a firmware update that passes through the relay.
- A human loses the ability to pause Claude or see what Claude is doing.
- The host regularly needs a cold power cycle (the Blackwell reset bug).

## Facts found (2026-12-06, read-only)

- **IOMMU groups:** the 5070 (`<gpu-pci>` and its audio function) is its own group, alone. The NVMe controller
  (<nvme-pci>, Lexar NQ700) is its own group, alone. Each USB controller has its own group. No ACS
  override is needed.
- **TheOS root:** the USB "Mass Storage" drive (sda). The NVMe is free to hand over.
  `/mnt/win/TheOS-*` is unreachable from Linux while the VM runs.
- **Disk state:** no BitLocker. Hibernation/Fast Startup was off when checked on 12-05.
- **Monitors:** all three connected monitors and the HD60 X capture card are on the 5070
  (card1). The iGPU (card2) has nothing connected.
- **Hardware:** 8 cores / 16 threads, 32 GB RAM.
- **Reset bug:** RTX 50 cards can fail FLR or D3cold→D0 after guest shutdown, and then need a
  host power cycle. This is reported on the 5070 and 5070 Ti. Workarounds:
  - empty `reset_method`;
  - avoid nvidia-drm modeset on the passed card;
  - kernel choice (a 7.0 regression is reported).

  None is proven.

## Approaches considered (input)

- **A. usbredir proxy with a filter (chosen by the owner).** QEMU `usb-redir` connects over a
  socket to a relay on the host. The relay owns the real device through usbfs and forwards
  every USB transfer both ways. It parses keyboard interrupt-IN reports with the device's HID
  report descriptor, and it holds back only TheOS hotkeys.
- **B. `dummy_hcd` gadget clone.** Needs a custom kernel module, and the gadget stack is
  fragile at high polling rates.
- **C. USB controller passthrough.** TheOS sees no input, so the pause key would depend on
  Windows. Rejected.

## Design

### 1. Mode switch: boot-time "VM mode" (Claude's call; the boot entry needs the owner's OK)

A NixOS specialisation `windows-vm` adds a boot menu entry. In that entry:

- vfio-pci claims `<gpu-pci>`, `<gpu-audio-pci>` and `<nvme-pci>` at boot (ids from `/etc/theos-local`), and
  the nvidia modules don't load;
- the host desktop (Hyprland) runs on the iGPU: headless when no monitor is on a motherboard
  port, and showing the cockpit when one is plugged in (hotplug);
- `theos-vm-windows.service` starts the VM.

Why boot time rather than hot switching: the reset bug makes handing the card back to Linux
unreliable, and Hyprland would also have to move off the NVIDIA card. **Returning to normal
TheOS means a reboot.** Hot switching can be tried later, behind the reset-bug tests.

### 2. VM definition (`nix/modules/vm/windows.nix`, plain QEMU under systemd, QMP socket)

- **Firmware and TPM:** OVMF with Secure Boot and Microsoft keys enrolled. Its vars file
  lives in `/var/lib/theos/vm/`.
  - The TPM is `tpm-passthrough` of the host fTPM (`/dev/tpm0`, CRB, TPM 2.0), using the
    tpm-tis frontend; check which frontends QEMU allows with passthrough.
  - TheOS uses no TPM (checked 12-06: nothing in the flake, no TPM hwrng), so the guest gets
    it to itself. Windows sees the same endorsement key, so Hello and device identity
    should hold.
  - PCR values differ because OVMF measures different firmware. Anything sealed to PCRs
    won't unseal in the VM. BitLocker isn't in use.
  - Malware in the guest can use or clear the real TPM.
  - Windows boots from its own ESP on the NVMe, read through the passed controller. Nothing on
    the host writes that ESP. Windows only writes boot entries to the VM's own NVRAM.
- **CPU:**
  - `-cpu host,topoext`, 6 cores / 12 threads, pinned;
  - the host keeps 2 cores / 4 threads (cores 0 and 1 and their SMT siblings);
  - `kvm=on`, with no tricks to hide the hypervisor.
- **Memory:** 24 GB as 1 GiB hugepages, reserved on the kernel command line of the
  `windows-vm` entry. The host keeps about 8 GB. The GPU LLM isn't available in VM mode, so
  the host is light (Claude Code, cockpit server, relay, theosd).
- **SMBIOS:** `-smbios file=` with the host's type 0/1/2/3/4/17 tables, so the system UUID,
  board and serials match bare metal.
- **Devices:**
  - vfio-pci for the GPU, with `x-pci-sub-vendor-id` and `x-pci-sub-device-id` set to the
    real values, so the cache keys match;
  - vfio-pci for the NVMe;
  - `usb-redir` chardevs, one per relayed device (Claude's input rides on these too);
  - one NIC on the LAN bridge for internet and the Bridge app (`e1000e` with stealth on; see
    Owner decisions).
- **Pause key:** the VM runs as a system service, not in Claude's process tree. Super+Escape
  freezes Claude, and the owner's Windows keeps running.

### 2b. Wi-Fi and Bluetooth passthrough (owner, 12-06)

Goal: Windows keeps its own pairings and networks, so passkeys (phone-as-passkey over BLE),
Bluetooth controllers and headsets work as on bare metal.

- **Wi-Fi:** Realtek RTL8851BE, PCIe <wifi-pci>, IOMMU its own group (alone apart from its bridge),
  `reset_method` flr. It goes to vfio-pci at VM start, the same way as the NVMe. The host
  doesn't use it (the host is on Ethernet `<lan-if>`; `<wifi-if>` is down). Windows gets the same
  MAC and its saved networks.
- **Bluetooth:** not part of the Wi-Fi PCI device. It is the combo card's USB half,
  `<bt-vid:pid>`, on chipset USB port `<bt-port>` (controller <usb-ctrl-pci>). That controller also carries the
  keyboard, so the controller can't be passed whole.
  - The device is passed whole with QEMU `usb-host,hostbus=<bt-bus>,hostport=<bt-port>` on the VM's xHCI. It
    doesn't go through the relay: interface 1 has isochronous (SCO voice) endpoints, and the
    device carries no host-keyboard traffic.
  - Windows sees the same adapter (same BD_ADDR), so its stored link keys keep paired
    controllers and headsets working.
  - In `windows-vm` mode the host turns Bluetooth off (`hardware.bluetooth.enable = false`,
    `btusb` blacklisted), so bluez never fights QEMU for the device.
- **Pause-key caveat:** only the wired Apex Pro is filtered. A Bluetooth keyboard paired in
  Windows would send Super+Escape straight to Windows. The pause stays reachable through
  the Bridge's pause button and through a monitor on an iGPU port.
- **Capture caveat:** while Windows uses its own Wi-Fi, that traffic never crosses the host,
  so `theos vm pcap` on the tap doesn't see it. The internet path is the owner's choice (see
  Owner decisions).

### 3. Input relay (`crates/theos-usbrelay`, Rust)

- A man-in-the-middle on the usbredir protocol:
  - QEMU's `usb-redir` socket ↔ the relay ↔ a usbredirhost instance (the libusbredirhost
    library) that owns the real device.
  - The relay parses the usbredir packet stream (header: type, length, id), so all USB
    semantics stay in the tested upstream library.
- **Selection:** devices are chosen by **physical port path** in `/etc/theos-local`, not by
  VID:PID. When the keyboard re-enumerates as a bootloader with a new PID during a GG firmware
  update, the relay proxies the new device on the same port with no filtering.
  - The relay must never drop or reorder transfers during that window. It logs the
    re-enumeration to the bus.
- **Hotkeys:**
  - On a keyboard interface (HID boot or NKRO, decoded from the report descriptor), the relay
    tracks pressed keys.
  - When Super+Escape is detected:
    - it calls TheOS's pause path;
    - it sends Windows an all-keys-released report;
    - it suppresses that chord.
  - The hotkey list is configurable. Only the pause key is in it at first.
- **Human-input signal:** the relay publishes "human input at T" on the bus. The 3-second
  lockout then works for VM input too.
- **Policy:** full read/write passthrough, including GG profile, actuation and firmware writes
  (owner decision, 12-06). The machine.md rule "never write keyboard onboard memory" still
  applies to Claude, not to the owner's GG.
- **Latency target:** under 0.5 ms added at 1 kHz. Measure it.

### 4. Claude's input into the VM: through the human's own devices (owner, 12-06)

Malware may analyse input devices, so Claude's input must use the **same devices and
drivers as the human's keyboard and mouse**. There is no synthetic or QEMU input device.

- Each relay instance (the keyboard and the mouse) takes injection commands on a control
  socket. It writes them as extra interrupt-IN reports on the real device's own endpoint,
  encoded in that device's report layout.
- **Keyboard:** each report sent is the human's currently held keys plus Claude's keys, so
  modifiers the human holds stay correct.
- **Mouse:** reports are relative, using the device's own X/Y fields. Claude's buttons are
  OR'ed with the human's held buttons.
- **Timing:** human-like timing with jitter, at the device's own report cadence.
- **Absolute positioning:** the XM2 is a relative mouse, and Windows pointer acceleration
  bends relative moves. `theos input --vm click X Y` therefore runs a closed loop: read the
  cursor position from the Bridge (`GetCursorPos`), move by the delta, re-read, correct
  (at most 5 iterations), then click.
- The pause chord can't be injected.
- Injection refuses during the human lockout and while a game on the owner's online list
  is in the foreground (ask first, as with the memory rule).

### 5. TheOS Bridge (Windows app, Rust, WebView2)

- **Host side:** in VM mode a small HTTPS/WebSocket server is bound **only** to the host-only
  bridge. It serves:
  - the terminal (a tmux attach over a websocket, in xterm.js);
  - the HANDS action log;
  - vitals;
  - pause and resume.

  It authenticates with a per-boot token, which reaches Windows over a virtio-serial port.
- **Windows side:**
  - a window and a tray icon;
  - a pause button that works exactly like Super+Escape;
  - **eyes:** DXGI Desktop Duplication screenshots and a UI Automation tree, served to the
    host on request (`theos vm shot`, `theos vm ui`). A visible indicator shows whenever
    Claude captures.
- **On bare metal:** the app finds no host, stays idle and says so.
- **Install:** virtio-win drivers (net, serial) and the signed Bridge installer. These are
  changes to the owner's Windows, and the owner requested them.

### 5b. Bridge input is untrusted unless a human's hands are on the real devices (Claude, 12-06)

Malware in the guest can read the Bridge key. These Bridge actions are therefore accepted only
if the relay saw **real** keyboard or mouse input (from `usbrelay:*` sources, at the USB level,
which software in the guest can't fake) within the last 2 s:

- terminal keystrokes;
- answering asks;
- presence;
- resume.

Pause is always accepted, because that is the safe direction. Anything refused is logged on
the bus (`sys.warn`, "Bridge input without human hands").

### 6. Safety checks before every VM start

- Refuse if the NVMe is mounted on the host.
- Read (ro) the NTFS dirty flag and the hiberfil header, and refuse if Windows is hibernated
  or Fast Startup is on.
- Run `theos boot-check` after anything boot-related.

### 7. Stealth profile (default on, switch: `theos.vm.windows.stealth`)

| Tell | Fix |
|---|---|
| CPUID hypervisor bit, leaf 0x40000000 "KVMKVMKVM" | `-cpu host,-hypervisor,kvm=off`, no `hv_*` enlightenments (costs a few % in timer and interrupt overhead; measure with stealth off and on) |
| SMBIOS "QEMU"/"Bochs" | the host tables, copied (already in 2) |
| ACPI OEM ids BOCHS/BXPC | `-machine q35,x-oem-id=…,x-oem-table-id=…` set to the host's values from `/sys/firmware/acpi/tables` |
| OVMF FirmwareVendor "EDK II", boot logo, strings | OVMF built in Nix with patched vendor strings |
| Red Hat PCI ids (1b36/1af4): qemu-xhci, virtio, pcie-root-port | `nec-usb-xhci`, `e1000e` NIC with a MAC under a real vendor OUI, `ioh3420` root ports; no virtio devices |
| QEMU USB `usb-kbd`/`usb-tablet` ("QEMU" strings) | never present (stealth on or off); Claude's input is injected into the relayed real devices' report streams (see 4) |
| Bridge app and virtio-serial | the Bridge talks over the e1000e host-only link and installs under a neutral name |
| Disk and GPU | real (vfio), already undetectable |
| Intel Q35 chipset on an AMD CPU | **remains**; QEMU has no AMD chipset model. Documented |
| CPUID/RDTSC exit timing | **remains** (non-goal for v1) |

Verify with the standard anti-VM check suites (pafish, al-khaser). Downloading them needs the
owner's OK each time, and they run only inside the VM.

**Capture from outside the guest:**

- memory: `dump-guest-memory` over QMP, or a pause and a read of QEMU's guest RAM;
- network: pcap on the tap.

The NVMe is passed through raw, so the host can't watch disk writes as they happen. Do disk
forensics afterwards from a read-only mount.

**Real install vs honeypot:**

- The real install has the owner's signed-in accounts and a raw disk with no snapshot.
- Malware in it also runs on the next bare-metal boot, with the real TPM and firmware access.

So stealth on the real install is for catching an *accidental* infection. A deliberate
honeypot runs a separate disposable Windows on a qcow2:

- the same stealth profile, the passed GPU optional;
- snapshot and revert;
- network on a quarantine VLAN (the IoT VLAN plan's switch).

**Side effect:** stealth also hides the VM from anti-cheat. Playing VM-banned games through it
breaks those games' terms and risks bans; that's the owner's call. Claude still asks before
touching any online game.

## Verification

1. **Shader caches:**
   - before the first VM boot, record the NVIDIA `DXCache` and `GLCache` file list, sizes and
     hashes, and the Steam `shadercache`, from a read-only mount;
   - after a VM session and one game launch, the old files are unchanged and nothing big was
     added.
2. **Activation:** `slmgr /xpr` shows activated in both the VM and on bare metal.
3. **Bare metal:** the owner boots Windows natively afterwards and it works.
4. **Reset bug:**
   - VM start, stop, start three times, and a guest reboot;
   - try `reset_method` empty and the default;
   - if the card dies, document it and keep the reboot-to-return mode.
5. **Relay:**
   - typing and polling-rate test;
   - Super+Escape pauses Claude and Windows sees no stuck keys;
   - GG reads and writes the lighting;
   - a firmware update passes through (only when GG offers one; owner-initiated).
6. **Bridge:**
   - the terminal works;
   - the pause button freezes Claude;
   - the capture indicator shows.

## Owner decisions and open items

- Decided: approach A; full GG read/write including firmware; Claude may drive the VM; 24 GB
  RAM; TPM passthrough; stealth (12-06). Claude's input is injected through the human's own
  devices and drivers, with no synthetic device (12-06).
- **Cockpit location in VM mode: both (owner, 12-06).**
  - The Bridge always carries the cockpit.
  - When a monitor is connected to an iGPU (motherboard) port, Hyprland on the iGPU shows the
    cockpit there too, for debugging. It follows hotplug: no monitor means headless.
- **Windows' internet path: over the host, captured passively (owner, 12-06: "as long as it
  isn't detectable").**
  - One `e1000e` NIC, its tap bridged onto the LAN (`br0` takes over `<lan-if>` in
    `windows-vm`). Windows gets DHCP from the real router and sees the real gateway, with
    no QEMU user-net (10.0.2.x) tells.
  - Capture is passive (AF_PACKET on the tap) and never in the traffic path.
  - No TLS interception: a MITM certificate or proxy is detectable. Session keys can come
    from an outside memory dump if needed.
  - Wi-Fi stays passed through but doesn't auto-connect.
  - The Bridge uses the same NIC. Its listener is on `br0`, and an nftables bridge-family
    rule accepts its port only from the VM's tap.
  - Remaining tell: an Intel NIC model on a board whose real NIC is a Realtek RTL8111.
- **Recommended before the first VM boot:** the owner makes a Windows restore point or a disk
  image. A passed-through disk has no snapshot.
- **Known side effects:** the VM's NIC is a new adapter to Windows.
- The boot menu entry `windows-vm` needs the owner's OK (the guard asks).

## Left to the builder

- The exact QEMU flags.
- The details of the usbredir packet parser.
- The cockpit web server shape.
- The Bridge UI layout.
- Hugepage handling.
