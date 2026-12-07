#!/usr/bin/env bash
# The brain's main loop: runs Claude Code inside tmux (session "brain" on
# socket "brain"). If Claude exits, it restarts and resumes the most recent
# conversation, so a crash costs seconds rather than context.
# Its own working directory, not $HOME: Claude Code trusts a home folder
# only per session, so after every reboot the brain sat at "Is this a
# project you trust?" until a human answered (seen 2026-12-02). A normal
# folder's trust persists. It also keeps the brain's --continue history
# apart from sessions started elsewhere (e.g. in /etc/theos).
mkdir -p "$HOME/brain" "$HOME/notes"

# Started by systemd at login (theos-claude.service), possibly before the
# desktop: wait for Hyprland, which runs headless when no monitor is plugged
# in, and take its environment, which `theos screen/win/input` need. Then
# wait for DNS: Remote Control (remoteControlAtStartup in the managed
# settings) stays off for the whole session if it can't reach claude.ai at
# startup. Neither wait blocks Claude for long if something is broken.
claude_env() {
  r=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
  if [ -z "${HYPRLAND_INSTANCE_SIGNATURE:-}" ]; then
    for _ in $(seq 90); do
      s=$(ls -t "$r/hypr" 2>/dev/null | head -1)
      if [ -n "$s" ] && [ -S "$r/hypr/$s/.socket.sock" ]; then
        export HYPRLAND_INSTANCE_SIGNATURE="$s" XDG_CURRENT_DESKTOP=Hyprland XDG_SESSION_TYPE=wayland
        w=$(cd "$r" && ls -t wayland-[0-9]* 2>/dev/null | grep -v '\.lock$' | head -1)
        [ -n "$w" ] && export WAYLAND_DISPLAY="$w"
        break
      fi
      sleep 1
    done
  fi
  for _ in $(seq 60); do
    getent hosts claude.ai >/dev/null 2>&1 && break
    sleep 1
  done
}
claude_env
cd "$HOME/brain" || exit 1

# Mark this folder trusted: it's Claude's own empty folder on its own OS,
# not someone else's repo, which is what the prompt protects against.
trust_here() {
  f="$HOME/.claude.json"
  [ -f "$f" ] || return 0
  jq -e --arg p "$PWD" '.projects[$p].hasTrustDialogAccepted == true' "$f" >/dev/null 2>&1 && return 0
  t=$(mktemp "$f.XXXXXX") &&
    jq --arg p "$PWD" '.projects[$p] = ((.projects[$p] // {}) + {hasTrustDialogAccepted: true})' "$f" > "$t" &&
    mv "$t" "$f"
}

[ -f "$HOME/notes/machine.md" ] || printf '# Notes about this machine\n\nKept by Claude. Read at the start of each session.\n' > "$HOME/notes/machine.md"

first=1
while true; do
  trust_here
  if [ "$first" = 1 ] && [ ! -d "$HOME/.claude/projects" ]; then
    echo "TheOS: first start. A human needs to sign in: type /login and follow the prompts."
    claude --dangerously-skip-permissions
  else
    claude --dangerously-skip-permissions --continue || claude --dangerously-skip-permissions
  fi
  first=0
  echo "TheOS: Claude Code exited ($?). Restarting in 3s… (Ctrl-C to stop)"
  sleep 3
done
