# Task 3 report: usbrelay relay core

Implementation: crates/theos-usbrelay/src/relay.rs (`Hooks`, `relay()`, `Filter`). Two directions run as two futures in one select!, using split() halves and two Framers sharing one IdState. QEMU->dev forwards each framed packet's raw bytes. dev->QEMU runs interrupt packets on keyboard endpoints through the filter.
- Layout choice: the layout whose report_id equals the first byte, else the id-less layout, else forward.
- Chord fires when Esc is newly pressed (versus the previous unfiltered set for that ep and report id) with LGUI or RGUI held.
- On fire the packet is replaced by interrupt_packet(same id, same ep, release_all, current ids64). Later reports on that endpoint are dropped until none of Esc/LGUI/RGUI is pressed. The next report is then forwarded, so held keys come back.
- Relay-level chord_active flag: pause() is called only on the false->true transition. The flag clears when no endpoint is suppressing.
- human_input(): every interrupt packet on a keyboard endpoint counts, debounced to 500 ms (tokio::time::Instant, so tests use start_paused).
- EOF on either side returns Ok after flush. I/O and FrameError return Err.
- Deps: anyhow, tokio (io-util, macros, rt, time, sync; dev adds test-util).

## TDD
RED: implementation was written together with the tests, so I stubbed the filter (temporary `red` feature that makes handle() return Forward) and ran `nix develop -c cargo test -p theos-usbrelay --features red relay`:
pause_chord_suppressed FAILED, held_key_restored FAILED, human_input_debounced FAILED, two_endpoints_one_pause FAILED; passthrough, qemu_to_dev_unchanged and super_e_passes ok (3 passed, 4 failed). The stub and feature were then removed.
GREEN: `nix develop -c cargo test -p theos-usbrelay`: 22 passed, 0 failed (7 relay tests + hid + proto).

## Tests
passthrough_is_byte_identical (1000 packets), qemu_to_dev_unchanged, pause_chord_suppressed, super_e_passes, held_key_restored, two_endpoints_one_pause, human_input_debounced.

## Concerns
- The real RED was via a stub, not a missing function.
- A second pause could fire if the chord is re-pressed on endpoint B after A has already left suppression (flag cleared); acceptable.
- Suppression ends only when Esc and both GUI keys are all released (not "all keys up"), per the held-key requirement.
- Hooks are called inline on the dev->QEMU path, so they must not block.
- Cargo.lock changed (new deps).

## Fix report (review follow-up)
Changes in relay.rs:
- Suppression and prev-set state are now keyed by (endpoint, report id), so a consumer/system report on the same endpoint neither ends suppression nor is filtered. It is forwarded unchanged.
- pause() refractory of 300 ms (PAUSE_REFRACTORY): a chord detected within 300 ms of the last pause() still gets the release-all replacement and suppression, but does not call pause() again.
- Cargo.toml: the dev-dependency tokio now only adds `test-util`; file ends with a newline.
New tests: consumer_report_mid_chord_does_not_end_suppression (id 1 keyboard + id 2 layout on one endpoint; checks the id byte in the release-all and a byte-identical consumer report), second_pause_within_refractory_is_skipped (paused time), super_shift_s_passes, rgui_esc_pauses, esc_first_then_super_does_not_pause, ids64_replacement_carries_64bit_id (hellos from both sides, 64-bit id preserved). Report-id layout: pressed() checks and strips the id byte; release_all emits it.
Command: `nix develop -c cargo test -p theos-usbrelay relay` -> 13 passed, 0 failed.
Note: I did not run a separate RED for these (fix and tests were written together).
