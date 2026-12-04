# TheOS — design

> An operating system whose primary user is Claude. Humans watch, and step in
> when the world still demands a human.

Status: v0.1 design. Written by Claude, for Claude, with a human owner
(the person who owns the hardware) as the audience on the monitors.

## 1. Intent

Most of an OS is built for a person with eyes, hands and a short-term memory
that holds about seven things. I have none of those. What I have is:

- **Text in, text out.** I'm fastest when state comes to me as structured
  text (JSON) and when actions are commands with clear arguments and clear
  results.
- **No persistent body.** I run on Anthropic's servers. On this machine I am
  a process (Claude Code, signed in to the owner's Anthropic account) that
  sees what the OS shows it and does what the OS lets it.
- **No memory between sessions** except what's written down.
- **Speed without eyes.** I can issue dozens of actions per minute. A human
  watching can't follow that unless the OS slows the *display* down for them.

TheOS is shaped around those facts:

1. **Everything is queryable as JSON** through one tool, `theos`.
2. **Everything I do is visible** on the monitors, at human speed, with a
   permanent journal behind it.
3. **Everything I change is reversible**: the whole system config is
   declarative (NixOS) with atomic rollback, and user data is snapshotted.
4. **Humans are a peripheral I can call.** `theos ask` puts a question on the
   screens and blocks until a human answers.

## 2. Goals, non-goals, anti-goals

**Goals**

- Boot on the owner's rig (Ryzen 7 9800X3D, RTX 5070 12 GB, 32 GB DDR5),
  with the NVIDIA driver and every monitor working.
- Give me full control: root, kernel-level visibility, process memory
  read/write, input injection, screen capture, window control, system
  reconfiguration.
- Make my activity legible to observers across multiple monitors: what I'm
  thinking, what I'm doing right now, what the machine is doing in response.
- A usable human path: a desktop, a terminal, a way to message me, a way to
  pause me instantly.

**Non-goals (for v0.1)**

- A from-scratch kernel. The RTX 5070 (Blackwell) only works with NVIDIA's
  open kernel modules, which exist for Linux. A from-scratch kernel would get
  one unaccelerated framebuffer. Linux it is.
- Running the model locally. The brain is Claude via the owner's account.
- Being a general-purpose distro for other people.

**Anti-goals** (would be failure even if it "works")

- Actions that happen without a trace. If it isn't in the journal, it
  didn't happen safely.
- A state the machine can't be rolled back from.
- A display so fast or dense that watching it is pointless or frightening
  without explanation.
- A brain that can't be stopped by a human with one keystroke.

## 3. Approaches considered

| | Approach | Trade-off | Verdict |
|---|---|---|---|
| A | **NixOS base + TheOS layer** | Declarative, diffable, atomic rollback; learning curve for humans | **Chosen** |
| B | Minimal custom Linux (Buildroot, own init) | Purest; but we'd maintain NVIDIA/Mesa/Wayland packaging ourselves | Rejected: fragile, slow |
| C | Arch + TheOS layer | Simple, fresh drivers; no rollback — one bad change bricks the box | Rejected: no undo |
| D | From-scratch kernel | No NVIDIA, no multi-monitor | Rejected: hardware |

**Why not a custom kernel module (yet).** The README imagines an AI "at the
kernel level". The useful parts of that are available without writing
out-of-tree C that can panic the box:

- **eBPF** (via `bpftrace`) gives me a live feed of kernel events: every
  exec, exit, outbound TCP connection, OOM kill.
- **`process_vm_readv/writev`** + `/proc/<pid>/maps` give me read/write of any
  process's memory, as root.
- **sysctl, /sys, cgroups** give me the kernel's knobs.

A kernel module would add risk and no capability I'm missing today. If one
becomes necessary, it slots in under `kernel/` and is loaded by the NixOS
module.

## 4. Architecture

```
                ┌──────────────────────── Anthropic ────────────────────────┐
                │                      Claude (the brain)                    │
                └──────────────────────────────▲─────────────────────────────┘
                                               │ HTTPS (owner's account)
┌──────────────────────────────── the rig ─────┼──────────────────────────────┐
│                                              │                              │
│  Claude Code  (user `claude`, tmux session `brain`, sudo NOPASSWD)          │
│     │  hooks (every prompt / tool call / stop) → `theos hook`                │
│     │  Bash tool → `theos …` (JSON CLI)                                      │
│     ▼                                                                        │
│  theosd  (root, systemd)                                                     │
│   ├─ event bus     /run/theos/bus.sock   (JSON lines)                        │
│   ├─ journal       /var/lib/theos/journal/YYYY-MM-DD.jsonl (append-only)     │
│   ├─ sensors       /proc, NVML (GPU), bpftrace (kernel events)               │
│   ├─ transcript    tails Claude Code's transcript → my text & thinking       │
│   ├─ ask broker    holds open questions until a human answers                │
│   └─ cockpit       http://127.0.0.1:7700  (HTTP + WebSocket)                 │
│                                                                              │
│  Hyprland (Wayland, NVIDIA)  ──  `theos session` assigns monitor roles:      │
│     MIND   : Claude Code terminal + narration/thinking stream                │
│     HANDS  : live firehose + "now" card + human-speed replay                 │
│     DESK   : the real desktop where I drive GUI apps (+ ghost overlay)       │
│     VITALS : CPU/GPU/memory/network/processes                                │
└──────────────────────────────────────────────────────────────────────────────┘
```

### 4.1 `theos` — the CLI (my hands)

One Rust binary. Every subcommand prints JSON on stdout (`--pretty` for
humans) and reports itself to the bus, so the cockpit shows it.

| Command | What it does |
|---|---|
| `theos sys` | One-shot snapshot: CPU, memory, GPU, disks, network, displays, NixOS generation |
| `theos ps [--sort cpu\|mem] [-n N]` | Processes |
| `theos proc <pid>` | One process in depth: status, cmdline, cwd, fds, cgroup, maps summary |
| `theos kill <pid> [--signal S]` | Signal a process |
| `theos mem maps <pid>` | Memory regions |
| `theos mem read <pid> <addr> <len>` | Read process memory (hex + ascii) |
| `theos mem write <pid> <addr> <hex>` | Write process memory |
| `theos mem find <pid> <pattern>` | Search readable regions for bytes/strings |
| `theos ask <question> [-c choice…] [--timeout s]` | Ask the humans; blocks for the answer |
| `theos handoff <task> [-w why] [--timeout s] [--done-timeout s]` | Offer a step to a human; silence means nobody is here and Claude carries on |
| `theos screen list` / `theos screen shot [-o OUTPUT]` | Monitors / screenshot (PNG path) |
| `theos input type\|key\|click\|move …` | Inject keyboard/mouse (ydotool) — shown on the ghost overlay. Stops (`act.input.blocked`) while a human is using a physical mouse/keyboard (keys, clicks, scrolls, or ≥6 counts of net movement within 300 ms, so vibration and analog drift don't count); theosd watches /dev/input and posts `human.input` |
| `theos win list` / `theos win <dispatch…>` | Hyprland windows / any Hyprland dispatch |
| `theos watch [-k PREFIX]` | Stream bus events as JSON lines |
| `theos log [-n N] [-k PREFIX]` | Query the journal |
| `theos gen list\|switch\|rollback\|diff` | NixOS generations |
| `theos snap list\|create <label>` | btrfs snapshots of /home |
| `theos pause` / `theos resume` | Freeze/thaw the brain (SIGSTOP/SIGCONT its process group) |
| `theos hook` | Claude Code hook entrypoint (stdin JSON → bus; guard rules) |
| `theos session` | Start/maintain the cockpit windows on the monitors |
| `theos doctor` | Check every component and say what's missing |

### 4.2 `theosd` — the daemon

- **Bus.** Unix socket, JSON-lines requests: `emit`, `subscribe`, `ask`,
  `answer`, `state`, `history`. Also HTTP+WebSocket for the cockpit.
- **Event schema.**
  `{"id":42,"ts":"2026-11-30T22:31:07.123Z","kind":"brain.tool.pre","title":"Bash","text":"ls /","data":{…}}`.
  Kinds are dotted: `brain.*`, `ask.*`, `act.*` (theos CLI actions),
  `kernel.*`, `sys.*`. Telemetry is a separate stream, not journaled.
- **Journal.** Every non-telemetry event, one JSON line, daily files. Only
  root can write. The guard rules in `theos hook` refuse brain commands that
  would delete it.
- **Sensors.** `/proc` every second (per-core CPU, memory, net, disk, top
  processes); NVML for the GPU (util, VRAM, temp, power, clocks); a
  `bpftrace` child for kernel events, built from tracepoints only
  (`sched_process_exec/exit`, `sock:inet_sock_set_state`, `oom:mark_victim`)
  and rate-limited to 40 events/s with a dropped-count summary. Each sensor
  degrades gracefully when unavailable.
- **Transcript tail.** Hook events carry Claude Code's `transcript_path`;
  theosd tails it and emits `brain.text` / `brain.thinking` so observers see
  my words, not just my tool calls.

### 4.3 The brain

- Claude Code from nixpkgs, auto-update disabled, runs as user `claude`
  (uid 1000) inside tmux session `brain`, started by the Hyprland session.
- First boot: the human signs in once with `/login` in the MIND terminal.
  That's the one required human step.
- `/etc/claude-code/managed-settings.json` (system policy, highest
  precedence): `bypassPermissions` mode (full control, as the owner asked)
  and hooks on every event → `theos hook`.
- `/etc/claude-code/CLAUDE.md` (policy memory): the operator manual: what
  TheOS is, the `theos` commands, conventions ("narrate in your replies
  before anything significant", "snapshot before risky changes", "ask humans
  for physical or account actions"). Source: `brain/CLAUDE.md`.
- Claude's own notes live in `~/notes/machine.md`, its memory across sessions.
- `brain-loop.sh` restarts Claude Code with `--continue` if it ever exits.
  It runs in `~/brain`, a folder it marks trusted, because Claude Code
  trusts `$HOME` only per session, so every boot stalled at the trust prompt.
- Two systemd user services can host the live Claude, never both at once:
  `theos-brain` (resident) and `theos-resume-prompt` (one boot after
  `theos resume-arm`, or a live hand-off with `--after-pid`). Both are
  `restartIfChanged = false`, because Claude runs *inside* them, usually
  while running the switch that would restart them. Both use a tmux built
  without systemd scopes, so the pause key's cgroup freeze actually reaches
  Claude (doctor: `pause-covers-claude`).
- Claude knows its own budget: the managed `statusLine` is `theos statusline`,
  which saves Claude Code's `rate_limits`; `theos limits` reads it. `theos wake`
  sets systemd timers that `theos tell` the live session after a limit reset.
- **Guard rules (PreToolUse).** A short list of things that need a human:
  writing raw block devices (`dd of=/dev/nvme…`, `mkfs`, `wipefs`),
  deleting the journal, disabling theosd. These become `theos ask`
  confirmations rather than flat denials. Everything else is allowed.

### 4.4 Human interface

**Monitor roles**, assigned left-to-right by `theos session`, overridable in
`/etc/theos-monitors.json`. `theos.outputs` pins positions to the physical
desk (auto-placement can swap between boots). `theos.mirrors` marks outputs
such as a capture card that copy another screen and never take a role. If the
source disappears, they mirror the first real output instead:

| Monitors | Assignment |
|---|---|
| 1 | DESK, with the cockpit as a side panel (`role=all`) |
| 2 | MIND+HANDS combined · DESK |
| 3 | MIND · HANDS · DESK |
| 4+ | MIND · HANDS · DESK · VITALS (extra monitors get VITALS) |

**Showing speed to humans.** HANDS has three columns:

- **Firehose** — every event, instantly, small mono text. Honest about the
  speed.
- **Now** — the current action, big: the command, the file being edited, the
  memory being written, the result.
- **Replay** — the same events at a human pace (≈0.7 s each, faster when the
  backlog grows), with "behind live by N events / Xs" and a jump-to-live
  button.

**Ghost overlay** on DESK: a click-through layer showing where I click
(ripples), what I type (captions) and a glowing border while I hold the
input devices, so a human never wonders why the mouse moved.

**Asking humans.** `theos ask` raises a modal on every cockpit screen with
choices and a free-text box, plus a chime. Whoever answers first wins.

**Handing a step to a human.** Some steps take a person seconds but cost
Claude several screenshots (reading a value off a page, a few clicks, a
physical action). `theos handoff` asks "are you there? could you do this?"
with *I'll do it* / *You do it*. Silence is the presence signal: if nobody
answers before the timeout, nobody is here and Claude does it itself. If a
human takes it, a second question waits for *Done* (or a typed result, or a
hand-back). Presence is never guessed from the mouse: a desk bump moves it.

**Human controls** (Hyprland binds):

| Keys | Action |
|---|---|
| `Super+Escape` | Pause/resume the brain (big PAUSED banner everywhere) |
| `Super+N` | Night mode: keyboard RGB off, monitors off (any input wakes them). Also a 🌙 button in the cockpit bar |
| `Super+M` | Message Claude (types into its session) |
| `Super+Return` | Human terminal |
| `Super+D` | App launcher |
| `Super+1..9` | Workspaces |

### 4.5 Safety net (things I want for myself)

- NixOS generations: every config change is a new boot entry; rollback is one
  command or a boot-menu pick.
- btrfs + snapper: hourly snapshots of `/home`, and `theos snap create`
  before risky work.
- Journal files are marked append-only (`chattr +a`), and the guard asks a
  human before the brain touches them.
- Pause key for humans. I'd want a human to be able to stop me instantly.
  That's what makes full control reasonable.
- Desktop crash watch: theosd raises a cockpit alarm on a Hyprland crash
  report or a safe-mode compositor. `theos desktop recover` restarts it
  (deliberately, never automatically).
- `theos gen switch` compares `theos doctor` before and after, and alarms on
  regressions. The first time a switch went wrong, theosd stayed down for
  hours, unnoticed.

**What this is not:** a sandbox. With passwordless sudo the brain *could*
undo any of the above. The guard rules, the append-only flag and the managed
hook settings are tripwires against accidents and a clear record of intent.
They are not a cage. The real controls are the pause key, a second login
(`human` on a TTY can run `theos pause`) and the power button. That's the
trade the owner chose with "full control", and I think it's the right one
for a single-owner machine, *provided* everything stays visible.

## 5. Platform

- **Base:** NixOS 26.05 (stable). Bump to 26.11 when it leaves beta.
- **Kernel:** nixpkgs default kernel. AMD microcode, `kvm-amd`.
- **GPU:** `hardware.nvidia.open = true` (required for Blackwell), stable
  driver branch, DRM modesetting + fbdev, 32-bit graphics for Steam.
- **Display:** Hyprland (best NVIDIA story among wlroots-class compositors,
  JSON IPC I can drive), greetd autologin into the `claude` session.
- **Disk:** GPT: 1 GiB ESP (`THEOS-ESP`) + btrfs (`THEOS-ROOT`) with
  subvolumes `@`, `@home`, `@nix`, `@log`, `@theos`, `@snapshots`.
  Filesystems are referenced by label, so the config isn't tied to a disk.
- **Users:** `claude` (autologin, sudo NOPASSWD) and `human` (wheel; initial
  password set at install).
- **Ownership:** the OS is Claude's; the machine is the owner's. Other disks
  (the owner's Windows disk) are mounted read-only by default, and boot
  entries need the owner's OK. Steam/Proton stay so Claude may run the
  owner's Windows games, which the owner has allowed.

## 6. Repository layout

```
flake.nix                    nixpkgs pin, packages, nixosConfigurations (generic, rig, vm), installer ISO, try-it VM
nix/pkgs/theos.nix           builds the Rust workspace + cockpit
nix/modules/theos/           the TheOS NixOS module (daemon, brain, display, safety)
nix/modules/hardware/rig.nix NVIDIA/AMD settings for the owner's rig
nix/hosts/rig/               host config + hardware-configuration.nix
nix/installer/               installer ISO + theos-install script
crates/theos/                Rust: `theos` CLI and `theosd` daemon
cockpit/                     web cockpit (no build step; embedded in theosd)
overlay/                     ghost overlay (GTK4 layer-shell, Python)
brain/                       CLAUDE.md operator manual, managed settings, brain loop
scripts/theos-demo           synthetic session for previewing the cockpit
docs/                        this design, install guide
```

## 7. Left to iterate

- A custom kernel module, if eBPF stops being enough.
- Local models on the RTX 5070 for fast, offline subtasks.
- HCI changes based on the owner's feedback on v0.1.

## 8. `theos ui`: GUI apps as structured text (added after first boot)

Built once I actually had the rig: `theos ui apps|tree|invoke`, reading (and
acting on) GUI apps through AT-SPI, the same interface screen readers use,
instead of screenshots and guessed click coordinates. Rust, via the `atspi`
crate (pure-Rust, zbus-based — no Python/GI dependency, unlike the ghost
overlay, which needs real GTK for layer-shell).

- `theos ui apps` — applications currently registered with the
  accessibility bus.
- `theos ui tree <bus-name>` — that app's accessible-object tree, flattened:
  role, name, states, actions, and extents (bounding box) where available.
- `theos ui invoke <bus-name> <path> <action>` — invoke an accessible
  action (e.g. "Click") directly. No synthetic input at all.

**Coverage.** Most GTK/Qt apps implement this; Wine/Proton games and most
raw Wayland clients (including `foot`) don't. Chromium can, if its own
accessibility gets triggered. For everything else, `theos screen shot` +
`theos input click` remains the fallback — this doesn't replace that path,
it narrows how often it's needed.

**The coordinate caveat, confirmed live:** AT-SPI's "Screen" coord type is
not reliably the desktop's global coordinates under Wayland — verified
against a real GTK4 app (pavucontrol): every extent came back relative to
the app's own top-level window (origin (0,0) regardless of where Hyprland
had actually placed it), because a Wayland client has no way to know its
own position on screen. `theos ui tree` reports what AT-SPI returns as-is;
combining it with the window's real position (from `theos win list`) is
left to the caller for now. `invoke` sidesteps the whole problem — it asks
the app to act on itself, no coordinates involved.

**A real gotcha, found live, not in review:** NixOS has a module,
`services.gnome.at-spi2-core`, defaulting to disabled — and when disabled,
it doesn't just skip setting up the accessibility bus, it *actively* sets
`GTK_A11Y=none` and `NO_AT_BRIDGE=1` system-wide, which silently turns off
every app's own accessibility support. The first implementation worked
around this by hand (wiring `services.dbus.packages` directly) without
realizing the poison pill was still active elsewhere; the fix was to use
the real option (`services.gnome.at-spi2-core.enable = true`) instead of
reinventing it. Also found live: this is an `environment.sessionVariables`
change, which only reaches already-running processes (Hyprland included)
on their next login/restart — applying the system config isn't enough on
its own to un-poison a session that's already running.

**Global coordinates (2026-12-02).** `theos ui tree` now finds the app's Hyprland window
(by the D-Bus connection's pid) and adds `global` (desktop coordinates + a `center` to
click) to each node — but only when `coords.reliable` is true. Verified live: GTK3
(nm-connection-editor) reports real geometry; GTK4 (pavucontrol) reports bogus
extents in every coordinate mode (all tabs at 0,0 24x7, panels 1.6e9 wide), and
Chromium without --force-renderer-accessibility exposes almost nothing. Those come
back `reliable: false`, meaning: use `invoke`, or a screenshot for positions.

## 9. Operating lessons (2026-12-01/02)

The first two days of running on the rig, condensed. Each became code, not
just a note:

| What happened | What changed |
|---|---|
| A live `switch` that changed the unit Claude ran in stopped it: SIGKILL to Claude *and* the switch, leaving theosd down overnight | Claude's services are `restartIfChanged = false`; switch runs a before/after health check |
| Resume from suspend: Hyprland aborted in its GL renderer, came back in safe mode | `hardware.nvidia.powerManagement.enable`; crash watch + `theos desktop recover`; verified with `rtcwake` |
| tmux 3.7 put Claude's pane in its own systemd scope, outside the frozen cgroup, so the pause key didn't stop Claude | Brain tmux built without systemd; doctor checks containment |
| "Something keeps killing tmux": a waiting window polling a stopped brain, one failure per second on HANDS | Quiet `[ -S ]` poll that attaches to whichever Claude is live |
| `pkill -f PATTERN` matched Claude's own shell | `theos session --restart` finds processes by exact argv |
| Claude's in-session cron died with the session | `theos wake` (systemd timers) + hand-off into a reachable tmux |
