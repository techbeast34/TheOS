#!/usr/bin/env bash
# Shown once, only when Claude armed a specific session to resume across a
# reboot (via `theos resume-arm SESSION_ID`, written to
# ~/.config/theos/resume-next). One-shot: the file is consumed the moment
# this runs, so an ordinary reboot with nothing armed never shows this.
set -u
F="$HOME/.config/theos/resume-next"
ID=$(cat "$F" 2>/dev/null || true)
rm -f "$F"
[ -n "$ID" ] || exit 0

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

printf '\033]2;TheOS\007'
# `theos resume-arm --auto`: a live hand-off (Claude moving its own session
# into the cockpit), not a reboot. Nobody needs to be asked.
case "$ID" in
  auto:*) exec claude --dangerously-skip-permissions --resume "${ID#auto:}" ;;
esac
# Unanswered for 2 minutes (or no desktop at all, e.g. a headless boot):
# resume, so a remote owner can still reach the session.
zenity --question --title="TheOS" --width=420 --timeout=120 \
     --text="A Claude session was in progress before this reboot.\n\nResume it where it left off, or start a fresh conversation?\n(Resumes by itself in 2 minutes.)" \
     --ok-label="Resume" --cancel-label="Start fresh"
case $? in
  1) exec claude --dangerously-skip-permissions ;;
  *) exec claude --dangerously-skip-permissions --resume "$ID" ;;
esac
