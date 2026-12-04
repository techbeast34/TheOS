# theos-install [DISK] — install TheOS on any x86-64 PC.
#
# With no arguments it asks, step by step (disk, your name, password), like
# a distro installer. Everything on the chosen DISK is erased.
#
# It detects the GPU and writes this machine's hardware configuration and
# choices into /etc/theos-local (a local git repo, never pushed), so the
# public TheOS flake stays machine-independent.
#
# Environment: THEOS_SRC (flake source; default /etc/theos-src on the TheOS
# ISO, else the repo this script is in), THEOS_HOST (default "generic"),
# THEOS_USER (skip the name question), THEOS_GPU (skip detection).
set -euo pipefail

src="${THEOS_SRC:-/etc/theos-src}"
if [ ! -f "$src/flake.nix" ]; then
  src="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
fi
[ -f "$src/flake.nix" ] || { echo "cannot find the TheOS flake; set THEOS_SRC" >&2; exit 2; }
# On the ISO /etc/theos-src is a symlink into the Nix store; copy what it
# points to, not the link.
src="$(readlink -f "$src")"
host="${THEOS_HOST:-generic}"

if [ "$(id -u)" != 0 ]; then
  exec sudo -E "$0" "$@"
fi

# whiptail when there's a terminal for it, plain prompts otherwise.
ui=plain
if command -v whiptail >/dev/null && [ -t 0 ] && [ -z "${THEOS_PLAIN:-}" ]; then ui=whiptail; fi
title="TheOS installer"

say() { if [ $ui = whiptail ]; then whiptail --title "$title" --msgbox "$1" 20 76; else echo; echo "$1"; fi; }
ask() { # ask PROMPT DEFAULT -> stdout
  if [ $ui = whiptail ]; then whiptail --title "$title" --inputbox "$1" 10 72 "$2" 3>&1 1>&2 2>&3
  else local a; read -r -p "$1 [$2]: " a; echo "${a:-$2}"; fi
}
yesno() { if [ $ui = whiptail ]; then whiptail --title "$title" --yesno "$1" 16 72; else local a; read -r -p "$1 [y/N]: " a; [[ "$a" =~ ^[Yy] ]]; fi; }

# GPU from PCI vendor IDs of display-class devices (0300 VGA, 0302 3D,
# 0380 display). Matching vendor *names* misfires ("compATIble" ≠ ATI).
# A discrete NVIDIA/AMD card wins over an integrated GPU.
detect_gpu() {
  local ids; ids="$(lspci -n 2>/dev/null | awk '$2 ~ /^03(00|02|80):$/ {split($3, v, ":"); print v[1]}')"
  if grep -qx 10de <<<"$ids"; then echo nvidia
  elif grep -qx 1002 <<<"$ids"; then echo amd
  elif grep -qx 8086 <<<"$ids"; then echo intel
  elif grep -qxE '1af4|1234|1b36|15ad|80ee' <<<"$ids"; then echo vm
  else echo none; fi
}

# ── 0. Welcome / network ────────────────────────────────────────
say "Welcome to TheOS: a computer that Claude operates while you watch.

This installer will:
  1. ask which disk to install on (it will be ERASED),
  2. ask your name and a password,
  3. download and install TheOS (several GB).

You need an internet connection. Ethernet just works; for Wi-Fi, exit
(Esc) and run: nmtui"
until curl -fsS -m 5 -o /dev/null https://cache.nixos.org/nix-cache-info; do
  if yesno "No internet connection yet. Open the Wi-Fi/network setup (nmtui)?"; then nmtui || true; else exit 1; fi
done

# ── 1. Disk ─────────────────────────────────────────────────────
disk="${1:-}"
if [ -z "$disk" ]; then
  live="$(findmnt -no SOURCE /iso 2>/dev/null | xargs -r lsblk -no PKNAME 2>/dev/null || true)"
  mapfile -t rows < <(lsblk -dnpo NAME,SIZE,MODEL,TYPE | awk '$NF=="disk"' | grep -v "^/dev/${live:-none} " | sed 's/ disk$//')
  [ ${#rows[@]} -gt 0 ] || { say "No disks found."; exit 1; }
  if [ $ui = whiptail ]; then
    args=(); for r in "${rows[@]}"; do args+=("${r%% *}" "${r#* }"); done
    disk="$(whiptail --title "$title" --menu "Install TheOS on which disk?\nEVERYTHING on it will be erased." 20 76 10 "${args[@]}" 3>&1 1>&2 2>&3)"
  else
    printf '%s\n' "${rows[@]}"; read -r -p "Disk to ERASE and install on (e.g. /dev/nvme0n1): " disk
  fi
fi
[ -b "$disk" ] || { echo "not a disk: $disk" >&2; exit 2; }

gpu="${THEOS_GPU:-$(detect_gpu)}"
user="${THEOS_USER:-$(ask "Your login name (Claude gets its own account, 'claude')" human)}"
[[ "$user" =~ ^[a-z_][a-z0-9_-]{0,31}$ ]] && [ "$user" != claude ] || { echo "invalid login name: $user" >&2; exit 2; }

summary="Disk:  $disk  ($(lsblk -dno SIZE,MODEL "$disk" | xargs))
GPU:   $gpu (detected)
Login: $user

EVERYTHING on $disk will be erased."
if [ $ui = whiptail ]; then
  yesno "$summary

Erase $disk and install TheOS?" || { echo "Aborted."; exit 1; }
else
  echo "$summary"; read -r -p "Type the disk name ($(basename "$disk")) to continue: " answer
  [ "$answer" = "$(basename "$disk")" ] || { echo "Aborted."; exit 1; }
fi

# ── 2. Partitions and filesystems ───────────────────────────────
echo "==> Partitioning"
umount -R /mnt 2>/dev/null || true
sgdisk --zap-all "$disk"
sgdisk -n1:0:+1G -t1:ef00 -c1:THEOS-ESP -n2:0:0 -t2:8300 -c2:THEOS-ROOT "$disk"
partprobe "$disk" || true
udevadm settle
esp=/dev/disk/by-partlabel/THEOS-ESP
root=/dev/disk/by-partlabel/THEOS-ROOT

echo "==> Filesystems"
mkfs.fat -F32 -n THEOS-ESP "$esp"
mkfs.btrfs -f -L THEOS-ROOT "$root"
udevadm settle
mount "$root" /mnt
for sv in @ @home @nix @log @theos; do btrfs subvolume create "/mnt/$sv"; done
umount /mnt

opts=compress=zstd,noatime
mount -o "subvol=@,$opts" "$root" /mnt
mkdir -p /mnt/{home,nix,var/log,var/lib/theos,boot,etc}
mount -o "subvol=@home,$opts" "$root" /mnt/home
mount -o "subvol=@nix,$opts" "$root" /mnt/nix
mount -o "subvol=@log,$opts" "$root" /mnt/var/log
mount -o "subvol=@theos,$opts" "$root" /mnt/var/lib/theos
mount -o umask=0077 "$esp" /mnt/boot
btrfs subvolume create /mnt/home/.snapshots

# ── 3. The flake and this machine's local settings ──────────────
echo "==> TheOS flake → /etc/theos"
cp -rT "$src" /mnt/etc/theos
rm -rf /mnt/etc/theos/.git /mnt/etc/theos/target /mnt/etc/theos/result*
chmod -R u+w /mnt/etc/theos
git -C /mnt/etc/theos init -q
git -C /mnt/etc/theos add -A
git -C /mnt/etc/theos -c user.name=TheOS -c user.email=theos@localhost commit -qm "TheOS install on $(basename "$disk")"
git -C /mnt/etc/theos remote add upstream https://github.com/techbeast34/TheOS.git

echo "==> This machine's settings → /etc/theos-local (gpu=$gpu, host=$host)"
loc=/mnt/etc/theos-local
mkdir -p "$loc"
nixos-generate-config --root /mnt --no-filesystems --show-hardware-config > "$loc/hardware-configuration.nix"
cat > "$loc/default.nix" <<EOF
# Settings for this one machine (written by theos-install; yours to edit).
# Kept outside the public TheOS repo. Apply changes with: theos gen switch
{ ... }:

{
  imports = [ ./hardware-configuration.nix ];

  theos.gpu = "$gpu";
  theos.humanUser = "$user";
}
EOF
echo "$host" > "$loc/host"
git -C "$loc" init -q
git -C "$loc" add -A
git -C "$loc" -c user.name=TheOS -c user.email=theos@localhost commit -qm "theos-install: $(basename "$disk"), gpu=$gpu"
# The flake reads /etc/theos-local at evaluation time, and evaluation runs
# here on the live system, not inside /mnt.
rm -rf /etc/theos-local && ln -s "$loc" /etc/theos-local

# ── 4. Install ──────────────────────────────────────────────────
echo "==> Installing (this downloads several GB)"
nixos-install --impure --flake "/mnt/etc/theos#$host" --no-root-passwd

echo "==> Ownership: Claude maintains /etc/theos and /etc/theos-local"
nixos-enter --root /mnt -c 'chown -R claude:theos /etc/theos /etc/theos-local'

echo
echo "==> Set the password for your account ('$user')"
until nixos-enter --root /mnt -c "passwd $user"; do echo "Try again."; done

say "TheOS is installed.

Remove the USB stick and reboot. On first boot, sign Claude in: type
/login in the terminal on the left-most monitor (MIND)."
