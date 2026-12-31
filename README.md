# tern-search - Tern search-kernel feature implementation task

A self-contained Harbor-style coding task: a Rust full-text search kernel with
three feature requirements (near-real-time visibility, delete-bitmap query
filtering, merge-time tombstone cleanup). Everything is synthetic and offline.

## Layout

- `instruction.md` - task statement.
- `REQ-01-visible-writes.md`, `REQ-02-delete-bitmap.md`, `REQ-03-merge-cleanup.md` - change orders.
- `environment/workspace/` - the starter crate (`tern-engine`, Rust 2021, offline vendor with `fnv 1.0.7`).
- `solution/reference.patch` - reference solution (4 files: `rt.rs`, `bitmap.rs`, `merge.rs`, `index.rs`).
- `tests/hidden.rs` - 27 hidden grading cases (green on reference 27/27, starter 14/27).
- `mutants/` - five mutant patches V1-V5, each caught by at least one hidden case.
- `rubric/rubric.yaml`, `blocking.yaml`, `milestones.yaml`, `docs/graph.mmd`.
- `scripts/grade.py`, `scripts/mutants.py`, `scripts/audit.py`, `scripts/diff_scope.mjs`.
- `evidence/` - real command outputs captured on the build host.
- `evidence/model-run/` - two independent model trials on a clean starter.
- `licenses/` - license texts and the dependency license table.

## Run

Toolchain used for the evidence: Rust 1.83.0 (rustc 1.83.0, cargo 1.83.0).
Any recent stable Rust works; the crate has one vendored dependency.

```bash
cd environment/workspace && cargo test --offline --locked   # 14/14 public smoke
python scripts/grade.py --arm reference   # 27/27 hidden, all_pass=true
python scripts/grade.py --arm starter     # 14/27, all_pass=false
python scripts/mutants.py                 # V1-V5 all caught
python scripts/audit.py                   # ok=true
```

`make up`, `make req REQ=01`, `make grade ARM=reference`, `make mutants` wrap the same commands.

## Provenance

Original code written for this task; synthetic documents generated from the seed
`seed-tern-18`; no real crawl, user query log, credential or private data.
