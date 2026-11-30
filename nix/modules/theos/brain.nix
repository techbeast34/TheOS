# The brain: Claude Code, running as user `claude` in tmux, with TheOS hooks
# installed as *managed* (system policy) settings so they always apply.
{ config, lib, pkgs, ... }:

let
  cfg = config.theos;
  brainLoop = pkgs.writeShellScript "theos-brain-loop" (builtins.readFile ../../../brain/brain-loop.sh);
in
{
  options.theos.brain = {
    enable = lib.mkEnableOption "the brain (Claude Code as the operator)" // { default = true; };
    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.claude-code;
      description = "Claude Code package.";
    };
  };

  config = lib.mkIf (cfg.enable && cfg.brain.enable) {
    environment.systemPackages = [ cfg.brain.package pkgs.tmux ];

    # Managed settings and memory: highest precedence, read-only to the brain.
    environment.etc."claude-code/managed-settings.json".source = ../../../brain/settings.json;
    environment.etc."claude-code/CLAUDE.md".source = ../../../brain/CLAUDE.md;

    systemd.user.services.theos-brain = {
      description = "TheOS brain (Claude Code in tmux session 'brain')";
      unitConfig.ConditionUser = "claude";
      environment = {
        PATH = lib.mkForce "/run/wrappers/bin:/etc/profiles/per-user/claude/bin:/run/current-system/sw/bin";
        DISABLE_AUTOUPDATER = "1";
        THEOS = "1";
      };
      serviceConfig = {
        Type = "forking";
        ExecStart = "${pkgs.tmux}/bin/tmux -L brain new-session -d -s brain -x 220 -y 60 ${brainLoop}";
        ExecStop = "${pkgs.tmux}/bin/tmux -L brain kill-server";
        Restart = "on-failure";
        RestartSec = 5;
      };
    };
  };
}
