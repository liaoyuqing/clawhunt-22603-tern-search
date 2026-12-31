//! Engine counters and the public statistics snapshot.

use std::sync::atomic::{AtomicU64, Ordering};

/// Live counters maintained by the engine.
#[derive(Debug, Default)]
pub struct Counters {
    pub queries: AtomicU64,
    /// Number of per-posting tombstone table lookups performed by queries.
    pub tombstone_lookups: AtomicU64,
    pub postings_scanned: AtomicU64,
    pub merges: AtomicU64,
}

impl Counters {
    pub fn add(&self, counter: &AtomicU64, n: u64) {
        counter.fetch_add(n, Ordering::SeqCst);
    }
}

/// Snapshot of the engine state.
#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub disk_segments: usize,
    pub mem_segments: usize,
    pub live_docs: usize,
    pub deleted_docs: usize,
    pub tombstones: usize,
    pub tombstone_lookups: u64,
    pub queries: u64,
    pub write_seq: u64,
}
