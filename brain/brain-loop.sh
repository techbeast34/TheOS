#!/usr/bin/env bash
# The brain's main loop: runs Claude Code inside tmux (session "brain" on
# socket "brain"). If Claude exits, it restarts and resumes the most recent
# conversation, so a crash costs seconds rather than context.
cd "$HOME" || exit 1
mkdir -p "$HOME/notes"
[ -f "$HOME/notes/machine.md" ] || printf '# Notes about this machine\n\nKept by Claude. Read at the start of each session.\n' > "$HOME/notes/machine.md"

first=1
while true; do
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
