# Environment used to produce the evidence

- rustc 1.83.0 (90b35a623 2024-11-26); cargo 1.83.0; rustfmt 1.8.0-stable; clippy 1.83.0
  (toolchain 1.83.0-x86_64-pc-windows-msvc installed with rustup).
- Host: Windows (Asia/Shanghai), 2027-01-01; the task package root is `<repo>`; the starter
  crate sits in `environment/workspace` inside `<repo>`.
- The proposal named the container image `rust:1.83.0-slim-bookworm` with `--network none`.
  During delivery the Docker Hub registry and its configured mirrors timed out repeatedly
  (the official rust image pull did not complete in 40+ minutes across 4 attempts), so the
  builds and grades were executed on the host toolchain rustc/cargo 1.83.0 instead.
  No command in the evidence logs was run inside the named container; this is disclosed.
- Dependency: `fnv 1.0.7`, vendored in `environment/workspace/vendor/fnv` and wired via
  `environment/workspace/.cargo/config.toml`; `cargo test --offline --locked` needs no network.

