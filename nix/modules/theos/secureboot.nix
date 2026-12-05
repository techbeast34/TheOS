# Secure Boot via lanzaboote: signed systemd-boot + signed unified kernel
# images, so firmware Secure Boot can stay on (games whose anti-cheat requires
# it, booted natively from the same machine, keep working).
#
# Off by default. Turning it on for an install (in /etc/theos-local):
#   1. `sudo sbctl create-keys`  (keys live in /var/lib/sbctl, never in git)
#   2. theos.secureBoot.enable = true;  then `theos gen switch`
#      (still boots with Secure Boot off: signed images boot either way)
#   3. A human puts the firmware in Setup Mode (BIOS: clear/reset keys)
#   4. `sudo sbctl enroll-keys --microsoft`: our key plus Microsoft's, so
#      Windows' boot manager and GPU option ROMs (both Microsoft-signed)
#      still load
#   5. A human turns Secure Boot on in the BIOS
#
# Rollback is unchanged: every kept generation is its own signed boot entry,
# and the menu keeps the same number of them as systemd-boot did.
{ config, lib, pkgs, ... }:

let
  cfg = config.theos.secureBoot;
in
{
  options.theos.secureBoot = {
    enable = lib.mkEnableOption "Secure Boot (lanzaboote; keys in /var/lib/sbctl)";
  };

  config = lib.mkIf (config.theos.enable && cfg.enable) {
    # lanzaboote replaces systemd-boot's installer with its own signer.
    boot.loader.systemd-boot.enable = lib.mkForce false;
    boot.lanzaboote = {
      enable = true;
      pkiBundle = "/var/lib/sbctl";
      # Same boot-menu length as without Secure Boot.
      configurationLimit = config.boot.loader.systemd-boot.configurationLimit;
    };
    environment.systemPackages = [ pkgs.sbctl ];
  };
}
