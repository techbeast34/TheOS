# Any PC. theos-install writes this machine's hardware-configuration.nix and
# its GPU choice into /etc/theos-local (see nix/modules/theos/local.nix), so
# the public repo needs nothing machine-specific.
{ lib, ... }:

{
  imports = [ ../common.nix ];

  # The generated hardware configuration sets the real platform (mkDefault,
  # priority 1000); this weaker default only applies when it's absent.
  nixpkgs.hostPlatform = lib.mkOverride 1500 "x86_64-linux";

  # Enough storage drivers to find the root disk on common hardware even
  # before the generated hardware configuration is loaded.
  boot.initrd.availableKernelModules = [
    "nvme" "ahci" "xhci_pci" "usbhid" "usb_storage" "uas" "sd_mod" "sdhci_pci"
    "virtio_pci" "virtio_blk" "virtio_scsi"
  ];
}
