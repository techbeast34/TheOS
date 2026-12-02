#!/usr/bin/env bash
# Prune old system generations, but never the newest KEEP (rollback targets).
# A generation is deleted only if it is BOTH older than DAYS days AND not one
# of the KEEP newest. Plain `nix-collect-garbage --delete-older-than 30d`
# would delete every generation older than 30 days except the current one,
# so after a quiet month there'd be nothing to roll back to.
#
# Usage: prune-generations.sh [PROFILE] (default /nix/var/nix/profiles/system)
# Env:   KEEP (default 5), DAYS (default 30), DRY_RUN=1 (print, don't delete)
set -eu
profile="${1:-/nix/var/nix/profiles/system}"
keep="${KEEP:-5}"
days="${DAYS:-30}"
cutoff=$(( $(date +%s) - days * 86400 ))

# Generation numbers from the profile's links (profile-N-link), oldest first.
mapfile -t gens < <(
  for l in "$profile"-*-link; do
    [ -L "$l" ] || continue
    n=${l#"$profile"-}; n=${n%-link}
    case "$n" in *[!0-9]*|"") continue ;; esac
    echo "$n"
  done | sort -n
)

current=$(readlink "$profile" | sed -n 's/.*-\([0-9]\+\)-link$/\1/p')
newest_start=$(( ${#gens[@]} - keep ))
del=()
for i in "${!gens[@]}"; do
  g=${gens[$i]}
  [ "$i" -ge "$newest_start" ] && continue          # one of the KEEP newest
  [ "$g" = "$current" ] && continue                 # never the running one
  created=$(stat -c %Y "$profile-$g-link")          # the link's own mtime = creation
  [ "$created" -lt "$cutoff" ] && del+=("$g")
done

if [ ${#del[@]} -eq 0 ]; then
  echo "prune-generations: nothing to delete (${#gens[@]} generations, keeping the newest $keep)"
  exit 0
fi
echo "prune-generations: deleting ${del[*]} (older than ${days}d, not in the newest $keep)"
[ "${DRY_RUN:-0}" = 1 ] && exit 0
nix-env -p "$profile" --delete-generations "${del[@]}"
