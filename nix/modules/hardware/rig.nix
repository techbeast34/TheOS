# The owner's rig: AMD Ryzen 7 9800X3D, NVIDIA GeForce RTX 5070 12 GB, 32 GB DDR5.
{ config, lib, pkgs, ... }:

{
  # ── CPU: Zen 5 ───────────────────────────────────────────────
  hardware.cpu.amd.updateMicrocode = true;
  boot.kernelModules = [ "kvm-amd" ];
  # Let the AMD P-State driver manage clocks (best for the X3D's scheduling).
  boot.kernelParams = [ "amd_pstate=active" ];
  powerManagement.cpuFreqGovernor = lib.mkDefault "performance";

  # ── GPU: RTX 5070 (Blackwell) ────────────────────────────────
  # Blackwell is only supported by NVIDIA's *open* kernel modules.
  services.xserver.videoDrivers = [ "nvidia" ];
  hardware.nvidia = {
    open = true;
    modesetting.enable = true;
    package = config.boot.kernelPackages.nvidiaPackages.stable;
    nvidiaSettings = false;
    # Save VRAM across suspend. Without this, `systemctl suspend` came back
    # with a dead GL context and Hyprland aborted on its first frame
    # (2026-12-01), then restarted in safe mode without TheOS's config.
    powerManagement.enable = true;
  };
  hardware.graphics = {
    enable = true;
    enable32Bit = true; # Steam / Proton
  };
  theos.nvidia = true;
  environment.sessionVariables.NIXOS_OZONE_WL = "1";
  environment.systemPackages = [ pkgs.nvtopPackages.nvidia ];

  # ── Gaming: it's still the owner's gaming PC ─────────────────
  programs.steam = {
    enable = true;
    gamescopeSession.enable = false;
  };
  programs.gamemode.enable = true;
}
