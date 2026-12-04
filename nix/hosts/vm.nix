# The try-it VM (`nix run .#vm`): TheOS in a QEMU window, with a virtio GPU
# and a throwaway disk. Log in as `human` / `theos`; Claude needs `/login`.
{ lib, ... }:

{
  theos.gpu = "vm";
  theos.localLlm = false;
  networking.hostName = "theos-vm";
  virtualisation.vmVariant.virtualisation = {
    memorySize = 8192;
    cores = 4;
    diskSize = 20480;
    qemu.options = [ "-device virtio-vga-gl" "-display gtk,gl=on" ];
  };
}
