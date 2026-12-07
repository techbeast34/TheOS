# Windows VM with Full Passthrough: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Boot the owner's Windows NVMe as a stealthy VM with the 5070, NVMe and fTPM passed
through. USB input is proxied byte-for-byte through a relay that keeps Super+Escape for
TheOS. The cockpit and Claude's eyes and hands reach Windows through a Bridge app.

**Architecture:**
- A NixOS specialisation `windows-vm` binds the GPU to vfio-pci at boot, reserves 24 × 1 GiB
  hugepages, and runs plain QEMU under systemd. Its argv comes from a pure, tested Rust
  generator (`theos vm args`).
- `theos-usbrelay` is a new crate. It sits between QEMU's `usb-redir` socket and
  `usbredirect`, which owns the real device. It filters only the pause chord, and it injects
  Claude's input into the real devices' own report streams (no synthetic device).
- theosd gets a key-checked listener on the host-only link. The Windows Bridge (Rust, wry/
  WebView2) loads the existing cockpit page from it, and answers screenshot and
  UI-Automation requests.

**Tech Stack:**
- Host: Rust (tokio, axum 0.8, clap 4, serde), usbredir 0.15 (`usbredirserver`),
  QEMU 10.2, OVMF (edk2), NixOS specialisations.
- Windows: Rust `x86_64-pc-windows-gnu` (cross-built in Nix), `wry`, `windows` crate
  (DXGI Desktop Duplication, UI Automation).

**Spec:** `docs/superpowers/specs/2026-12-06-windows-vfio-design.md`

## Global Constraints

- VM memory: 24 GiB as 1 GiB hugepages (`hugepagesz=1G hugepages=24` on the `windows-vm` entry
  only). VM CPU: 6 cores / 12 threads, pinned. The host keeps cores 0–1 and their SMT siblings.
- The GPU (`<gpu-pci>`, `<gpu-audio-pci>`) is bound to vfio-pci at boot in `windows-vm`. The NVMe (<nvme-pci>)
  and the Wi-Fi card (<wifi-pci>, RTL8851BE) are bound at VM start, **after** the read-only
  preflight. Bluetooth (USB `<bt-vid:pid>`, port `<bt-port>`) is passed whole with QEMU `usb-host` by
  port, not through the relay; the host's Bluetooth is off in `windows-vm`. PCI addresses, ids, USB port paths
  and MACs live in `/etc/theos-local`, never in the public repo.
- `-cpu host`; SMBIOS from `/sys/firmware/dmi/tables`; GPU `x-pci-sub-vendor-id` and
  `x-pci-sub-device-id` set to the real values.
- TPM: `tpm-passthrough` of `/dev/tpm0` (tpm-tis frontend). No swtpm.
- OVMF with Secure Boot and Microsoft keys. Nothing on the host writes the NVMe ESP.
- The VM runs as a system service, outside Claude's process tree. Pause freezes Claude, not
  Windows.
- The relay forwards everything byte-for-byte, including GG and firmware traffic (owner
  decision, 12-06). The only thing it filters is the Super+Escape chord.
- Stealth (`theos.vm.windows.stealth`, default `true`) means the guest sees:
  - no hypervisor CPUID bit and no `hv_*` enlightenments;
  - host ACPI OEM ids;
  - a patched OVMF FirmwareVendor;
  - `nec-usb-xhci`, `e1000e` and `ioh3420` devices;
  - no virtio devices and no QEMU USB input devices.
- Boot entry changes need the owner's OK (the guard asks). Run `theos boot-check` after every
  `theos gen switch`.
- Downloading pafish or al-khaser needs the owner's OK each time. Run them only inside the VM.
- Commit messages end with the session attribution lines. Use branches and PRs to `upstream`.
  Never rewrite history.

## Review Focus

1. **Super chords that aren't the pause chord** (Super+E, Super alone, Super+Shift+S) must
   reach Windows unchanged. Only Super+Escape is withheld. Pinned in Task 2 and Task 3.
2. **A long-held key across the chord:** after a suppressed chord, Windows gets an all-keys-up
   report. The human's next real report then restores the true state, with no stuck Super.
   Pinned in Task 3.
3. **The relay crashes or is stopped:**
   - `usbredirserver` exits, and the kernel HID driver rebinds;
   - Hyprland's `bind = $mod, Escape, exec, theos toggle` works again.

   Pinned in Task 4 (systemd `Restart=always`, plus a test that the release path runs on
   drop).
4. **Windows is hibernated or uncleanly shut down when the VM starts:** the preflight refuses,
   and the NVMe stays on the host `nvme` driver. Pinned in Task 7.
5. **The Bridge listener from the LAN:** it binds only the host-only address, returns 401
   without the key, and is unreachable on the LAN address. Pinned in Task 10.

---

## Milestone 1: Input relay (testable against the scratch qcow2 VM, no passthrough)

### Task 1: usbredir framing parser

**Files:**
- Create: `crates/theos-usbrelay/Cargo.toml`, `crates/theos-usbrelay/src/lib.rs`,
  `crates/theos-usbrelay/src/proto.rs`
- Modify: `Cargo.toml` (workspace members += `crates/theos-usbrelay`)
- Test: `crates/theos-usbrelay/src/proto.rs` (`#[cfg(test)]`)

**Interfaces:**
- Produces:
  - `pub struct Header { pub ty: u32, pub len: u32, pub id: u64 }`
  - `pub struct Framer { ids64: bool }`
  - `Framer::new() -> Framer`
  - `Framer::push(&mut self, bytes: &[u8]) -> Vec<Packet>`
  - `pub struct Packet { pub hdr: Header, pub raw: Vec<u8> }` (raw = header + body, exactly as
    received)
  - `pub fn note_hello(&mut self, pkt: &Packet)`, which flips `ids64` once both sides'
    hellos advertise `cap_64bits_ids`
  - consts `HELLO=0`, `DEVICE_CONNECT=1`, `DEVICE_DISCONNECT=2`, `INTERFACE_INFO=4`,
    `EP_INFO=5`, `CONTROL_PACKET=100`, `INTERRUPT_PACKET=103`
  - `pub fn interrupt_payload(pkt: &Packet) -> Option<(u8 /*endpoint*/, &[u8])>`
  - `pub fn interrupt_packet(id: u64, ep: u8, data: &[u8], ids64: bool) -> Vec<u8>`

Verify the constants, the hello capability bit, and the 8-byte `interrupt_packet_header`
(endpoint u8, status u8, length u16 LE) against `usbredirproto.h` from `nixpkgs#usbredir.dev`
before writing the tests.

- [ ] **Step 1: Write the failing tests**
  - `split_across_pushes`: a 16-byte interrupt packet pushed as 5 + 11 bytes gives exactly
    one `Packet`, and its `raw` equals the input.
  - `ids_switch_to_64bit_after_both_hellos`: headers become 16 bytes after both hellos carry
    the cap.
  - `interrupt_roundtrip`: `interrupt_payload(&parse(interrupt_packet(7, 0x81, &[8,0,0x29,0,0,0,0,0], false)))`
    returns `(0x81, [8,0,0x29,0,0,0,0,0])`.
- [ ] **Step 2:** `cargo test -p theos-usbrelay proto`. Expect FAIL (missing items).
- [ ] **Step 3:** Implement in `proto.rs`. Little-endian throughout. The framer buffers
  partial input.
- [ ] **Step 4:** `cargo test -p theos-usbrelay proto`. Expect PASS.
- [ ] **Step 5:** Commit: "usbrelay: usbredir framing parser".

### Task 2: HID keyboard decoder and chord detector

**Files:**
- Create: `crates/theos-usbrelay/src/hid.rs`,
  `crates/theos-usbrelay/tests/fixtures/apex-pro-*.bin`
- Test: `crates/theos-usbrelay/src/hid.rs`

**Interfaces:**
- Produces:
  - `pub struct KbdLayout` (modifier byte offset, key array offset and length, or an NKRO
    bitmap offset and range; report id if present)
  - `pub fn parse_report_descriptor(desc: &[u8]) -> Vec<KbdLayout>`, one per keyboard
    report id on that interface
  - `pub fn pressed(layout: &KbdLayout, report: &[u8]) -> BTreeSet<u8>` (HID usage ids, with
    modifiers as 0xE0–0xE7)
  - `pub fn release_all(layout: &KbdLayout) -> Vec<u8>` (an all-zero report with the right
    id and length)
  - `pub struct Chord(BTreeSet<u8>)`
  - `pub const PAUSE: [&[u8]; 2] = [&[0xE3, 0x29], &[0xE7, 0x29]]` (LGUI or RGUI + Escape)

- [ ] **Step 1: Capture the fixtures.** Copy
  `/sys/bus/hid/devices/*/report_descriptor` of each Apex Pro interface and the mouse into
  `tests/fixtures/` (they aren't sensitive).
- [ ] **Step 2: Write the failing tests**
  - `boot_kbd_super_escape`: the boot-protocol descriptor fixture and report
    `[0x08,0,0x29,0,0,0,0,0]` give `{0xE3,0x29}`.
  - `nkro_super_escape`: the Apex Pro NKRO fixture, with the Escape bit and the LGUI bit set,
    gives `{0xE3,0x29}`.
  - `super_e_is_not_pause`: `{0xE3,0x08}` doesn't match `PAUSE`.
  - `non_keyboard_interface_yields_none`: the mouse descriptor gives `vec![]`.
- [ ] **Step 3:** Implement a minimal item parser (Usage Page, Usage Min/Max, Report Size,
  Count, ID, Input main items) for usage page 0x07 only.
- [ ] **Step 4:** `cargo test -p theos-usbrelay hid`. Expect PASS.
- [ ] **Step 5:** Commit: "usbrelay: HID keyboard decoder and pause chord".

### Task 3: Relay core with filter

**Files:**
- Create: `crates/theos-usbrelay/src/relay.rs`
- Test: `crates/theos-usbrelay/src/relay.rs`

**Interfaces:**
- Consumes: Task 1's `Framer`, `interrupt_payload` and `interrupt_packet`; Task 2's
  `parse_report_descriptor`, `pressed`, `release_all` and `PAUSE`.
- Produces:
  - `pub trait Hooks: Send { fn pause(&mut self); fn human_input(&mut self); }`
  - `pub async fn relay<A, B, H>(qemu: A, dev: B, layouts: HashMap<u8 /*ep*/, Vec<KbdLayout>>, hooks: H) -> Result<()>`
    with `A, B: AsyncRead + AsyncWrite + Unpin`

Behaviour:
- Everything goes from `qemu` to `dev` unchanged.
- From `dev` to `qemu`, everything is unchanged except interrupt packets on a keyboard
  endpoint. For those:
  - every one counts as `human_input()`, debounced to at most one call per 500 ms;
  - if the newly pressed set includes a `PAUSE` chord: call `pause()`, send
    `release_all` (same id) in its place, and suppress further reports until the chord keys
    are all released;
  - then forward normally again.
- Use the layouts the parent learns from `/sys`; don't parse descriptors off the wire.

- [ ] **Step 1: Write the failing tests**, using `tokio::io::duplex`:
  - `passthrough_is_byte_identical`: 1,000 random non-interrupt packets come out equal and in
    order.
  - `pause_chord_suppressed`: Super down, Super+Esc, Esc up, Super up. Expect one `pause()`;
    QEMU gets Super down, then one release-all, then nothing until all keys are up, then
    normal.
  - `super_e_passes`: Super+E reaches QEMU byte-identical, and `pause()` count = 0.
  - `held_key_restored`: holding A, then the chord, then releasing the chord. QEMU's next
    report after the suppression contains A.
- [ ] **Step 2:** `cargo test -p theos-usbrelay relay`. Expect FAIL.
- [ ] **Step 3:** Implement with two tasks (one per direction) sharing `Framer` state for
  hello caps.
- [ ] **Step 4:** `cargo test -p theos-usbrelay relay`. Expect PASS.
- [ ] **Step 5:** Commit: "usbrelay: relay with pause-chord filter".

### Task 4: Port-following daemon binary and theosd hooks

**Files:**
- Create: `crates/theos-usbrelay/src/main.rs`, `crates/theos-usbrelay/src/port.rs`
- Modify: `crates/theos/src/daemon/http.rs` (new `POST /api/human-input`),
  `crates/theos/src/daemon/humaninput.rs` (a shared `note_human(hub, source)`)
- Test: `port.rs` (fake sysfs in a tempdir); `http.rs` route test

**Interfaces:**
- Produces:
  - CLI `theos-usbrelay --port <sysfs port path e.g. 1-2> --listen /run/theos/usbrelay/<name>.sock`
  - `pub fn resolve(sysfs_root: &Path, port: &str) -> Option<UsbDev { busnum, devnum, vid, pid, hid_descs: HashMap<u8, Vec<u8>> }>`
  - theosd `POST /api/human-input {"source":"usbrelay:<name>"}`, which sets
    `hub.last_human_ms` exactly as evdev activity does
- Hooks implementation: `pause()` posts the existing cockpit message
  `{"type":"pause","op":"toggle"}` to theosd, the same path as Super+Escape.

Behaviour:
- QEMU connects as a client (`reconnect=1`).
- For each connection, the relay:
  - resolves the port;
  - spawns `usbredirserver -p <ephemeral> <busnum>-<devnum>` on 127.0.0.1;
  - runs `relay()`.
- When the device disappears (`DEVICE_DISCONNECT`, or the server exits), it closes the QEMU
  side, waits for any device on the same port (the bootloader PID included), and resumes.
  It emits `vm.usb` events for disconnect and re-attach.
- When no layouts are found (a bootloader), it forwards with an empty layout map, so nothing is
  filtered.

- [ ] **Step 1: Write the failing tests**
  - `resolve_reads_busdev_and_hid`: a tempdir sysfs tree gives the right ids and descriptors.
  - `resolve_follows_new_pid_on_same_port`: a tree rewritten with a new PID on the same port
    resolves to the new PID.
  - `human_input_route_updates_last_human`: POST, then `hub.last_human_ms` > 0.
- [ ] **Step 2:** `cargo test -p theos-usbrelay port && cargo test -p theos human_input_route`.
  Expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run the same tests. Expect PASS.
- [ ] **Step 5: Live check** against the existing scratch VM
  (`/mnt/win/TheOS-VM/windows-11.qcow2`; NVMe mounted rw per the 12-05 notes), using a
  `-chardev socket,id=kbd,path=…,reconnect=1 -device usb-redir,chardev=kbd`:
  - typing works in the guest;
  - Super+Escape toggles pause (`theos log -k human.` shows it) and the guest gets no stuck
    Super;
  - `systemctl stop theos-usbrelay@kbd` brings back host typing, and Super+Escape works through
    Hyprland;
  - SteelSeries GG in the guest sees the keyboard and can read and change the lighting.

  Ask the owner (`theos handoff`) to type for the latency feel.
- [ ] **Step 6:** Commit: "usbrelay: port-following daemon, theosd human-input route". Open
  a PR.

## Milestone 2: VM mode

### Task 5: Injection into the relayed device streams (replaces the synthetic device, owner 12-06)

**Files:**
- Modify: `crates/theos-usbrelay/src/hid.rs` (encoders, mouse layout),
  `crates/theos-usbrelay/src/relay.rs` (injector), `crates/theos-usbrelay/src/main.rs`
  (`--control`)
- Create: `crates/theos-usbrelay/src/inject.rs` (control protocol, timing)
- Test: the same files

**Interfaces:**
- Consumes: Task 2's `KbdLayout`/`pressed`; Task 3's `relay()`/`Filter`; Task 4's daemon.
- Produces:
  - `hid::encode(layout: &KbdLayout, keys: &BTreeSet<u8>) -> Result<Vec<u8>>` (the inverse of
    `pressed`; errors when an array field overflows);
  - `hid::MouseLayout` and `hid::parse_mouse_layouts(desc) -> Vec<MouseLayout>` (button
    bitmap, relative X/Y with size and logical range, wheel);
  - `hid::encode_mouse(l, buttons: u8, dx: i32, dy: i32, wheel: i8) -> Vec<u8>` (clamped to
    the logical range);
  - `relay()` takes an `mpsc::Receiver<Inject>`. Injected reports go QEMU-bound on the real
    device's endpoint. A keyboard report is the human's held set for that (ep, rid) **plus**
    Claude's keys. Mouse buttons are OR'ed with the human's held buttons. Larger moves are
    split into steps within the logical range.
  - Control socket `--control /run/theos/usbrelay/<name>.ctl`, JSON lines, each answered
    `{"ok":true}` or `{"ok":false,"error":…}`:
    - `{"keys":["ctrl","l"]}` (a chord: press in order, release in reverse)
    - `{"text":"…"}`
    - `{"move":[dx,dy]}`
    - `{"button":"left","action":"click|down|up"}`
    - `{"scroll":n}`
  - Timing: key hold 40–90 ms and inter-key gap 70–160 ms, uniform jitter (seedable for
    tests). Mouse steps go at the device's `bInterval`.
  - Refusals:
    - an injected set containing a PAUSE chord;
    - a device with no matching layout (for example a bootloader): "not injectable".
- Verify in QEMU's `hw/usb/redirect.c` (`nix build nixpkgs#qemu.src`) how the usbredir
  packet id of device-to-QEMU interrupt packets is used while interrupt receiving is on.
  Pick the injected packet's id so that QEMU accepts it, and write down the evidence.

- [ ] **Step 1: Write the failing tests**
  - `encode_inverts_pressed` (boot and NKRO fixtures).
  - `encode_overflow_errors` (7 keys on a 6-key array).
  - `xm2_mouse_layout` (the XM2 fixture: 8 buttons, X/Y 16-bit relative, −32767..32767,
    wheel).
  - `injected_key_merges_human_shift`: the human holds Shift, Claude sends `a`, and QEMU sees
    Shift+A then Shift alone.
  - `injected_reports_use_device_endpoint`.
  - `pause_chord_injection_refused`.
  - `large_move_is_split`.
  - `mouse_button_or_human`.
  - `text_timing_within_bounds` (seeded, paused time).
  - `bootloader_not_injectable`.
- [ ] **Step 2:** Run. Expect FAIL. **Step 3:** Implement. **Step 4:** Run. Expect PASS.
- [ ] **Step 5:** Commit: "usbrelay: inject Claude's input into the real devices' streams".

### Task 6: QEMU argv generator `theos vm args`

**Files:**
- Create: `crates/theos/src/vm/mod.rs`, `crates/theos/src/vm/args.rs`,
  `crates/theos/src/vm/acpi.rs`
- Modify: `crates/theos/src/lib.rs`, `crates/theos/src/cli/mod.rs` (`Cmd::Vm { cmd: vm::VmCmd }`)
- Test: `args.rs`, `acpi.rs`

**Interfaces:**
- Produces:
  - `pub struct VmConfig { gpu: Vec<PciDev{addr, sub_vendor, sub_device}>, nvme: String, mem_gib: u32 /*24*/, vcpus: Vec<u32>, usb: Vec<RelayDev{name, sock}>, wifi: Option<String> /*pci addr*/, bt_port: Option<(u8 /*bus*/, String /*port*/)>, nic_mac: String, lan_bridge: String, bridge_if: String, ovmf_code: String, ovmf_vars: String, stealth: bool }`,
    loaded from `/etc/theos/vm-windows.json` (written by Task 8's module)
  - `pub fn qemu_args(c: &VmConfig, smbios: &Path, acpi_ids: Option<(String,String)>) -> Vec<String>`
  - `pub fn host_acpi_ids(facp: &[u8]) -> (String /*OEMID bytes 10..16*/, String /*OEM table id 16..24*/)`
  - CLI `theos vm args`, which prints `{"argv":[…]}`

- [ ] **Step 1: Write the failing tests** (`args`):
  - `memory_is_24g_hugepages`: contains `memory-backend-file,id=mem,size=24G,mem-path=/dev/hugepages1G,share=off,prealloc=on`.
  - `gpu_subids_passed`: `vfio-pci,host=<gpu-pci>,…,x-pci-sub-vendor-id=…`.
  - `wifi_passthrough`: `vfio-pci,host=<wifi-pci>` when `wifi` is set.
  - `bt_usb_host_by_port`: `usb-host,bus=xhci.0,hostbus=<bt-bus>,hostport=<bt-port>` when `bt_port` is set,
    and no usbredir chardev for it.
  - `tpm_passthrough`: `-tpmdev passthrough,id=tpm0,path=/dev/tpm0,cancel-path=/dev/null` and `tpm-tis,tpmdev=tpm0`.
  - `smbios_file`: `-smbios file=<path>`.
  - `stealth_cpu`: with stealth, `-cpu host,-hypervisor,kvm=off,topoext=on` and no `hv_`
    substring anywhere; without stealth, it has `hv_time`, `hv_stimer` and `hv_relaxed`.
  - `stealth_devices`: stealth argv has no `virtio`, no `qemu-xhci` and no `pcie-root-port`;
    it has `nec-usb-xhci`, `e1000e` and `ioh3420`.
  - `no_qemu_input_devices`: no `usb-kbd`, `usb-tablet` or `usb-mouse` with stealth on or
    off.
  - `stealth_acpi_ids`: `-machine q35,…,x-oem-id=ALASKA,x-oem-table-id=A M I` when
    `acpi_ids` is given.
  - `acpi.rs`: `host_acpi_ids` on a 36-byte fixture header returns the id strings.
- [ ] **Step 2:** Run `cargo test -p theos vm::`. Expect FAIL.
- [ ] **Step 3:** Implement. The QEMU `-machine` and `-cpu` property names must be checked
  against `qemu-system-x86_64 -machine q35,help` and `-cpu host,help` on QEMU 10.2.
- [ ] **Step 4:** Run. Expect PASS.
- [ ] **Step 5:** Commit: "vm: QEMU argv generator with stealth profile".

### Task 7: Preflight and NVMe binding, `theos vm preflight|bind|unbind`

**Files:**
- Create: `crates/theos/src/vm/preflight.rs`
- Test: `preflight.rs`

**Interfaces:**
- Produces:
  - `pub enum Ntfs { Clean, Hibernated, Unclean, Error(i32) }`
  - `pub fn classify_probe(exit: i32) -> Ntfs` (`ntfs-3g.probe --readonly`: 0 → Clean,
    14 → Hibernated, 15 → Unclean; confirm the codes against ntfs-3g's `probe` man page)
  - `pub fn preflight(nvme_pci: &str) -> Result<()>`, which refuses if:
    - any partition of that controller is mounted (`/proc/self/mountinfo`);
    - the probe isn't Clean;
    - `/dev/tpm0` is open by anything.
  - `pub fn bind_vfio(pci) / unbind_vfio(pci)`, using `driver_override` plus
    `drivers_probe` through sysfs. `theos vm bind|unbind` handles every device in the
    config's start-bound list (the NVMe, plus the Wi-Fi when set). They are rolled back in
    reverse order if one fails.

- [ ] **Step 1: Write the failing tests**
  - `probe_codes`.
  - `mounted_partition_refuses`, with a mountinfo fixture that has `/dev/nvme0n1p3`
    mounted.
  - `bind_writes_driver_override`, with a tempdir sysfs root.
  - `bind_rolls_back_on_failure`: the NVMe binds, the Wi-Fi fails, and the NVMe returns to
    `nvme`.
- [ ] **Step 2:** Run. Expect FAIL. **Step 3:** Implement. **Step 4:** Run. Expect PASS.
- [ ] **Step 5:** Commit: "vm: preflight (ro NTFS probe, mounts, TPM) and NVMe vfio binding".

### Task 8: NixOS module and `windows-vm` specialisation

**Files:**
- Create: `nix/modules/theos/vm-windows.nix`, `nix/pkgs/ovmf-stealth.nix`
- Modify: `nix/modules/theos/default.nix` (import), `nix/pkgs/theos.nix` (build
  `theos-usbrelay` too), `/etc/theos-local/default.nix` (local values, local repo commit)

**Interfaces:**
- Options under `theos.vm.windows`:
  - `enable`, `stealth` (default `true`), `memGiB` (24), `vcpus` (list);
  - `gpu` (list of `{addr, ids, subVendor, subDevice}`), `nvme` (addr);
  - `usb` (attrs name → port path), `wifi` (pci addr or null), `btPort` (`{bus, port}` or
    null), `nicMac`.
- Writes `/etc/theos/vm-windows.json` (Task 6's `VmConfig`).
- `specialisation.windows-vm.configuration`:
  - kernel params `amd_iommu=on iommu=pt vfio-pci.ids=<gpu ids> default_hugepagesz=1G hugepagesz=1G hugepages=24`;
  - `boot.blacklistedKernelModules = ["nvidia" "nvidia_drm" "nvidia_modeset" "nvidia_uvm" "nouveau" "nova_core" "btusb"]`,
    `hardware.bluetooth.enable = false`, and NetworkManager ignores `<wifi-if>`;
  - Hyprland on amdgpu;
  - `theos-usbrelay@<name>` units: `Restart=always`, `--control /run/theos/usbrelay/<name>.ctl`,
    `StateDirectory=theos/usbrelay`, `KillMode=control-group`,
    `ExecStopPost=theos-usbrelay release --port <port>`;
  - `br0` takes over `<lan-if>` (the host keeps its LAN IP on `br0`), and the VM tap joins it;
  - an nftables bridge-family rule allows the Bridge port only from the VM tap;
  - `theos-vm-windows.service`:
    - `ExecStartPre=theos vm preflight` and `theos vm bind`;
    - `ExecStart` = qemu with `theos vm args`, through a wrapper;
    - `ExecStopPost=theos vm unbind`;
    - not in the brain's cgroup.
- `ovmf-stealth.nix`: `OVMF.override`/`overrideAttrs`, adding
  `--pcd gEfiMdeModulePkgTokenSpaceGuid.PcdFirmwareVendor=L"<host vendor>"` (from
  theos-local), with Secure Boot and the MS-keys variant.

- [ ] **Step 1:** Build: `nix build .#nixosConfigurations.rig.config.system.build.toplevel --impure`,
  then check that `result/specialisation/windows-vm` exists and that its `kernel-params` has
  the values above.
- [ ] **Step 2:** In the normal entry, check that `nvidia` is still loaded and `hugepages` is
  absent (`result/kernel-params`).
- [ ] **Step 3: Before switching, explain it in the reply.** The new boot menu entry needs the
  owner's OK. Then run `theos gen switch` and `theos boot-check`; it must be green.
- [ ] **Step 4:** Commit: "vm: windows-vm specialisation, units, stealth OVMF". Open a PR.

### Task 9: First boot (owner-attended checklist)

Nothing is coded here. Every step needs a human present.

- [ ] **Step 1:** `theos ask` the owner to make a Windows restore point or disk image first,
  and wait for "done".
- [ ] **Step 2: Cache baseline.** From a read-only mount, hash
  `Users/*/AppData/Local/NVIDIA/DXCache`, `GLCache` and
  `Program Files (x86)/Steam/steamapps/shadercache` into
  `~/notes/vm/cache-baseline.json` (`theos vm cache-hash <root> > …`; a small subcommand in
  `vm/mod.rs`, with a test on a tempdir tree).
- [ ] **Step 3:** With the owner's OK, reboot into `windows-vm`. The VM boots Windows. Then
  check:
  - `slmgr /xpr` shows activated;
  - Device Manager shows the 5070 and the NQ700;
  - `tpm.msc` shows the same manufacturer as on bare metal;
  - Bluetooth: paired controllers and headsets reconnect without re-pairing, and a phone
    passkey sign-in works (the owner tests);
  - Wi-Fi: the adapter shows with the same MAC, set not to auto-connect; internet goes over
    the e1000e via the router (owner, 12-06).
- [ ] **Step 4:** The owner launches one game. Re-hash after shutdown: no baseline file
  changed, and new bytes are under 5% of the cache size. Record it in machine.md.
- [ ] **Step 5: Reset bug.**
  - Stop and start the VM 3×, plus one guest reboot, with the default `reset_method`.
  - If the GPU goes to `ffff`, set `reset_method` to empty and repeat.
  - Document the result.
- [ ] **Step 6:** The owner boots bare-metal Windows once and confirms it's normal.

## Milestone 3: Bridge

### Task 10: theosd Bridge listener and terminal websocket

**Files:**
- Create: `crates/theos/src/daemon/bridge.rs`, `cockpit/bridge.html`, `cockpit/bridge.js`
  (xterm.js from cdnjs, pinned version)
- Modify: `crates/theos/src/daemon/mod.rs` (spawn when `/etc/theos/vm-windows.json` exists)
- Test: `bridge.rs`

**Interfaces:**
- Produces: axum on the host's `br0` address, port 7443 (TLS, self-signed cert in `/var/lib/theos/vm/`). Every
  request needs `Authorization: Bearer <key>`; the key lives in
  `/var/lib/theos/vm/bridge.key` (32 random bytes, hex). Routes:
  - `/` and `/ws`, `/api/*`: the existing cockpit router;
  - `/bridge`: the cockpit plus a terminal pane;
  - `/term`: a websocket to a pty running `tmux attach -t <the session theos session uses>`;
  - `/eyes`: a websocket the Windows app holds open; Task 12 uses it.

- [ ] **Step 1: Write the failing tests**
  - `rejects_without_key` (401).
  - `accepts_with_key`.
  - `binds_only_br0_addr`: the listener's local address is the `br0` address, never
    `0.0.0.0`. The nftables rule (Task 8) limits the port to the VM tap.
- [ ] **Step 2:** Run. Expect FAIL. **Step 3:** Implement (pty via `libc::openpty`, as in
  existing code). **Step 4:** Run. Expect PASS.
- [ ] **Step 5: Live check.** From the LAN (the Pi, read-only `curl` over ssh),
  `https://<rig LAN IP>:7443` must fail to connect, while the VM connects.
- [ ] **Step 6:** Commit: "bridge: key-checked cockpit and terminal on the host-only link".

### Task 11: Windows Bridge app

**Files:**
- Create: `windows/bridge/Cargo.toml` (its own workspace, target `x86_64-pc-windows-gnu`),
  `windows/bridge/src/main.rs`, `src/eyes.rs`, `src/tray.rs`, `nix/pkgs/bridge-win.nix`
  (cross build plus an Inno Setup or NSIS installer, which embeds the key and the host cert
  fingerprint)
- Create: `crates/theos-bridge-proto/src/lib.rs` (shared serde types, tested on Linux)

**Interfaces:**
- Produces:
  - `enum EyesReq { Shot { scale: f32 }, UiTree { max_depth: u32 }, Invoke { path: String, action: String }, Cursor }`
  - `enum EyesResp { Png(Vec<u8>), Tree(serde_json::Value), Cursor { x: i32, y: i32 }, Ok, Err(String) }`

  Both are JSON over `/eyes`; PNG bytes are base64.
- Window: wry loads `https://<host br0 IP>:7443/bridge` (address baked in at install) with the key, and pins the cert
  fingerprint. Tray icon: idle, connected, or **red while Claude captures** (plus a toast
  "Claude is looking at the screen"; minimum 3 s red).
- Eyes:
  - screenshots with DXGI Desktop Duplication of all outputs;
  - UI Automation `ControlViewWalker` to JSON (name, role, rect, path);
  - `Invoke` through the UIA patterns.
- Installed name: neutral ("Desk Companion"), per stealth. On bare metal (no
  host listener), it idles and its tooltip says "TheOS not running".

- [ ] **Step 1: Write the failing tests** (proto): `eyes_req_roundtrip`,
  `png_base64_roundtrip`.
- [ ] **Step 2:** Run. Expect FAIL. **Step 3:** Implement the proto, then the app.
  **Step 4:** The proto tests PASS, and `nix build .#bridge-win` produces the installer.
- [ ] **Step 5: Install in the VM.** The owner runs the installer (UAC is the owner's). Then
  check:
  - the cockpit and terminal show in the window;
  - the pause button freezes Claude (`theos log -k human.`);
  - the tray turns red during a capture.
- [ ] **Step 6:** Commit: "bridge: Windows app (cockpit, terminal, eyes)". Open a PR.

### Task 12: `theos vm shot|ui|invoke` and `theos input --vm`

**Files:**
- Modify: `crates/theos/src/cli/mod.rs`, `crates/theos/src/cli/desktop.rs` (an `--vm` flag
  on `InputCmd`), `crates/theos/src/daemon/bridge.rs`
- Test: `desktop.rs`, `bridge.rs`

**Interfaces:**
- Consumes: Task 5's control sockets (keyboard relay and mouse relay; which relay is which
  comes from `/etc/theos/vm-windows.json` roles); Task 11's `EyesReq`/`EyesResp`, including
  `Cursor`.
- Produces:
  - `theos vm shot [-s 0.5]` writes a PNG and prints `{"path":…}`;
  - `theos vm ui [--depth N]`;
  - `theos vm invoke PATH ACTION`;
  - `theos input --vm key K | type TEXT | scroll N` sends to the keyboard or mouse relay.
  - `theos input --vm click X Y` (and `move X Y`) runs a closed loop: read the cursor (Bridge
    `Cursor`), send `{"move":[dx,dy]}`, re-read, at most 5 iterations until within 1 px,
    then click.
  - All of these apply the 3 s human-input lockout (fed by the relay) and emit `act.input`.
  - `theos vm dump` runs QMP `dump-guest-memory` (ELF) into `/var/lib/theos/vm/dumps/<ts>.elf`;
    `theos vm pcap [--secs N]` runs tcpdump on the VM's tap into the same folder. Both are
    live-sample capture from outside the guest (spec: Stealth).

- [ ] **Step 1: Write the failing tests**
  - `vm_input_refuses_during_lockout`: `last_human_ms` = now gives an error.
  - `vm_click_closed_loop`: a fake cursor source with 1.5× acceleration converges within 5
    iterations, then sends the click.
  - `shot_without_bridge_errors`: "Bridge not connected".
  - `dump_sends_qmp_command`: a fake QMP unix socket receives `dump-guest-memory` with
    `paging:false` and the path.
- [ ] **Step 2:** Run. Expect FAIL. **Step 3:** Implement. **Step 4:** Run. Expect PASS.
- [ ] **Step 5: Live check.** Open Notepad by UIA invoke, type a line, screenshot it, and read
  it back.
- [ ] **Step 6:** Commit: "vm: eyes and hands for the Windows VM".

## Milestone 4: Stealth verification

### Task 13: Detection and performance check

- [ ] **Step 1:** `theos ask` the owner for OK to download pafish and al-khaser. Put them in
  their own empty directory and copy them into the VM only.
- [ ] **Step 2:** Run both with stealth on. Expect only the documented leftovers (Q35
  chipset, CPUID/RDTSC timing). Any other finding gets a fix in Task 6 or 8 with a test.
- [ ] **Step 3: Performance.** Run a game's built-in benchmark with stealth on and off, the
  owner's choice of game. Record both in machine.md.
- [ ] **Step 4:** Update the spec's stealth table with the results. Update `~/notes/machine.md`.
  Commit: "vm: stealth verification results".
