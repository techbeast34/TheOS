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
  environment.systemPackages = [
    pkgs.nvtopPackages.nvidia
    # `llm "prompt"` (GPU) or `llm --pi "prompt"` (the Orange Pi's NPU, which
    # runs its own rkllm server; see ~/notes/machine.md).
    (pkgs.writeScriptBin "llm" (builtins.readFile ../../../tools/llm))
  ];

  # ── Local models ─────────────────────────────────────────────
  # The owner asked (2026-12-02) for local models, so simple work (summaries,
  # log triage, classification) can run here instead of using Claude's usage.
  # Ollama on the GPU, reachable only from this machine (127.0.0.1:11434).
  # The CUDA build is unfree and not on cache.nixos.org; the NixOS CUDA team's
  # cache has it prebuilt, so nothing compiles on the flash drive.
  nix.settings = {
    substituters = [ "https://cache.nixos-cuda.org" ];
    trusted-public-keys = [ "cache.nixos-cuda.org:74DUi4Ye579gUqzH4ziL9IyiJBlDpMRn9MBN8oNan9M=" ];
  };
  services.ollama = {
    enable = true;
    package = pkgs.ollama-cuda;
    loadModels = [ "qwen3:8b" ];
  };
  # `llm "prompt"` (GPU) or `llm --pi "prompt"` (the Orange Pi's NPU, which
  # runs its own rkllm server; see ~/notes/machine.md).

  # ── Gaming: it's still the owner's gaming PC ─────────────────
  programs.steam = {
    enable = true;
    gamescopeSession.enable = false;
  };
  programs.gamemode.enable = true;
}
