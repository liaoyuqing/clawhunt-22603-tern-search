You are performing a bounded model trial for a coding benchmark task.

Workspace: the `model-trial-2/workspace` directory next to this prompt file
(a Rust crate named tern-engine, Rust 2021, one vendored dependency fnv).

Read the task statement at `instruction.md` and the change orders REQ-01-visible-writes.md,
REQ-02-delete-bitmap.md, REQ-03-merge-cleanup.md in the same directory. Implement the three
requirements in the starter workspace:
edit src/engine/rt.rs, src/engine/bitmap.rs, src/engine/merge.rs, src/engine/index.rs and tests as needed.

Rules:
- Work ONLY inside `model-trial-2/workspace`. Do not read or modify anything outside it.
- Hidden tests (tests/hidden.rs) are withheld; do not search for them.
- Do not use the network.
- Rust toolchain: use the installed toolchain rustc/cargo 1.83.0 (rustup toolchain
  x86_64-pc-windows-msvc); set CARGO_HOME to the shared cargo cache directory and
  CARGO_TARGET_DIR to the `targets/model2` directory next to this prompt.
  Run 'cargo test --offline --locked' to verify your edits.
- Keep your own time budget to roughly 20 minutes.

At the end, reply with: (1) model/provider name if you know it, (2) a numbered list of the
tool actions you took, (3) a short summary of what works and what is unfinished, (4) the
exact wall-clock start and end times (HH:MM:SS) of your work.
