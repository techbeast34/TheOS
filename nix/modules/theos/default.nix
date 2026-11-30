# The TheOS layer: daemon, users, brain, desktop, safety net.
# Hardware-agnostic; GPU/CPU specifics live in nix/modules/hardware/.
{ config, lib, pkgs, ... }:

let
  cfg = config.theos;
in
{
  imports = [ ./brain.nix ./desktop.nix ./safety.nix ];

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
      type = lib.types.attrsOf (lib.types.enum [ "mind" "hands" "desk" "vitals" "mindhands" "all" ]);
      default = { };
      example = { "DP-1" = "desk"; "HDMI-A-1" = "mind"; };
      description = "Per-output role overrides. Unlisted monitors get roles left to right.";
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

    environment.etc."theos/monitors.json".text = builtins.toJSON cfg.monitors;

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
      htop btop lsof strace gdb
      pciutils usbutils lm_sensors dmidecode smartmontools nvme-cli
      python3
    ];
  };
}
