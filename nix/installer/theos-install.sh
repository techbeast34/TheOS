# theos-install DISK — partition DISK, install TheOS, set the human's password.
# Everything on DISK is erased.
#
# Source of the TheOS flake: $THEOS_SRC, else /etc/theos-src (the TheOS ISO),
# else the repository this script lives in (a git clone on the stock NixOS ISO).
set -euo pipefail

src="${THEOS_SRC:-/etc/theos-src}"
if [ ! -f "$src/flake.nix" ]; then
  src="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
fi
[ -f "$src/flake.nix" ] || { echo "cannot find the TheOS flake; set THEOS_SRC" >&2; exit 2; }

disk="${1:-}"
if [ -z "$disk" ] || [ ! -b "$disk" ]; then
  echo "usage: theos-install /dev/DISK   (see: lsblk -o NAME,SIZE,MODEL)" >&2
  exit 2
fi
if [ "$(id -u)" != 0 ]; then
  echo "run as root: sudo theos-install $disk" >&2
  exit 2
fi

echo
lsblk -o NAME,SIZE,MODEL,FSTYPE,LABEL "$disk"
echo
echo "This ERASES everything on $disk."
read -r -p "Type the disk name ($(basename "$disk")) to continue: " answer
[ "$answer" = "$(basename "$disk")" ] || { echo "Aborted."; exit 1; }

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

echo "==> TheOS flake → /etc/theos"
cp -rT "$src" /mnt/etc/theos
rm -rf /mnt/etc/theos/.git /mnt/etc/theos/target /mnt/etc/theos/result*
chmod -R u+w /mnt/etc/theos
nixos-generate-config --root /mnt --no-filesystems --show-hardware-config \
  > /mnt/etc/theos/nix/hosts/rig/hardware-configuration.nix
git -C /mnt/etc/theos init -q
git -C /mnt/etc/theos add -A
git -C /mnt/etc/theos -c user.name=TheOS -c user.email=theos@localhost commit -qm "TheOS install on $(basename "$disk")"
git -C /mnt/etc/theos remote add upstream https://github.com/techbeast34/TheOS.git

echo "==> Installing (this downloads several GB)"
nixos-install --flake /mnt/etc/theos#rig --no-root-passwd

echo "==> Ownership: Claude maintains /etc/theos"
nixos-enter --root /mnt -c 'chown -R claude:theos /etc/theos'

echo
echo "==> Set the password for the human account ('human')"
until nixos-enter --root /mnt -c 'passwd human'; do echo "Try again."; done

echo
echo "TheOS is installed. Remove the USB stick and reboot."
echo "On first boot, sign Claude in: type /login in the terminal on the MIND monitor."
