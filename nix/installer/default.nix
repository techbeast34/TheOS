# Bootable installer ISO. Boot it, connect to the network, run:
#   sudo theos-install /dev/nvme0n1
{ lib, pkgs, modulesPath, theosSrc, ... }:

let
  install = pkgs.writeShellApplication {
    name = "theos-install";
    runtimeInputs = with pkgs; [ gptfdisk dosfstools btrfs-progs util-linux git coreutils nixos-install-tools parted ];
    text = builtins.readFile ./theos-install.sh;
  };
in
{
  imports = [ (modulesPath + "/installer/cd-dvd/installation-cd-minimal.nix") ];

  image.baseName = lib.mkForce "theos-installer";
  isoImage.volumeID = lib.mkForce "THEOS_INSTALL";

  environment.etc."theos-src".source = theosSrc;
  environment.systemPackages = [ install pkgs.git ];
  nix.settings.experimental-features = [ "nix-command" "flakes" ];

  services.getty.helpLine = lib.mkForce ''

    ── TheOS installer ─────────────────────────────────────────────
    1. Connect to the network (ethernet just works; Wi-Fi: nmtui).
    2. Find the target disk:      lsblk -o NAME,SIZE,MODEL
    3. Install (ERASES THAT DISK): sudo theos-install /dev/nvme0n1
  '';
  networking.networkmanager.enable = true;
  networking.wireless.enable = lib.mkForce false;
  boot.zfs.forceImportRoot = false;
}
