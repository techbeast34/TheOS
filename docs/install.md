# Installing TheOS on the rig

Target: AMD Ryzen 7 9800X3D · NVIDIA RTX 5070 · 32 GB DDR5 · UEFI.

> **The install erases the disk you pick.** If Windows (or anything you
> want to keep) is on that disk, use a different drive or back it up first.

## 0. Firmware (BIOS) settings

- **Secure Boot: off.** NVIDIA's kernel modules and systemd-boot aren't signed
  for it.
- Boot mode: UEFI (not CSM/legacy).
- Everything else (EXPO, Resizable BAR, Above-4G decoding) can stay as you
  like it.

## 1. Boot an installer

**Option A (recommended): the stock NixOS USB.** No extra tools needed.

1. Download the *minimal* NixOS 26.05 ISO for x86-64 from nixos.org and
   write it to a USB stick (balenaEtcher, Rufus in DD mode, or `dd`).
2. Boot it. Ethernet just works; for Wi-Fi run `nmtui`.

**Option B: the TheOS ISO.** On any Linux machine with Nix:

```bash
nix build github:techbeast34/TheOS#installer-iso
```

Write `result/iso/theos-installer*.iso` to a USB stick and boot it.

## 2. Install

Find the target disk:

```bash
lsblk -o NAME,SIZE,MODEL
```

On the **stock NixOS USB** (Option A):

```bash
sudo -i
```

```bash
nix-shell -p git gptfdisk
```

```bash
git clone https://github.com/techbeast34/TheOS /tmp/theos
```

```bash
bash /tmp/theos/nix/installer/theos-install.sh /dev/nvme0n1
```

(If the repository is private, clone it with a GitHub token or copy it over
on another USB stick.)

On the **TheOS USB** (Option B):

```bash
sudo theos-install /dev/nvme0n1
```

The script asks you to type the disk name to confirm, then:

1. makes a 1 GiB EFI partition (`THEOS-ESP`) and a btrfs partition
   (`THEOS-ROOT`) with subvolumes `@`, `@home`, `@nix`, `@log`, `@theos`;
2. copies this flake to `/etc/theos` and records the rig's hardware;
3. runs `nixos-install` (several GB of downloads: the NVIDIA driver,
   Chromium, Steam, …);
4. asks you for a password for the `human` account.

Reboot and remove the USB stick.

## 3. First boot

The machine logs straight into Claude's session and lays out the monitors:

| Monitors | Left → right |
|---|---|
| 1 | cockpit + terminal (desk on workspace 3) |
| 2 | MIND+HANDS · DESK |
| 3 | MIND · HANDS · DESK |
| 4+ | MIND · HANDS · DESK · VITALS… |

**The one thing only you can do:** in the terminal on the MIND monitor, type
`/login` and sign in with your Anthropic account. After that, Claude is
running. Ask it anything by typing in that terminal or pressing **Super+M**.

A good first request:

> Run `theos doctor`, fix anything that's missing, then introduce yourself
> to whoever is watching.

## 4. Controls for humans

| Keys | What |
|---|---|
| **Super+Escape** | Pause / resume Claude (freezes it and everything it started) |
| Super+M | Send Claude a message |
| Super+Return | Terminal for you |
| Super+D | App launcher |
| Super+1…9 | Switch workspace (3 is the desk) |
| Super+Q | Close window |
| Ctrl+Alt+F2 | Text console: log in as `human`, run `theos pause` if the desktop is stuck |

When Claude needs you, every cockpit screen shows a yellow question box and
chimes. Click a choice or type an answer.

## 5. Changing things

- **Monitor roles:** ask Claude ("make the left monitor the desk"), or set
  `theos.monitors` in `/etc/theos/nix/hosts/rig/default.nix`.
- **Anything about the system:** ask Claude. It edits `/etc/theos`, commits
  the change, and runs `theos gen switch`.
- **Undo a bad change:** `theos gen rollback`, or pick an older generation
  in the boot menu (hold Space while booting).
- **Get TheOS updates:** ask Claude to pull from `upstream` (this repository)
  and rebuild.

## 6. Preview without a live brain

```bash
theos-demo --loop
```

This plays a synthetic session into the cockpit. Every event it sends is
marked `demo` in its data.
