# Tern search kernel: near-real-time visibility, delete-bitmap filtering and merge-time tombstone cleanup

You are given a small local full-text search kernel written in Rust (the crate
`tern-engine`, workspace `environment/workspace`). Its frozen on-disk format
stores documents and an inverted index per segment (`seg-<id>.tern`), a
write buffer flushes batches to disk, deletion is recorded in a per-segment
tombstone table, and a compaction pass merges segments.

The starter engine has three shortcomings that you must fix without changing
the frozen baseline behaviour (segment format, tokeniser, scoring formula,
multi-term AND semantics, result ordering and the existing public smoke tests):

1. **REQ-01 - near-real-time visibility.** A write is only visible after a
   flush. Make a written document searchable immediately in an in-memory index
   (`Engine::add_document`), assign it a write sequence number (`seq`) that
   strictly increases and is the visibility order, and make `Engine::query`
   merge the memory layer with the on-disk layer and return one hit per key
   (the newest version wins). After a successful flush the flushed version
   moves to the disk layer; older disk segments stay readable. Deleting a key
   hides it at once from both layers.
2. **REQ-02 - delete-bitmap filtering.** Queries must filter deleted on-disk
   documents with the per-segment delete bitmap (`engine/bitmap.rs`,
   `BitSet` / `SegmentBitmap`) instead of consulting the tombstone table: the
   `Stats.tombstone_lookups` counter must not grow during a query. The merge
   pass receives a cheap immutable snapshot of the bitmap (`BitSet::clone` /
   `SegmentBitmap::snapshot`).
3. **REQ-03 - merge-time cleanup.** A compaction must copy only the surviving
   (live) doc records and rebuild a fresh segment; the reader-visible segment
   set must be replaced atomically, so a concurrent query observes either the
   old set or the new set, never a mixture; a deletion committed before the
   merge is published must never be resurrected by it.

## Where to work

- Edit `environment/workspace/src/engine/{rt,bitmap,merge}.rs` and
  `environment/workspace/src/engine/index.rs` (plus tests you add). Do not
  change the public API of `doc.rs`, `error.rs`, `hit.rs`, `score.rs`,
  `segment.rs`, `stats.rs`, `gen.rs`, `clock.rs` or `lib.rs`.
- The frozen scoring function `score_doc(tf_total, doc_len)` and the segment
  format are part of the contract: a legal query's relevance scores must not
  change.
- The workspace builds offline: run `cargo test --offline --locked` inside
  `environment/workspace` with a pinned Rust toolchain.

## Verification

From the task root:

- `python scripts/grade.py --arm starter` -> the starter fails the feature cases.
- `python scripts/grade.py --arm reference` -> 27/27 hidden cases, all_pass=true.
- `python scripts/grade.py --arm candidate --patch <your.patch>` -> grades your patch
  (the patch is applied on top of the reference arm by default; use `--base starter`
  to apply a patch written against the clean starter workspace).
- `python scripts/mutants.py` -> five mutant patches must each fail at least one
  hidden case.
- `python scripts/audit.py` -> verifies patch directory, seeds and test hashes.
- `make lint`, `make test COVERAGE=1`, `make fmt-check`, `cargo clippy -- -D warnings`.

See `REQ-01-visible-writes.md`, `REQ-02-delete-bitmap.md`,
`REQ-03-merge-cleanup.md` for the change orders, `rubric/rubric.yaml` for the
grading rubric and `blocking.yaml` for the blocking criteria.
