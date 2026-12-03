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

  # Monitor layout, home-network devices and other values specific to this
  # install live in /etc/theos-local/default.nix, outside the public repo.
  # See nix/modules/theos/local.nix.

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
