# The owner's rig: AMD Ryzen 7 9800X3D, NVIDIA GeForce RTX 5070 12 GB, 32 GB DDR5.
{ config, lib, pkgs, ... }:

{
  # ── CPU: Zen 5 ───────────────────────────────────────────────
  # Let the AMD P-State driver manage clocks (best for the X3D's scheduling).
  boot.kernelParams = [ "amd_pstate=active" ];
  powerManagement.cpuFreqGovernor = lib.mkDefault "performance";

  # ── GPU: RTX 5070 (Blackwell): NVIDIA open modules, CUDA Ollama ──
  # (all set up by ./default.nix for theos.gpu = "nvidia").
  theos.gpu = "nvidia";

  # ── Gaming: it's still the owner's gaming PC ─────────────────
  programs.steam = {
    enable = true;
    gamescopeSession.enable = false;
  };
  programs.gamemode.enable = true;
}
