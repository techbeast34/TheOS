# Host configuration for the owner's rig.
{ lib, ... }:

{
  imports = [ ../common.nix ./hardware-configuration.nix ];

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

}
