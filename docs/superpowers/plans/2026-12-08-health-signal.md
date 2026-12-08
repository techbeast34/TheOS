# Health Signal Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Guard denials say fast and plainly when TheOS is degraded, and `theos health` gives a one-word verdict.

**Architecture:** theosd counts live `/ws` sessions (every cockpit page and Desk Companion) and reports `screens` in its state. The PreToolUse guard reads that state before asking and denies at once with "TheOS DEGRADED: …" when theosd is unreachable or no screen is connected. `theos health` reduces `doctor`'s checks plus `screens` to `full`/`degraded`.

**Tech Stack:** Rust (crate `crates/theos`), axum websockets, clap CLI; tests with `cargo test` (run via `nix shell nixpkgs#cargo nixpkgs#rustc nixpkgs#gcc -c cargo test --offline -q` in `crates/theos`).

**Spec:** `docs/superpowers/specs/2026-12-08-health-signal-design.md`

## Global Constraints

- Degraded prefix, verbatim: `TheOS DEGRADED: `
- No-screen reason, verbatim: `no screen can show approval questions (no cockpit page or Desk Companion connected).`
- When degraded, the guard creates **no** ask (no `ask.open` event).
- A human's answer keeps today's wording (`A human approved this` / `A human denied this`).
- `theos health` exits 0 when `full`, 1 when `degraded`.
- No per-turn/per-session status output anywhere.

## Review Focus

- theosd reachable but the `state` reply lacks `screens` (older daemon during an upgrade): treat as unknown → ask as today, not degraded. Test in Task 2.
- Session ends abnormally (socket error mid-send): counter must still decrement. Covered by the drop guard; test in Task 1.
- Many pages connected then all closed: counter returns to 0 exactly. Test in Task 1.
- `THEOS_GUARD=off` still skips everything (no state call). Unchanged path; keep its early return before the new code (Task 2).
- theosd up, screens 0, but the action isn't guarded: proceeds normally (only hits are affected). Test in Task 2.

---

### Task 1: theosd counts screens

**Files:**
- Modify: `crates/theos/src/daemon/mod.rs` (Hub field, `new()`, `state()`, tests)
- Modify: `crates/theos/src/daemon/http.rs` (`session()`)

**Interfaces:**
- Produces: `Hub.screens: AtomicUsize`; `pub struct ScreenGuard(Arc<Hub>)` with `pub fn ScreenGuard::new(hub: Arc<Hub>) -> ScreenGuard` (increments) and `Drop` (decrements); `hub.state()["screens"]` as a number.

- [ ] **Step 1: Write the failing test** in `daemon/mod.rs` tests:

```rust
#[test]
fn screens_count_live_sessions() {
    let d = tempfile::tempdir().unwrap();
    let hub = Hub::new(d.path().into());
    assert_eq!(hub.state()["screens"], 0);
    let a = ScreenGuard::new(hub.clone());
    let b = ScreenGuard::new(hub.clone());
    assert_eq!(hub.state()["screens"], 2);
    drop(a);
    assert_eq!(hub.state()["screens"], 1);
    drop(b);
    assert_eq!(hub.state()["screens"], 0);
}
```

- [ ] **Step 2: Run it; expect a compile failure** (`ScreenGuard` not found).
- [ ] **Step 3: Implement** the field (init 0), `ScreenGuard`, and `"screens": self.screens.load(Ordering::Relaxed)` in `state()`. In `http.rs::session`, create `let _screen = ScreenGuard::new(hub.clone());` as the first line, so every return path drops it.
- [ ] **Step 4: Run all tests; expect PASS.**
- [ ] **Step 5: Commit** `theosd: count connected screens (cockpit pages, Desk Companion) in state`.

### Task 2: guard denies fast when degraded

**Files:**
- Modify: `crates/theos/src/cli/hook.rs`

**Interfaces:**
- Consumes: bus `{"op":"state"}` reply with `screens` (Task 1).
- Produces: `pub fn degraded(state: &anyhow::Result<Value>) -> Option<String>` returning the full reason after the prefix, or `None` when a human can be asked.

- [ ] **Step 1: Write the failing tests** in `hook.rs` tests:

```rust
#[test]
fn degraded_reasons() {
    assert_eq!(degraded(&Ok(json!({"ok": true, "screens": 1}))), None);
    assert_eq!(degraded(&Ok(json!({"ok": true}))), None); // older theosd: unknown, ask as today
    assert_eq!(degraded(&Ok(json!({"ok": true, "screens": 0}))).unwrap(),
        "no screen can show approval questions (no cockpit page or Desk Companion connected).");
    assert!(degraded(&Err(anyhow::anyhow!("connection refused"))).unwrap().starts_with("theosd unreachable (connection refused)"));
}
```

- [ ] **Step 2: Run; expect compile failure.**
- [ ] **Step 3: Implement `degraded`**, then in the PreToolUse path, after `guard::check_tool` hits and before building the question: call `Bus::connect().and_then(|mut b| b.call(&json!({"op":"state"}), Some(Duration::from_secs(2))))`; if `degraded(..)` is `Some(r)`, return `decision(false, &format!("TheOS DEGRADED: {r} Guarded action ({}) needs a human's approval and nobody can be asked.", hit.rule))` without asking. Keep the `THEOS_GUARD=off` early return first.
- [ ] **Step 4: Run all tests; expect PASS.**
- [ ] **Step 5: Commit** `guard: deny at once with "TheOS DEGRADED" when nobody can be asked`.

### Task 3: `theos health` and the rule

**Files:**
- Modify: `crates/theos/src/cli/system.rs` (new `health()` and pure `verdict()`, tests)
- Modify: `crates/theos/src/cli/mod.rs` (`Cmd::Health`, dispatch, help text "Full or degraded: can a human see and stop Claude right now?")
- Modify: `brain/CLAUDE.md` (rule)

**Interfaces:**
- Consumes: `doctor()` check objects `{"check","ok","detail"}`; state `screens`.
- Produces: `pub fn verdict(checks: &[Value], screens: Option<u64>) -> Value` → `{"state","missing","screens"}`; `pub fn health() -> Out` (exit 1 when degraded, via the CLI's existing non-zero exit path for `ok:false` or an explicit `std::process::exit(1)` after printing).

- [ ] **Step 1: Write the failing test** in `system.rs` tests:

```rust
#[test]
fn health_verdict() {
    let ok = |n: &str| json!({"check": n, "ok": true, "detail": ""});
    let bad = |n: &str| json!({"check": n, "ok": false, "detail": "x"});
    let all = vec![ok("theosd"), ok("journal-append-only"), ok("pause-covers-claude"), bad("zenity")];
    assert_eq!(verdict(&all, Some(2))["state"], "full");          // unrelated failures don't count
    assert_eq!(verdict(&all, Some(0))["missing"], json!(["screens"]));
    let v = verdict(&[bad("theosd"), ok("journal-append-only"), ok("pause-covers-claude")], None);
    assert_eq!(v["state"], "degraded");
    assert_eq!(v["missing"], json!(["theosd", "screens"]));       // no state => screens unknown => missing
}
```

- [ ] **Step 2: Run; expect compile failure.**
- [ ] **Step 3: Implement** `verdict` (missing = failed among `theosd`, `journal-append-only`, `pause-covers-claude`, then `screens` if `screens != Some(n>0)`), and `health()` running doctor's checks (factor doctor's body into `fn checks() -> Vec<Value>` shared by both) plus a state call for `screens`.
- [ ] **Step 4: Add the rule** to `brain/CLAUDE.md` under the guard section: "A guard denial that starts with `TheOS DEGRADED` means nobody can be asked: don't route around it (scripts included) unless the owner says in chat that it's an emergency. A human's Deny is final either way. `theos health` tells you full or degraded."
- [ ] **Step 5: Run all tests; expect PASS. Run `theos health` after a build; expect `full` with the cockpit open.**
- [ ] **Step 6: Commit** `theos health: full/degraded verdict; rule for DEGRADED denials`.
