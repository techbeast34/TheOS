# Run the owner's real Windows install (on its own NVMe) as a passthrough VM.
#
# Everything lives in the `windows-vm` boot specialisation: the normal boot
# entry is unchanged (NVIDIA driver loaded, Bluetooth on, NetworkManager owns
# the LAN). The specialisation gives the RTX card, the NVMe and friends to
# vfio-pci, runs Hyprland on the iGPU and starts QEMU at boot.
#
# This module is hardware-agnostic: the options have no defaults that describe
# any one machine. The values for this install live in
# /etc/theos-local/vm-windows.nix (see local.nix).
{ config, lib, pkgs, ... }:

let
  cfg = config.theos.vm.windows;
  theos = config.theos.package;
  t = lib.types;

  sockDir = "/run/theos/usbrelay";
  vmDir = "/var/lib/theos/vm";
  hugeDir = "/dev/hugepages1G";
  bridge = "br0";
  bridgePort = 7443; # the Bridge listener (Task 10): the only host port the VM may reach

  # The patched OVMF and the cross-built Desk Companion installer are NOT part of
  # any system closure (a failed edk2 or mingw build must never block a normal
  # `theos gen switch`). They are `system.build.windowsVm.*`, built on demand by
  # `theos-vm-prepare` (installed whenever the VM is enabled) into GC-rooted links
  # here; the VM's first start builds the firmware if it is still missing.
  ovmf = pkgs.callPackage ../../pkgs/ovmf-stealth.nix { vendor = cfg.firmwareVendor; };
  qemu = pkgs.qemu_kvm;
  bridgeInstaller = pkgs.callPackage ../../pkgs/bridge-win.nix { };
  firmwareLink = "${vmDir}/firmware";
  installerLink = "${vmDir}/desk-companion";

  prepare = pkgs.writeShellScriptBin "theos-vm-prepare" ''
    # Build the Windows VM's firmware (and, unless --firmware, the Bridge installer)
    # from the TheOS flake into ${vmDir}. Needs root.
    set -euo pipefail
    export PATH=${lib.makeBinPath [ pkgs.coreutils pkgs.git config.nix.package ]}:$PATH
    only_fw=no
    [ "''${1:-}" = --firmware ] && { only_fw=yes; shift; }
    flake=''${1:-/etc/theos}
    host=$(cat /etc/theos-local/host 2>/dev/null || echo rig)
    attr="$flake#nixosConfigurations.$host.config.system.build.windowsVm"
    mkdir -p ${vmDir}
    echo "theos-vm-prepare: building the VM firmware ($attr.firmware)"
    nix --extra-experimental-features 'nix-command flakes' build --impure "$attr.firmware" --out-link ${firmwareLink}
    if [ $only_fw = no ]; then
      echo "theos-vm-prepare: building the Desk Companion installer ($attr.bridgeInstaller)"
      nix --extra-experimental-features 'nix-command flakes' build --impure "$attr.bridgeInstaller" --out-link ${installerLink}
    fi
  '';

  usbList = lib.mapAttrsToList (name: port: { inherit name port; }) cfg.usb;

  vmConfig = {
    gpu = map (g: {
      addr = g.addr;
      sub_vendor = g.subVendor;
      sub_device = g.subDevice;
    }) cfg.gpu;
    nvme = cfg.nvme;
    mem_gib = cfg.memGiB;
    vcpus = cfg.vcpus;
    usb = map (u: { name = u.name; sock = "${sockDir}/${u.name}.sock"; }) usbList;
    wifi = cfg.wifi;
    bt_port = if cfg.btPort == null then null else [ cfg.btPort.bus cfg.btPort.port ];
    nic_mac = cfg.nicMac;
    tap = cfg.tap;
    ovmf_code = "${firmwareLink}/FV/OVMF_CODE.fd";
    ovmf_vars = "${vmDir}/OVMF_VARS.fd";
    stealth = cfg.stealth;
    online_games = cfg.onlineGames;
  };
  vmConfigJson = pkgs.writeText "vm-windows.json" (builtins.toJSON vmConfig);

  # Fails the build when the generated JSON is not what `theos vm` parses.
  configCheck = pkgs.runCommand "vm-windows-config-check" { } ''
    ${theos}/bin/theos vm check-config --config ${vmConfigJson} > $out
  '';

  # Pins each vCPU thread to its host CPU (best effort: logged, never fatal).
  pinScript = pkgs.writeText "theos-vm-pin.py" ''
    import json, os, socket, subprocess, sys, time
    cpus = [int(c) for c in sys.argv[1].split(",")]
    sock_path = sys.argv[2]
    def log(m): print("theos-vm-pin:", m, flush=True)
    def fail(m):
        # A journal line a human can grep for; the VM keeps running, unpinned.
        print("theos-vm-pin: PINNING FAILED: " + m + " (vCPUs run unpinned)", file=sys.stderr, flush=True)
        os._exit(0)  # no interpreter teardown: a half-dead QMP socket file must not print a traceback
    def pin():
        s = None
        for _ in range(120):
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(sock_path)
                break
            except OSError:
                s = None
                time.sleep(0.5)
        if s is None:
            fail("QMP socket never appeared")
        f = s.makefile("rw")
        def cmd(c):
            f.write(json.dumps({"execute": c}) + "\n"); f.flush()
            while True:
                line = f.readline()
                if not line:
                    raise EOFError("QMP closed")
                r = json.loads(line)
                if "return" in r or "error" in r:
                    return r
        if not f.readline():
            raise EOFError("QMP closed before greeting")
        cmd("qmp_capabilities")
        threads = None
        for _ in range(60):
            r = cmd("query-cpus-fast").get("return", [])
            if len(r) >= len(cpus):
                threads = sorted(r, key=lambda c: c["cpu-index"]); break
            time.sleep(0.5)
        if threads is None:
            fail("QMP did not list the vCPUs")
        bad = 0
        for c, host in zip(threads, cpus):
            p = subprocess.run(["taskset", "-pc", str(host), str(c["thread-id"])], capture_output=True, text=True)
            ok = p.returncode == 0
            bad += not ok
            log("vcpu %d (tid %d) -> cpu %d: %s" % (c["cpu-index"], c["thread-id"], host, "ok" if ok else p.stderr.strip()))
        if bad:
            fail("%d vCPU(s) could not be pinned" % bad)
    try:
        pin()
    except Exception as e:
        fail("%s: %s" % (type(e).__name__, e))
  '';

  # ExecStop: ask Windows to shut down (ACPI power button over QMP) and wait for QEMU to
  # exit, so stopping the unit, or rebooting/powering off the host, never cuts power to the
  # real install on the NVMe. systemd sends SIGTERM only after TimeoutStopSec.
  stopScript = pkgs.writeText "theos-vm-stop.py" ''
    import json, os, socket, sys, time
    def log(m): print("theos-vm-stop:", m, flush=True)
    # $MAINPID is empty when QEMU already exited (Windows shut itself down): nothing to stop.
    if not sys.argv[1]:
        log("QEMU already exited; nothing to stop"); sys.exit(0)
    pid = int(sys.argv[1]); sock_path = sys.argv[2]; wait = int(sys.argv[3])
    def alive():
        try:
            os.kill(pid, 0); return True
        except ProcessLookupError:
            return False
        except PermissionError:
            return True
    if pid <= 0 or not alive():
        log("QEMU is not running; nothing to do"); sys.exit(0)
    try:
        s = socket.socket(socket.AF_UNIX); s.settimeout(10); s.connect(sock_path)
        f = s.makefile("rw")
        f.readline()
        for c in ("qmp_capabilities", "system_powerdown"):
            f.write(json.dumps({"execute": c}) + "\n"); f.flush()
            while True:
                line = f.readline()
                if not line:
                    raise EOFError("QMP closed")
                r = json.loads(line)
                if "return" in r or "error" in r:
                    break
            log("%s -> %s" % (c, json.dumps(r)))
            if "error" in r:
                raise RuntimeError(c + " failed")
        log("power button pressed; waiting up to %ds for Windows to shut down" % wait)
    except Exception as e:
        log("could not ask Windows to shut down (%s: %s); systemd will now SIGTERM QEMU" % (type(e).__name__, e))
        os._exit(0)
    t0 = time.time()
    while alive():
        if time.time() - t0 > wait:
            log("Windows still running after %ds; handing over to SIGTERM" % wait); sys.exit(0)
        time.sleep(1)
    log("QEMU exited after %ds: clean shutdown" % (time.time() - t0))
  '';

  # First ExecStartPre, before preflight and bind: the NVMe is never bound for a start whose
  # firmware build then fails. The build (first start only) fetches sources, so it is announced.
  ensureFirmware = pkgs.writeShellScript "theos-vm-windows-firmware" ''
    set -euo pipefail
    [ -e ${firmwareLink}/FV/OVMF_CODE.fd ] && exit 0
    ${theos}/bin/theos event warn -t "Windows VM" "Building the VM firmware (first start only, several minutes)…" || true
    ${prepare}/bin/theos-vm-prepare --firmware
    ${theos}/bin/theos event warn -t "Windows VM" "VM firmware built; starting Windows." || true
  '';

  # Reads the argv from `theos vm args` and becomes QEMU.
  runner = pkgs.writeShellScript "theos-vm-windows-run" ''
    set -euo pipefail
    export PATH=${lib.makeBinPath [ pkgs.coreutils pkgs.jq pkgs.util-linux pkgs.python3 ]}:$PATH
    # The guest's UEFI variables persist in ${vmDir}; first start copies the
    # template that already has the Microsoft keys enrolled.
    if [ ! -e ${vmDir}/OVMF_VARS.fd ]; then
      install -m 0644 ${firmwareLink}/FV/OVMF_VARS.ms.fd ${vmDir}/OVMF_VARS.fd
    fi
    # The tap must be on the bridge before the guest's NIC comes up.
    for _ in $(seq 60); do
      [ -e /sys/class/net/${cfg.tap}/master ] && break
      sleep 1
    done
    [ -e /sys/class/net/${cfg.tap}/master ] || { echo "${cfg.tap} is not attached to ${bridge}" >&2; exit 1; }
    mapfile -t argv < <(${theos}/bin/theos vm args | jq -r '.argv[]')
    [ "''${#argv[@]}" -gt 0 ] || { echo "theos vm args gave no argv" >&2; exit 1; }
    ${pkgs.python3}/bin/python3 ${pinScript} ${lib.concatMapStringsSep "," toString cfg.vcpus} /run/theos/vm/qmp.sock &
    exec ${qemu}/bin/qemu-system-x86_64 "''${argv[@]}"
  '';

  relayUnit = u: lib.nameValuePair "theos-usbrelay@${u.name}" {
    description = "USB relay for the Windows VM: ${u.name} (port ${u.port})";
    wantedBy = [ "multi-user.target" ];
    environment.THEOS_USBREDIRECT = "${pkgs.usbredir}/bin/usbredirect";
    serviceConfig = {
      ExecStart = lib.concatStringsSep " " [
        "${theos}/bin/theos-usbrelay"
        "--port ${lib.escapeShellArg u.port}"
        "--listen ${sockDir}/${u.name}.sock"
        "--control ${sockDir}/${u.name}.ctl"
        "--control-group theos-vm"
      ];
      ExecStopPost = "${theos}/bin/theos-usbrelay release --port ${lib.escapeShellArg u.port}";
      Restart = "always";
      RestartSec = 2;
      StateDirectory = "theos/usbrelay";
      RuntimeDirectory = "theos/usbrelay";
      RuntimeDirectoryMode = "0755";
      RuntimeDirectoryPreserve = "yes";
      KillMode = "control-group";
    };
  };

  # OnFailure: the host is headless in this boot, so a failed (or refused) VM start must reach the
  # cockpit as a sys.warn, with the step that failed and the unit's last log lines.
  failureReport = pkgs.writeShellScript "theos-vm-windows-failed" ''
    export PATH=${lib.makeBinPath [ pkgs.coreutils pkgs.gnugrep pkgs.gnused pkgs.systemd ]}:$PATH
    unit=theos-vm-windows.service
    # The first ExecStartPre/ExecStart that ran and did not exit 0.
    step=$(systemctl show "$unit" -p ExecStartPre -p ExecStart --value | grep -o '{[^}]*}' \
      | grep 'code=' | grep -v 'code=(null)' | grep -v 'status=0[^0-9]' | head -n1 \
      | sed -n 's/.*argv\[\]=\([^;]*\);.*/\1/p' | sed 's|/nix/store/[^ ]*/bin/||g; s|/nix/store/[a-z0-9]\{32\}-||g')
    result=''${MONITOR_SERVICE_RESULT:-unknown}
    status=''${MONITOR_EXIT_STATUS:-?}
    tail=$(journalctl -u "$unit" -n 8 --no-pager -o cat 2>/dev/null | cut -c1-200)
    ${theos}/bin/theos event warn -t "Windows VM failed" \
      "step: ''${step:-unknown}; result: $result ($status). Last log lines:
    $tail"
  '';

  bridgeRules = pkgs.writeText "theos-vm-bridge.nft" ''
    table bridge theos_vm
    delete table bridge theos_vm
    table bridge theos_vm {
      # Frames for the host itself (the host's address on ${bridge}). The LAN NIC is a bridge
      # port too, so first drop the Bridge port from every port but the tap. Frames from the
      # VM are then limited to ARP and neighbour discovery and the Bridge port.
      # Traffic the bridge forwards to the LAN is not in this hook.
      chain input {
        type filter hook input priority filter; policy accept;
        # The bridge also carries the LAN (the NIC is a port): nobody but the VM may reach the Bridge port.
        iifname != "${cfg.tap}" ip protocol tcp tcp dport ${toString bridgePort} drop
        iifname != "${cfg.tap}" ip6 nexthdr tcp tcp dport ${toString bridgePort} drop
        iifname != "${cfg.tap}" accept
        ct state established,related accept
        ether type arp accept
        icmpv6 type { nd-neighbor-solicit, nd-neighbor-advert } accept
        ip protocol tcp tcp dport ${toString bridgePort} accept
        ip6 nexthdr tcp tcp dport ${toString bridgePort} accept
        drop
      }
    }
  '';
in
{
  options.theos.vm.windows = {
    enable = lib.mkEnableOption "the Windows passthrough VM (the `windows-vm` boot specialisation)";

    stealth = lib.mkOption {
      type = t.bool;
      default = true;
      description = "Present the host's own firmware identity to the guest (see `theos vm args`).";
    };

    memGiB = lib.mkOption { type = t.ints.positive; default = 24; description = "Guest RAM, in 1 GiB hugepages."; };

    vcpus = lib.mkOption {
      type = t.listOf t.int;
      description = "Host CPUs (logical) the guest's vCPUs are pinned to, in vCPU order, SMT sibling pairs adjacent (guest threads 2n and 2n+1 share one host core).";
    };

    gpu = lib.mkOption {
      type = t.listOf (t.submodule { options = {
        addr = lib.mkOption { type = t.str; description = "PCI address, e.g. 0000:0a:00.0."; };
        ids = lib.mkOption { type = t.str; description = "vendor:device id handed to vfio-pci at boot."; };
        subVendor = lib.mkOption { type = t.nullOr t.str; default = null; description = "Subsystem vendor to present (VGA function only)."; };
        subDevice = lib.mkOption { type = t.nullOr t.str; default = null; description = "Subsystem device to present (VGA function only)."; };
      }; });
      description = "GPU functions to pass through; the first is the VGA function, the rest (audio) share its slot.";
    };

    nvme = lib.mkOption { type = t.str; description = "PCI address of the NVMe holding the Windows install."; };
    wifi = lib.mkOption { type = t.nullOr t.str; default = null; description = "PCI address of a Wi-Fi card to pass through."; };
    wifiIf = lib.mkOption { type = t.nullOr t.str; default = null; description = "The host's name for that Wi-Fi interface; NetworkManager ignores it."; };

    btPort = lib.mkOption {
      type = t.nullOr (t.submodule { options = {
        bus = lib.mkOption { type = t.int; };
        port = lib.mkOption { type = t.str; };
      }; });
      default = null;
      description = "USB bus and port path of the Bluetooth adapter to pass through.";
    };

    usb = lib.mkOption {
      type = t.attrsOf t.str;
      default = { };
      example = { keyboard = "3-2.1"; };
      description = "USB devices relayed into the guest: name -> sysfs port path. One `theos-usbrelay@<name>` unit each.";
    };

    onlineGames = lib.mkOption {
      type = t.listOf t.str;
      default = [ ];
      example = [ "Fortnite.exe" ];
      description = "Exe names of online games. `theos input --vm` refuses while one is the guest's foreground window (anti-cheat).";
    };

    nicMac = lib.mkOption { type = t.str; description = "MAC address of the guest's NIC."; };
    tap = lib.mkOption { type = t.str; default = "tapvm0"; description = "Name of the guest's tap device."; };
    lanMac = lib.mkOption {
      type = t.str;
      description = "MAC address of the LAN interface; the bridge takes it over so the host keeps its DHCP lease and address.";
    };
    lanIf = lib.mkOption { type = t.str; description = "The host's wired LAN interface; it joins the bridge."; };

    firmwareVendor = lib.mkOption {
      type = t.nullOr t.str;
      default = null;
      description = "Firmware vendor string to build into the guest's OVMF; null keeps stock OVMF.";
    };
  };

  config = lib.mkIf (config.theos.enable && cfg.enable) {
    assertions = [{
      assertion = cfg.gpu != [ ];
      message = "theos.vm.windows.gpu is empty";
    }];

    # Built only on demand (`theos-vm-prepare`), never as part of a system closure.
    # One plain output, so `nix build --out-link firmware` makes exactly `firmware`
    # (a multi-output `.fd` makes `firmware-fd`, which the first VM start tripped over).
    system.build.windowsVm = {
      firmware = pkgs.runCommand "ovmf-stealth-firmware" { } "ln -s ${ovmf.fd} $out";
      inherit bridgeInstaller;
    };
    # In the normal boot too, so the firmware can be built before the first windows-vm boot.
    # A script only: neither the firmware nor the installer enters the closure.
    environment.systemPackages = [ prepare ];

    specialisation.windows-vm.configuration = {
      system.nixos.tags = [ "windows-vm" ];

      # Without this, VFIO refuses every device under this board's IVMD exclusion ranges
      # ("Firmware has requested this device have a 1:1 IOMMU mapping"). See the patch header.
      boot.kernelPatches = [{
        name = "amd-iommu-ivmd-exclusion-reserved";
        patch = ../../patches/amd-iommu-ivmd-exclusion-reserved.patch;
      }];

      # ── Devices: vfio-pci takes the GPU at boot; the NVMe and Wi-Fi are bound at VM start.
      boot.kernelParams = [
        "iommu=pt"
        "vfio-pci.ids=${lib.concatMapStringsSep "," (g: g.ids) cfg.gpu}"
        "default_hugepagesz=1G" "hugepagesz=1G" "hugepages=${toString cfg.memGiB}"
      ];
      boot.initrd.kernelModules = [ "vfio_pci" "vfio" "vfio_iommu_type1" ];
      boot.blacklistedKernelModules = [ "nvidia" "nvidia_drm" "nvidia_modeset" "nvidia_uvm" "nouveau" "nova_core" "btusb" ];
      hardware.bluetooth.enable = lib.mkForce false;

      # ── The TPM belongs to Windows (passed through): systemd must not create its SRK (the
      # same persistent handle Windows uses) or extend PCRs. Stage 1 too, unless a LUKS
      # volume might be unlocked with it.
      systemd.tpm2.enable = lib.mkForce false;
      systemd.suppressedSystemUnits = [ "systemd-pcrlock.socket" "systemd-pcrlock@.service" "systemd-tpm2-clear.service" ];
      boot.initrd.systemd.tpm2.enable = lib.mkIf (config.boot.initrd.luks.devices == { }) (lib.mkForce false);

      # ── The desktop runs on the AMD iGPU; no NVIDIA environment, no local LLM (it needed the card).
      theos.gpu = lib.mkForce "amd";
      theos.localLlm = lib.mkForce false;

      # ── Network: the host keeps its LAN address on a bridge; the VM's tap joins it.
      # NetworkManager keeps the LAN, as in the normal boot, but now through a bridge profile;
      # only the Wi-Fi card (passed to the VM) is off limits.
      networking.networkmanager.unmanaged = lib.optional (cfg.wifiIf != null) "interface-name:${cfg.wifiIf}";
      networking.networkmanager.ensureProfiles.profiles = {
        theos-vm-bridge = {
          connection = { id = "theos-vm-bridge"; type = "bridge"; interface-name = bridge; autoconnect = "true"; };
          # The bridge must keep the NIC's MAC (else udev/NM pick another and the router hands out a new lease).
          bridge = { stp = "false"; mac-address = cfg.lanMac; };
          ethernet.cloned-mac-address = cfg.lanMac;
          ipv4.method = "auto";
          ipv6.method = "auto";
        };
        theos-vm-lan = {
          connection = { id = "theos-vm-lan"; type = "ethernet"; interface-name = cfg.lanIf; master = bridge; slave-type = "bridge"; autoconnect = "true"; autoconnect-priority = "100"; };
        };
        theos-vm-tap = {
          connection = { id = "theos-vm-tap"; type = "tun"; interface-name = cfg.tap; master = bridge; slave-type = "bridge"; autoconnect = "true"; };
          tun.mode = "2";
        };
      };

      # ── The Bridge port (theosd, Task 10): open in the host firewall for br0. br0 also carries
      # the LAN, so reachability is limited to the VM by the bridge-family table (theos_vm),
      # which drops tcp/7443 from every bridge port except the tap, before its accept rules.
      networking.firewall.interfaces.${bridge}.allowedTCPPorts = [ bridgePort ];

      # ── Hugepages the guest's RAM comes from.
      systemd.mounts = [{
        what = "hugetlbfs";
        where = hugeDir;
        type = "hugetlbfs";
        options = "pagesize=1G";
        wantedBy = [ "local-fs.target" ];
      }];

      # ── Claude may use the relays' control sockets; theosd must not delete /run/theos/{usbrelay,vm} when it restarts.
      users.groups.theos-vm = { };
      users.users.claude.extraGroups = [ "theos-vm" ];

      environment.etc."theos-vm/vm-windows.json".source = vmConfigJson;
      system.systemBuilderCommands = ''
        ln -s ${configCheck} $out/vm-windows-config-check
      '';
      # `theos-vm-prepare` builds the firmware and the Bridge installer (for `theos vm bridge-installer`).
      environment.systemPackages = [ qemu ];

      systemd.services = lib.listToAttrs (map relayUnit usbList) // {
        theosd.serviceConfig.RuntimeDirectoryPreserve = "yes";
        theos-vm-bridge-fw = {
          description = "Windows VM: only the Bridge port is reachable from the VM tap";
          wantedBy = [ "multi-user.target" ];
          after = [ "network-pre.target" ];
          before = [ "network.target" ];
          path = [ pkgs.nftables ];
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            ExecStart = "${pkgs.nftables}/bin/nft -f ${bridgeRules}";
            ExecStop = "${pkgs.nftables}/bin/nft delete table bridge theos_vm";
          };
        };
        theos-vm-windows-failed = {
          description = "Windows VM failed: tell the cockpit";
          environment.THEOS_SOCK = "/run/theos/bus.sock";
          serviceConfig = {
            Type = "oneshot";
            ExecStart = failureReport;
          };
        };
        theos-vm-windows = {
          description = "Windows VM (the owner's real install, passed through)";
          wantedBy = [ "multi-user.target" ];
          # Wants, not Requires: restarting a relay must not restart Windows; QEMU's
          # usb-redir chardev reconnects on its own (reconnect-ms).
          wants = map (u: "theos-usbrelay@${u.name}.service") usbList ++ [ "network-online.target" ];
          requires = [ "theos-vm-bridge-fw.service" ];
          after = map (u: "theos-usbrelay@${u.name}.service") usbList
            ++ [ "theos-vm-bridge-fw.service" "network.target" "network-online.target" "NetworkManager.service" "theosd.service" ];
          unitConfig.RequiresMountsFor = [ hugeDir vmDir ];
          onFailure = [ "theos-vm-windows-failed.service" ];
          environment = {
            THEOS_SOCK = "/run/theos/bus.sock";
            THEOS_STATE = "/var/lib/theos";
          };
          serviceConfig = {
            Type = "simple";
            ExecStartPre = [
              "${ensureFirmware}"
              "${theos}/bin/theos vm preflight"
              "${theos}/bin/theos vm bind"
            ];
            ExecStart = runner;
            ExecStop = "${pkgs.python3}/bin/python3 ${stopScript} \"\${MAINPID}\" /run/theos/vm/qmp-stop.sock 280";
            ExecStopPost = "${theos}/bin/theos vm unbind";
            RuntimeDirectory = "theos/vm";
            RuntimeDirectoryPreserve = "no";
            StateDirectory = "theos/vm";
            Restart = "no";
            KillMode = "control-group";
            TimeoutStopSec = 300;
            # The first start may build the firmware (ExecStartPre).
            TimeoutStartSec = "60min";
          };
        };
      };
    };
  };
}
