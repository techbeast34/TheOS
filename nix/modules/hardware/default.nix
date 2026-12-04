# Hardware support for any x86-64 PC. Every host imports this; the installer
# detects the GPU and writes `theos.gpu` into /etc/theos-local/default.nix.
{ config, lib, pkgs, ... }:

let
  gpu = config.theos.gpu;
in
{
  options.theos = {
    gpu = lib.mkOption {
      type = lib.types.enum [ "nvidia" "amd" "intel" "vm" "none" ];
      default = "none";
      description = ''
        The GPU driver stack to set up. "nvidia" uses NVIDIA's open kernel
        modules (Turing / RTX 20-series and newer); "vm" is for QEMU/KVM
        guests (virtio-gpu); "none" leaves the kernel's defaults.
      '';
    };
    localLlm = lib.mkOption {
      type = lib.types.bool;
      default = gpu == "nvidia" || gpu == "amd";
      description = "Run Ollama with a small model for `llm` (on by default with a capable GPU).";
    };
  };

  config = lib.mkMerge [
    {
      # CPU microcode and KVM modules for the right vendor come from the
      # machine's generated hardware-configuration.nix.
      hardware.enableRedistributableFirmware = true;
      hardware.graphics = {
        enable = true;
        # 32-bit libraries for Steam / Proton / Wine exist only on x86-64.
        enable32Bit = pkgs.stdenv.hostPlatform.isx86_64;
      };
      environment.sessionVariables.NIXOS_OZONE_WL = "1";
      environment.systemPackages = [
        # `llm "prompt"`: the local model (and `--pi` for a remote NPU box).
        (pkgs.writeScriptBin "llm" (builtins.readFile ../../../tools/llm))
      ];
    }

    (lib.mkIf (gpu == "nvidia") {
      services.xserver.videoDrivers = [ "nvidia" ];
      hardware.nvidia = {
        # Open modules: required on Blackwell, supported from Turing on.
        open = lib.mkDefault true;
        modesetting.enable = true;
        package = config.boot.kernelPackages.nvidiaPackages.stable;
        nvidiaSettings = false;
        # Save VRAM across suspend. Without this, `systemctl suspend` came
        # back with a dead GL context and Hyprland aborted (2026-12-01).
        powerManagement.enable = true;
      };
      theos.nvidia = true;
      environment.systemPackages = [ pkgs.nvtopPackages.nvidia ];
      # The CUDA builds are unfree and not on cache.nixos.org; the NixOS CUDA
      # team's cache has them prebuilt.
      nix.settings = {
        substituters = [ "https://cache.nixos-cuda.org" ];
        trusted-public-keys = [ "cache.nixos-cuda.org:74DUi4Ye579gUqzH4ziL9IyiJBlDpMRn9MBN8oNan9M=" ];
      };
    })

    (lib.mkIf (gpu == "amd") {
      services.xserver.videoDrivers = [ "amdgpu" ];
      boot.initrd.kernelModules = [ "amdgpu" ];
      environment.systemPackages = [ pkgs.nvtopPackages.amd ];
    })

    (lib.mkIf (gpu == "intel") {
      hardware.graphics.extraPackages = [ pkgs.intel-media-driver ];
      environment.systemPackages = [ pkgs.nvtopPackages.intel ];
    })

    (lib.mkIf (gpu == "vm") {
      services.qemuGuest.enable = true;
      services.spice-vdagentd.enable = true;
      boot.initrd.availableKernelModules = [ "virtio_pci" "virtio_blk" "virtio_scsi" "virtio_gpu" ];
    })

    (lib.mkIf config.theos.localLlm {
      # Reachable only from this machine (127.0.0.1:11434).
      services.ollama = {
        enable = true;
        package =
          if gpu == "nvidia" then pkgs.ollama-cuda
          else if gpu == "amd" then pkgs.ollama-rocm
          else pkgs.ollama;
        loadModels = [ "qwen3:8b" ];
      };
    })
  ];
}
