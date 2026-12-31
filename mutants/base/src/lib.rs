//! Tern search kernel: the environment for the near-real-time visibility,
//! delete-bitmap filtering and merge-time tombstone cleanup feature task.
//!
//! The crate is intentionally small and dependency-light: the whole engine is
//! built on the standard library plus one vendored checksum crate, so the
//! grader can build it offline with a pinned Rust toolchain.
#![forbid(unsafe_code)]

pub mod engine;

pub use engine::clock::{Clock, ManualClock, SharedRng};
pub use engine::doc::Doc;
pub use engine::error::{TernError, TernResult};
pub use engine::gen::generate_corpus;
pub use engine::hit::Hit;
pub use engine::index::{CompactReport, Engine, FlushReport, Options};
pub use engine::score::tokenize;
pub use engine::stats::Stats;
