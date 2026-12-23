MERGE c135eee (re-check of bed371a..c135eee)

No blocking issues remain.

## The merge of main 332712f (f9b16bb)

- `git merge-tree --write-tree bed371a 332712f` reports no conflicts. Its tree is byte-identical to f9b16bb, so the merge is git's automatic merge with no hand edits.
- PR #17 is kept whole: launcher/main.rs, src/activity.rs, src/tasks.rs, src/win.rs and src/api.rs are identical to main 332712f. src/host.rs drops no line of main's; it only adds the PR 10 code.
- PR 10 is kept whole: src/rdp.rs, gfx.rs, tiles.rs, session.html, config.rs and transport.rs are identical to bed371a. ImageQualityGate, the startup cleanup, StallWatchdog and FastZgfxDecompressor are all present.

## The N1 fix (c135eee, read)

- `connect_gate_limit` returns `None` unless `egfx_lossless` is set. That flag is set only when the exact guard actually wrote ImageQuality=1 or found it already set.
- So Full desktop H.264 connects are unbounded again, as on main.
- Exact starts are still limited to 10 s from guard acquisition.
- In `session()`, the hold deadline for an H.264 guard is computed from `hold_elapsed`. After a long connect the guard is released at once, so exact waiters get in.
- While an H.264 connect hangs, exact waiters still time out after 12 s and fall back. That is the behaviour of earlier rounds and is not new.
- The README wording matches the code.

## Run (Linux, clean build)

| command | result |
|---|---|
| `cargo clean -p access-portal`, then `cargo test --release` | 139 passed, 0 failed (includes the new `h264_connect_is_not_bounded_by_exact_gate_hold_limit`) |
| `cargo clean -p access-portal --target x86_64-pc-windows-gnu`, then `cargo check --tests --target x86_64-pc-windows-gnu` | ok, 1 warning (`created_at`, also on main) |
| `node tests/freeze_recovery.js` | 3/3 pass |
| `FREEZE_MS=15000 node tests/freeze_recovery.js` | pass, recovery 2 ms after the freeze |
| `node tests/print_queue.js` | 6/6 ok |

## Still open, not blocking

These are the "later" items from round 7, unchanged:
- L-a: a restricted account's connect over 10 s fails instead of falling back.
- L-b: needless watchdog repaints after a long page block on a slow link.
- L-c: the RTT estimate classes links near 2 Mbit/s as slow when only large batches are acknowledged.
- L4: two portal processes on one PC.
- L5: the value left behind after a crash followed by a downgrade.

Not checked here: real Windows connect times and browser timing (live test).
