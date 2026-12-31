# A model trial on this task (trial 2)

## Setup

- Date: 2027-01-01 (Asia/Shanghai). Trial subagent wall clock: start 00:41:04, end 00:52:33 (about 11.5 minutes).
- Model: `deepseek-v4.1-flash` via the DeepSeek harness. The trial ran as an independent subagent with a fresh context and saw only `instruction.md`, the three REQ change orders and a clean copy of `environment/workspace` (`model-trial-2/workspace`). It was not given the reference solution, tests/hidden.rs, the mutants or any evidence directory.
- Prompt: `PROMPT-2.md` in this directory (verbatim).
- Rules given: work only inside the workspace; no network; hidden tests withheld; 20 minute budget; use the host rust 1.83.0 toolchain.

## Result (recorded, not adjusted)

- Candidate patch: `candidate-2.patch` (34099 bytes, applies to the clean starter with `git apply`). Files: `src/engine/bitmap.rs`, `src/engine/index.rs`, `src/engine/merge.rs`, `src/engine/rt.rs`, `tests/features.rs`, `tests/concurrency.rs` (the trial wrote two test files).
- The trial's own `cargo test --offline --locked` (log `trial-2-cargo-test.log`): 14/14 smoke + 3/3 features + 2/2 concurrency = 19/19 pass.
- Hidden grade (`scripts/grade.py --arm candidate --base starter --patch evidence/model-run/candidate-2.patch`, log `grade-2.log`, JSON `grade-2.json`): **27/27 PASS, all_pass=true, exit 0, wall 4.39 s**.
- Trial report (closing message): unflushed writes are immediately searchable with increasing seq and newest-version dedup; queries filter disk postings via bitmaps without increasing `tombstone_lookups`; compaction drops deleted docs, rebuilds segments, and swaps the segment set atomically while preserving deletes racing compaction. No known unfinished items.
- Tool actions as reported by the trial: read instruction + REQs, read starter sources + smoke, baseline cargo test (14/14), rewrote rt.rs, bitmap.rs, merge.rs, index.rs, added tests/features.rs and tests/concurrency.rs, ran cargo test 19/19.

## Token usage

The model service did not return input/output token counts to this trial, so `model_tokens` is recorded as `null` in `evidence/clock.jsonl`; wall time and the artifacts above are recorded instead.

## Conclusion

With the instructions alone and about 11.5 minutes of wall time, the trial produced a patch that passes all 27 hidden cases, including the concurrent-query and racing-compaction cases. The reference solution was not consulted by the trial.
