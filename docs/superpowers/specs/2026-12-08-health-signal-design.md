# Health signal: full vs degraded (design)

2026-12-08 · approved by the owner in chat · size: small change

## Intent

The guard can be routed around by putting guarded commands in a script (`bash x.sh`
isn't matched). The owner wants to keep that route for emergencies, when TheOS is
broken (e.g. booted to a TTY, theosd down) and the guard can't reach a human. But
Claude must be able to tell an emergency from a healthy TheOS, without spending
tokens on it every turn.

On 2026-12-07 (windows-vm boot) theosd was up but no screen could show approval
questions until Desk Companion was installed: guarded commands hung for 9 minutes,
looked like denials, and left stale dialogs that popped up later.

## Goals

- A guard denial says plainly when it happened because TheOS is degraded, and says
  it fast (no 9-minute wait when nobody can see the question).
- `theos health`: one answer, `full` or `degraded` + what's missing, for the owner in
  a TTY or for Claude when unsure.
- A rule for Claude: DEGRADED denial → no script workaround unless the owner says in
  chat that it's an emergency. A human's "Deny" is final either way.

## Non-goals / anti-goals

- No per-turn or per-session status injection (token cost; the owner can say it).
- The guard does not read scripts (the bypass stays, by the owner's choice).
- Not a replacement for `theos doctor` (which stays the detailed check).

## Approaches considered

1. **Count question-capable screens in theosd** (chosen). Every cockpit page and
   Desk Companion's page use the same `/ws` session (`daemon/http.rs::session`); a
   counter there is exact.
2. Infer from desktop state (Hyprland running): wrong in windows-vm mode, where there
   is no desktop but Desk Companion can show questions.
3. `hub.events.receiver_count()`: includes non-screen subscribers; fragile.

## Design

- **theosd:** `Hub.screens: AtomicUsize`, incremented when a `/ws` session starts and
  decremented when it ends (drop guard). Exposed in `hub.state()` (so `/api/state`
  and the bus `state` op carry it) as `"screens": n`.
- **Guard (`cli/hook.rs`):** on a guard hit, before asking:
  - theosd unreachable → deny: `TheOS DEGRADED: theosd unreachable (<err>). Guarded
    action (<rule>) needs a human's approval and nobody can be asked.`
  - `screens == 0` → deny the same way: `TheOS DEGRADED: no screen can show approval
    questions (no cockpit page or Desk Companion connected).` No ask is created, so
    no stale dialog.
  - otherwise ask as today. A human's answer keeps today's wording.
- **`theos health`** (new subcommand, `cli/system.rs` next to `doctor`):
  `{"state":"full"|"degraded","missing":[...],"screens":n}`. Degraded if any of:
  theosd unreachable, journal not append-only, `screens == 0`, pause doesn't cover
  Claude (reuse doctor's checks). Exit status 0 for full, 1 for degraded, so a TTY
  user can run `theos health && echo ok`.
- **Rule** in `brain/CLAUDE.md` (shipped as Claude's instructions): two sentences,
  as in Goals.

## Left to the builder

- Exact message wording; whether `screens` counts gated (Desk Companion) and local
  pages separately in `state()` (one total is enough for the guard).
- Tests: counter up/down with a fake session; guard deny paths with a fake bus
  (no screens, unreachable); `health` verdict from fake checks.
