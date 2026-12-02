# Host configuration for the rig. Disks are referenced by label (set by
# theos-install), so this file is not tied to a particular drive.
{ lib, ... }:

{
  imports = [ ./hardware-configuration.nix ];

  networking.hostName = "theos";
  services.automatic-timezoned.enable = true;
  i18n.defaultLocale = "en_US.UTF-8";
  console.keyMap = "us";

  boot.loader.systemd-boot.enable = true;
  # Keep the boot menu short: the 5 newest generations are enough to roll back.
  boot.loader.systemd-boot.configurationLimit = 5;
  boot.loader.efi.canTouchEfiVariables = true;

  fileSystems = let
    btrfs = subvol: {
      device = "/dev/disk/by-label/THEOS-ROOT";
      fsType = "btrfs";
      options = [ "subvol=${subvol}" "compress=zstd" "noatime" ];
    };
  in {
    "/" = btrfs "@";
    "/home" = btrfs "@home";
    "/nix" = btrfs "@nix";
    "/var/log" = btrfs "@log" // { neededForBoot = true; };
    "/var/lib/theos" = btrfs "@theos";
    "/boot" = {
      device = "/dev/disk/by-label/THEOS-ESP";
      fsType = "vfat";
      options = [ "umask=0077" ];
    };
  };
  zramSwap.enable = true;

  # Override monitor roles here once the outputs are known, e.g.
  # theos.monitors = { "DP-1" = "desk"; "DP-2" = "hands"; "HDMI-A-1" = "mind"; };
  # The LG (DP-4, 2560x1440) sits physically left of the Lenovo (DP-5, 1080p).
  # Pinned: Hyprland's auto-placement swapped them after the 2026-12-02 reboot,
  # which put the cockpit on the Lenovo. Left-to-right roles then give
  # DP-4 = MIND+HANDS, DP-5 = DESK.
  theos.outputs = {
    "DP-4" = { position = "0x0"; };
    "DP-5" = { position = "2560x0"; };
  };
  # The Elgato HD60 X capture card shows up as a monitor; the owner wants it
  # to carry a 1080p copy of the cockpit screen.
  theos.mirrors."HDMI-A-2" = { source = "DP-4"; mode = "1920x1080@60"; };

  # The owner's Yeelight LED strip (a peripheral Claude may control). In
  # "music mode" the strip connects *to* us and then takes fast updates, so
  # let exactly that device reach exactly that port; nothing else changes.
  networking.firewall.extraCommands = ''
    iptables -A nixos-fw -p tcp -s 192.168.50.60 --dport 55440 -j nixos-fw-accept
  '';

  # This install lives on a USB flash drive, not the rig's NVMe. Flash is
  # slow at small random writes and wears out under them, so keep the two
  # biggest sources off it: Nix's build scratch space, and how often /home
  # gets snapshotted.
  boot.tmp.useTmpfs = true;
  services.snapper.snapshotInterval = "daily";
  services.snapper.configs.home = {
    TIMELINE_LIMIT_HOURLY = 0;
    TIMELINE_LIMIT_DAILY = 14;
    TIMELINE_LIMIT_WEEKLY = 8;
  };

  system.stateVersion = "26.05";
}
