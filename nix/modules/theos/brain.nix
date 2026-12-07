# The brain: Claude Code, running as user `claude` in tmux, with TheOS hooks
# installed as *managed* (system policy) settings so they always apply.
{ config, lib, pkgs, ... }:

let
  cfg = config.theos;
  brainLoop = pkgs.writeShellScript "theos-brain-loop"
    ("export PATH=${pkgs.jq}/bin:$PATH\n" + builtins.readFile ../../../brain/brain-loop.sh);
  resumePrompt = pkgs.writeShellScript "theos-resume-prompt" (builtins.readFile ../../../brain/resume-prompt.sh);
  # tmux built with systemd support moves each pane into its own
  # tmux-spawn-*.scope, outside the service's cgroup, so the pause key
  # (which freezes the service cgroup) would never freeze Claude. Build the
  # brain's tmux server without it. `theos doctor` checks this
  # (pause-covers-claude).
  brainTmux = pkgs.tmux.override { withSystemd = false; };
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
    environment.systemPackages = [ cfg.brain.package pkgs.tmux pkgs.zenity ];

    # Managed settings and memory: highest precedence, read-only to the brain.
    environment.etc."claude-code/managed-settings.json".source = ../../../brain/settings.json;
    environment.etc."claude-code/CLAUDE.md".source = ../../../brain/CLAUDE.md;

    # `theos wake` timers are transient and die with a reboot; the wake-ups
    # are also saved under ~/.local/state/theos/wakes, and this re-arms them
    # at login (missed ones fire a few minutes later, marked late).
    systemd.user.services.theos-wake-restore = {
      description = "TheOS: re-arm Claude's saved wake-ups";
      unitConfig.ConditionUser = "claude";
      wantedBy = [ "default.target" ];
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "/run/current-system/sw/bin/theos wake restore";
      };
    };

    # Starts Claude at login, not from Hyprland's exec-once: Hyprland holds
    # exec-once until a monitor appears, so on a headless boot (e.g. the
    # windows-vm one) nothing started Claude until someone plugged one in
    # (2026-12-06). `theos session` still calls the same locked start, so
    # exactly one Claude runs either way.
    systemd.user.services.theos-claude = {
      description = "TheOS: start Claude (the armed resume, else the brain)";
      unitConfig.ConditionUser = "claude";
      wantedBy = [ "default.target" ];
      restartIfChanged = false;
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "/run/current-system/sw/bin/theos session --claude";
      };
    };

    systemd.user.services.theos-brain = {
      # Never restart this on `nixos-rebuild switch`: Claude runs *inside*
      # it, usually while running that very switch. On 2026-12-01 a switch
      # that changed this unit stopped it, SIGKILLed Claude and the switch
      # itself mid-activation, and left theosd stopped. Changes apply on the
      # next start (login/reboot).
      restartIfChanged = false;
      stopIfChanged = false;
      description = "TheOS brain (Claude Code in tmux session 'brain')";
      unitConfig.ConditionUser = "claude";
      environment = {
        PATH = lib.mkForce "/run/wrappers/bin:/etc/profiles/per-user/claude/bin:/run/current-system/sw/bin";
        DISABLE_AUTOUPDATER = "1";
        THEOS = "1";
      };
      serviceConfig = {
        Type = "forking";
        ExecStart = "${brainTmux}/bin/tmux -L brain new-session -d -s brain -x 220 -y 60 ${brainLoop}";
        ExecStop = "${brainTmux}/bin/tmux -L brain kill-server";
        # Leave no stale socket behind: cockpit terminals wait on it.
        ExecStopPost = "${pkgs.coreutils}/bin/rm -f /tmp/tmux-%U/brain";
        Restart = "on-failure";
        RestartSec = 5;
      };
    };

    # Offered instead of the resident brain, only on the one boot after
    # `theos resume-arm` wrote ~/.config/theos/resume-next — see
    # crates/theos/src/cli/session.rs, which decides which of the two
    # services to start. Never both: that would recreate the "two Claudes
    # at once" problem the owner already asked to avoid once.
    systemd.user.services.theos-resume-prompt = {
      # Never restart this on `nixos-rebuild switch`: Claude runs *inside*
      # it, usually while running that very switch. On 2026-12-01 a switch
      # that changed this unit stopped it, SIGKILLed Claude and the switch
      # itself mid-activation, and left theosd stopped. Changes apply on the
      # next start (login/reboot).
      restartIfChanged = false;
      stopIfChanged = false;
      description = "TheOS: offer to resume an armed Claude session after reboot";
      unitConfig.ConditionUser = "claude";
      environment = {
        PATH = lib.mkForce "/run/wrappers/bin:/etc/profiles/per-user/claude/bin:/run/current-system/sw/bin";
        DISABLE_AUTOUPDATER = "1";
        THEOS = "1";
      };
      serviceConfig = {
        # The flake dir: trusted by Claude Code. $HOME is a home folder, which
        # Claude Code trusts only per session, so a resumed Claude would stop
        # at a "trust this folder?" prompt and swallow `theos tell` input.
        WorkingDirectory = cfg.flakePath;
        Type = "forking";
        ExecStart = "${brainTmux}/bin/tmux -L resume new-session -d -s resume -x 220 -y 60 ${resumePrompt}";
        ExecStop = "${brainTmux}/bin/tmux -L resume kill-server";
        # Leave no stale socket behind: cockpit terminals wait on it.
        ExecStopPost = "${pkgs.coreutils}/bin/rm -f /tmp/tmux-%U/resume";
      };
    };
  };
}
