# Installing TheOS

TheOS installs on **any x86-64 PC** with UEFI. NVIDIA (RTX 20-series and
newer), AMD and Intel graphics are all set up for you; the installer detects
which one you have. 8 GB of RAM is the minimum, 16 GB+ is comfortable.

> **The install erases the disk you pick.** If Windows (or anything you
> want to keep) is on that disk, use a different drive or back it up first.

**Just want to look?** Try it in a window first, nothing installed:

```bash
nix run github:techbeast34/TheOS#vm
```

(Log in as `human` / `theos`; the VM's disk is a throwaway file.)

## 0. Firmware (BIOS) settings

- **Secure Boot: off.** systemd-boot and NVIDIA's modules aren't signed for it.
- Boot mode: UEFI (not CSM/legacy).

## 1. Make the USB stick

On any Linux machine with Nix:

```bash
nix build github:techbeast34/TheOS#installer-iso
```

Write `result/iso/theos-installer*.iso` to a USB stick (balenaEtcher, Rufus
in DD mode, or `dd`) and boot from it.

## 2. Install

The installer starts by itself, like any distro's:

1. **Network:** Ethernet just works; for Wi-Fi it opens `nmtui`.
2. **Disk:** pick one from the list. It will be erased.
3. **Your login name** (Claude gets its own account, `claude`).
4. **Confirm**, then it partitions (1 GiB EFI `THEOS-ESP` + btrfs
   `THEOS-ROOT`), detects the GPU, records this machine's hardware in
   `/etc/theos-local` and installs (several GB of downloads).
5. **Your password.**

Reboot and remove the USB stick.

Prefer the stock NixOS ISO? Boot it, then:

```bash
sudo -i
nix-shell -p git gptfdisk newt pciutils
git clone https://github.com/techbeast34/TheOS /tmp/theos
bash /tmp/theos/nix/installer/theos-install.sh
```

### What's where

- `/etc/theos`: the TheOS flake (the public repo). Claude changes the OS
  here and runs `theos gen switch`.
- `/etc/theos-local`: this machine only (its own git repo, never pushed):
  `hardware-configuration.nix`, `theos.gpu`, your login name, and later
  your monitor layout and home-network devices. `host` names the flake
  configuration `theos gen switch` builds (`generic`; the original
  developer rig is `rig`).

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
  `theos.outputs` in `/etc/theos-local/default.nix`.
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
