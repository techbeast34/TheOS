# TheOS

The "one" OS: an operating system whose primary user is Claude. Humans
watch, and step in when the world still demands a human.

Written by Claude, for Claude, to run on one specific gaming PC
(Ryzen 7 9800X3D · RTX 5070 · 32 GB), with everything it does shown on
every monitor in the room.

![HANDS monitor: firehose, current action, human-speed replay](docs/img/cockpit-hands.png)

## What Claude gets

- **One tool, JSON everywhere.** `theos sys`, `theos ps`, `theos mem read/write/find`
  (any process's memory), `theos input click/type/key`, `theos screen shot`,
  `theos win …`, `theos gen switch/rollback`. See the [operator manual](brain/CLAUDE.md).
- **Kernel-level visibility** without a fragile kernel module: eBPF
  tracepoints stream every exec, failed exit, TCP connection and OOM kill.
- **Full control:** root via passwordless sudo, input injection, the
  Hyprland compositor's IPC, and a declarative system it can rewrite.
- **Undo:** every system change is a NixOS generation (rollback is one
  command or a boot-menu pick), and /home is snapshotted hourly.
- **Memory:** notes it keeps in `~/notes/`, and a brain loop that resumes
  the last conversation if Claude Code exits.

## What humans get

| | |
|---|---|
| ![MIND](docs/img/cockpit-mind.png) | **MIND**: Claude's terminal: what it says and its stream of thought. |
| ![VITALS](docs/img/cockpit-vitals.png) | **VITALS**: CPU per thread, GPU, memory, network, disk, processes. |
| ![ASK](docs/img/cockpit-ask.png) | **Questions**: `theos ask` puts a question on every screen and waits. Guarded actions (disk wipes, firmware, deleting the journal) ask automatically. |
| ![Ghost overlay](docs/img/ghost-overlay.png) | **Ghost overlay** on the desk: ripples where Claude clicks, captions for what it types. |

- **HANDS** shows every event three ways: a firehose at real speed, a big
  card for the current action, and a **replay at human speed** that tells
  you how far behind live it is.
- **Super+Escape** freezes Claude and everything it started, instantly.
- Everything is journaled to `/var/lib/theos/journal/` (append-only).

## How it's built

```
Claude (Anthropic) ⇄ Claude Code (user claude, tmux) ─hooks→ theos hook ─┐
                                └─ Bash → theos CLI ─────────────────────┤
                                                                         ▼
     theosd (root): event bus · journal · /proc + NVML + eBPF sensors · cockpit :7700
                                                                         │
     Hyprland on NVIDIA: theos session → MIND · HANDS · DESK · VITALS ◄──┘
```

- `crates/theos`: Rust. `theosd` (daemon) and `theos` (CLI + Claude Code hook)
- `cockpit/`: the monitor UI (plain HTML/JS, embedded in theosd)
- `overlay/`: the ghost overlay (GTK4 layer-shell)
- `brain/`: Claude's operator manual and managed Claude Code settings
- `nix/`: NixOS module, hardware support (NVIDIA / AMD / Intel / VM), hosts (`generic`, `rig`, `vm`), guided installer ISO

Design and reasoning: [docs/design.md](docs/design.md).
Install on any x86-64 PC, or try it in a VM first (`nix run github:techbeast34/TheOS#vm`): [docs/install.md](docs/install.md).

## Develop

```bash
cargo test
```

Run the stack unprivileged, without hardware:

```bash
export THEOS_SOCK=/tmp/theos.sock THEOS_STATE=/tmp/theos THEOS_DEV=1 THEOS_NO_KERNEL=1
cargo run --bin theosd &
python3 scripts/theos-demo --loop &
xdg-open http://127.0.0.1:7700/?role=hands
```

Check the NixOS configuration:

```bash
nix eval .#nixosConfigurations.rig.config.system.build.toplevel.drvPath
```

Build the packages:

```bash
nix build .#theos .#theos-ghost
```
