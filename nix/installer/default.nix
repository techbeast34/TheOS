# Bootable installer ISO. It starts the guided installer on the first console
# (`theos-install`); Ctrl+C drops to a shell.
{ lib, pkgs, modulesPath, theosSrc, ... }:

let
  install = pkgs.writeShellApplication {
    name = "theos-install";
    runtimeInputs = with pkgs; [ gptfdisk dosfstools btrfs-progs util-linux git coreutils nixos-install-tools parted newt pciutils curl networkmanager gawk gnugrep gnused findutils sudo ];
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
    The guided installer starts on its own. To run it again:
      sudo theos-install
    Wi-Fi: nmtui      Disks: lsblk -o NAME,SIZE,MODEL
  '';
  # Start the installer on tty1 after autologin, like a distro installer.
  programs.bash.interactiveShellInit = ''
    if [ "$(tty)" = /dev/tty1 ] && [ -z "''${THEOS_INSTALLER_RAN:-}" ]; then
      export THEOS_INSTALLER_RAN=1
      sudo theos-install || echo "Installer exited. Run 'sudo theos-install' to try again."
    fi
  '';
  networking.networkmanager.enable = true;
  networking.wireless.enable = lib.mkForce false;
  boot.zfs.forceImportRoot = false;
}
