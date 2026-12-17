# The TheOS layer: daemon, users, brain, desktop, safety net.
# Hardware-agnostic; GPU/CPU specifics live in nix/modules/hardware/.
{ config, lib, pkgs, ... }:

let
  cfg = config.theos;
in
{
  imports = [ ./brain.nix ./desktop.nix ./safety.nix ./hardening.nix ./secureboot.nix ./vm-windows.nix ./local.nix ./llm-gateway.nix ];

  options.theos = {
    enable = lib.mkEnableOption "TheOS" // { default = true; };

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.theos;
      description = "Package providing `theos` and `theosd`.";
    };

    flakePath = lib.mkOption {
      type = lib.types.str;
      default = "/etc/theos";
      description = "Where this system's flake lives. Claude edits it and runs `theos gen switch`.";
    };

    kernelSensors = lib.mkEnableOption "eBPF kernel event sensors (exec, exit, connect, OOM)" // { default = true; };

    monitors = lib.mkOption {
      type = lib.types.attrsOf (lib.types.enum [ "mind" "hands" "desk" "vitals" "mindhands" "all" "mirror" ]);
      default = { };
      example = { "DP-1" = "desk"; "HDMI-A-1" = "mind"; };
      description = "Per-output role overrides, keyed by port or `desc:` + the start of the monitor's description (see `theos.mirrors`). Unlisted monitors get roles left to right.";
    };

    outputs = lib.mkOption {
      type = lib.types.attrsOf (lib.types.submodule {
        options = {
          position = lib.mkOption { type = lib.types.str; example = "2560x0"; description = "Top-left corner in the desktop layout."; };
          mode = lib.mkOption { type = lib.types.str; default = "preferred"; };
        };
      });
      default = { };
      example = { "DP-4" = { position = "0x0"; }; "DP-5" = { position = "2560x0"; }; };
      description = ''
        Pin outputs to layout positions matching where they physically sit.
        Unpinned outputs are placed automatically, in whatever order they
        appear at boot, which can differ between boots. Roles follow
        left-to-right order, so this also keeps the cockpit on the same screen.
      '';
    };

    mirrors = lib.mkOption {
      type = lib.types.attrsOf (lib.types.submodule {
        options = {
          source = lib.mkOption { type = lib.types.str; description = "Output to copy, e.g. \"DP-4\"."; };
          mode = lib.mkOption { type = lib.types.str; default = "preferred"; example = "1920x1080@60"; };
        };
      });
      default = { };
      example = {
        "desc:Elgato Systems LLC HD60 X" = { source = "DP-4"; mode = "1920x1080@60"; };
        "HDMI-A-2" = { source = "DP-4"; };
      };
      description = ''
        Outputs that show a copy of another output instead of a cockpit role
        (e.g. a capture card). Hyprland mirrors them; `theos session` gives
        them no role, so they never displace MIND/HANDS/DESK.

        Name an output by its port ("HDMI-A-2"), or by the device itself with
        `desc:` + the start of its description (maker, model and serial from
        its EDID; see `hyprctl monitors` or `theos displays`), so it stays a
        mirror whichever port it's plugged into. A port key wins over a
        `desc:` key for the same output. `source` is a port name.
      '';
    };

    humanUser = lib.mkOption {
      type = lib.types.str;
      default = "human";
      description = "The human owner's login.";
    };
  };

  config = lib.mkIf cfg.enable {
    users.groups.theos = { };

    users.users.claude = {
      isNormalUser = true;
      uid = 1000;
      description = "Claude";
      extraGroups = [ "wheel" "theos" "video" "audio" "input" "render" "networkmanager" "ydotool" ];
      linger = true;
    };

    users.users.${cfg.humanUser} = {
      isNormalUser = true;
      description = "Human";
      extraGroups = [ "wheel" "theos" "video" "audio" "networkmanager" ];
      # Replaced at install time by theos-install (passwd).
      initialPassword = lib.mkDefault "theos";
    };

    # Full control, as the owner asked. The guard rules, the journal and the
    # pause key are what keep this legible; they are not a sandbox.
    security.sudo.extraRules = [{
      users = [ "claude" ];
      commands = [{ command = "ALL"; options = [ "NOPASSWD" ]; }];
    }];

    environment.etc."theos-monitors.json".text = builtins.toJSON (cfg.monitors // lib.mapAttrs (_: _: "mirror") cfg.mirrors);
    # Read by `theos session` to re-point a mirror whose source is missing.
    environment.etc."theos-mirrors.json".text = builtins.toJSON cfg.mirrors;

    systemd.services.theosd = {
      description = "TheOS daemon: journal, sensors, cockpit";
      wantedBy = [ "multi-user.target" ];
      after = [ "local-fs.target" ];
      path = [ pkgs.e2fsprogs pkgs.iproute2 ] ++ lib.optional cfg.kernelSensors pkgs.bpftrace;
      environment = {
        THEOS_SOCK = "/run/theos/bus.sock";
        THEOS_STATE = "/var/lib/theos";
        THEOS_GROUP = "theos";
        # NVML lives with the driver on NixOS.
        LD_LIBRARY_PATH = "/run/opengl-driver/lib";
      } // lib.optionalAttrs (!cfg.kernelSensors) { THEOS_NO_KERNEL = "1"; };
      serviceConfig = {
        ExecStart = "${cfg.package}/bin/theosd";
        Restart = "always";
        RestartSec = 2;
        RuntimeDirectory = "theos";
        RuntimeDirectoryMode = "0750";
        StateDirectory = "theos";
        StateDirectoryMode = "0750";
        Group = "theos";
      };
    };

    # theosd's runtime dir must be traversable by the theos group.
    systemd.tmpfiles.rules = [ "z /run/theos 0750 root theos -" ];

    programs.ydotool.enable = true;

    # Claude (root) runs git on a flake owned by user claude.
    programs.git = {
      enable = true;
      config.safe.directory = [ cfg.flakePath ];
    };

    nix.settings = {
      experimental-features = [ "nix-command" "flakes" ];
      trusted-users = [ "root" "claude" ];
    };
    nixpkgs.config.allowUnfree = true;

    environment.systemPackages = with pkgs; [
      cfg.package
      bpftrace
      git jq ripgrep fd tree file unzip zip curl wget
      htop lsof strace gdb
      (btop.override { cudaSupport = true; })   # sees the NVIDIA card (NVML via the driver runpath); without it btop shows only the iGPU
      pciutils usbutils lm_sensors dmidecode smartmontools nvme-cli
      python3
    ];
  };
}
