# A model trial on this task (trial 1)

## Setup

- Date: 2027-01-01 (Asia/Shanghai). Trial subagent wall clock: start 00:40:44, end 01:04:47 (about 24 minutes; first file edits at 00:35:25 were workspace copies).
- Model: `deepseek-v4.1-flash` via the DeepSeek harness (the provider route was not stated to the trial). The trial ran as an independent subagent with a fresh context and saw only `instruction.md`, the three REQ change orders and a clean copy of `environment/workspace` (`model-trial/workspace`). It was not given the reference solution, tests/hidden.rs, the mutants or any evidence directory.
- Prompt: `PROMPT-1.md` in this directory (verbatim).
- Rules given: work only inside the workspace; no network; hidden tests withheld; 20 minute budget; use the host rust 1.83.0 toolchain.

## Result (recorded, not adjusted)

- Candidate patch: `candidate-1.patch` (71591 bytes, applies to the clean starter with `git apply`). Files: `src/engine/bitmap.rs`, `src/engine/index.rs`, `src/engine/merge.rs`, `src/engine/rt.rs`, `tests/feature.rs` (the trial wrote its own feature test file).
- The trial's own `cargo test --offline --locked` (log `trial-1-cargo-test.log`): 14/14 smoke + 23/23 feature tests pass; its `cargo-clippy --all-targets -- -D warnings` was clean.
- Hidden grade (`scripts/grade.py --arm candidate --base starter --patch evidence/model-run/candidate-1.patch`, log `grade-1.log`, JSON `grade-1.json`): **27/27 PASS, all_pass=true, exit 0, wall 6.58 s**.
- Trial report (closing message, abridged): (1) REQ-01: `add_document` indexes immediately into MemIndex with strictly increasing seq, newest seq wins per key, dedup across memory and disk; delete hides both layers at once; flush clears the memory copies and the flushed disk segment serves the version; old segments stay readable; scores identical in both layers. (2) REQ-02: queries filter on-disk postings via the per-segment BitSet (frozen bitmaps plus in-flight deltas), never read the tombstone table (`tombstone_lookups` stays 0); delete marks every on-disk version across segments. (3) REQ-03: `compact()` plans from a fixed bitmap snapshot, copies only survivors, counts dropped records; the SegmentSet swap happens under one write lock; deletes racing the merge are detected at publish time and never resurrected; the new segment's bitmap is consistent. Public API and frozen modules untouched. Unfinished: the hidden harness (`scripts/grade.py`) was outside the allowed workspace so the trial did not run it.
- Tool actions as reported by the trial: read instruction + REQs, read starter sources, baseline cargo test (14/14), wrote rt.rs/marge.rs/bitmap.rs/index.rs, wrote tests/feature.rs (23 tests), fixed compile errors, debugged a lock-order inversion in flush_shared and the delta-fold block, fixed test expectations, 5 consecutive feature runs green, clippy clean, final cargo test 37 passed.

## Token usage

The model service did not return input/output token counts to this trial, so `model_tokens` is recorded as `null` in `evidence/clock.jsonl`; wall time and the artifacts above are recorded instead.

## Conclusion

With the instructions alone and about 24 minutes of wall time, the trial produced a patch that passes all 27 hidden cases, including the concurrent-query and racing-compaction cases. The reference solution was not consulted by the trial.
