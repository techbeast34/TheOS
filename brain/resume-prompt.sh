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

printf '\033]2;TheOS\007'
# `theos resume-arm --auto`: a live hand-off (Claude moving its own session
# into the cockpit), not a reboot. Nobody needs to be asked.
case "$ID" in
  auto:*) exec claude --dangerously-skip-permissions --resume "${ID#auto:}" ;;
esac
if zenity --question --title="TheOS" --width=420 \
     --text="A Claude session was in progress before this reboot.\n\nResume it where it left off, or start a fresh conversation?" \
     --ok-label="Resume" --cancel-label="Start fresh"; then
  exec claude --dangerously-skip-permissions --resume "$ID"
else
  exec claude --dangerously-skip-permissions
fi
