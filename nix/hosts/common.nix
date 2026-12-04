# Shared by every TheOS host. Disks are referenced by label (set by
# theos-install), so nothing here is tied to a particular drive.
{ lib, ... }:

{
  networking.hostName = lib.mkDefault "theos";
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

  # Monitor layout, home-network devices and other values specific to one
  # install live in /etc/theos-local/default.nix, outside the public repo.
  # See nix/modules/theos/local.nix.

  system.stateVersion = "26.05";
}
