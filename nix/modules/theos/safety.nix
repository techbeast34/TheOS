# The safety net: rollbackable system (NixOS generations, kept in the boot
# menu) and snapshotted user data (btrfs + snapper on /home).
{ config, lib, ... }:

let
  cfg = config.theos;
in
{
  options.theos.snapshots = lib.mkEnableOption "hourly btrfs snapshots of /home" // { default = true; };

  config = lib.mkIf cfg.enable {
    boot.loader.systemd-boot.configurationLimit = lib.mkDefault 40;

    # mkDefault throughout: a host (e.g. one running off USB flash, where
    # frequent small writes cost more) can override the interval and limits.
    services.snapper = lib.mkIf cfg.snapshots {
      snapshotInterval = lib.mkDefault "hourly";
      cleanupInterval = lib.mkDefault "1d";
      configs.home = {
        SUBVOLUME = "/home";
        ALLOW_GROUPS = [ "theos" ];
        TIMELINE_CREATE = true;
        TIMELINE_CLEANUP = true;
        TIMELINE_LIMIT_HOURLY = lib.mkDefault 24;
        TIMELINE_LIMIT_DAILY = lib.mkDefault 14;
        TIMELINE_LIMIT_WEEKLY = lib.mkDefault 4;
        NUMBER_LIMIT = lib.mkDefault 50;
      };
    };

    # Keep the store from filling the disk, but keep enough generations to roll back.
    nix.gc = {
      automatic = true;
      dates = "weekly";
      options = "--delete-older-than 30d";
    };
    nix.settings.auto-optimise-store = true;
  };
}
