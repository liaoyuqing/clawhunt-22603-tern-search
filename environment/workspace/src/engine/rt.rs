//! Runtime layer: the write buffer, the background flush and the query path.
//!
//! The starter engine is the old behaviour: a write is only visible after the
//! buffer has been flushed to an on-disk segment, and a query reads the
//! on-disk segments one by one. REQ-01 and REQ-02 change this module.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use crate::engine::error::{TernError, TernResult};
use crate::engine::hit::Hit;
use crate::engine::score::{dedup_by_key, score_doc, sort_hits, tokenize};
use crate::engine::segment::{SegDoc, Segment};

/// A document waiting to be flushed to disk.
#[derive(Clone, Debug)]
pub struct PendingWrite {
    pub key: String,
    pub seq: u64,
    pub body: String,
}

/// The buffer of writes that have not been flushed yet.
#[derive(Debug, Default)]
pub struct WriteBuffer {
    pub pending: Vec<PendingWrite>,
    pub dirty_bytes: usize,
}

impl WriteBuffer {
    pub fn push(&mut self, key: String, seq: u64, body: String) {
        self.dirty_bytes += body.len();
        self.pending.push(PendingWrite { key, seq, body });
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn take(&mut self) -> Vec<PendingWrite> {
        self.dirty_bytes = 0;
        std::mem::take(&mut self.pending)
    }
}

/// Per-segment deletion records.
#[derive(Debug, Default)]
pub struct Tombstones {
    /// segment id -> sorted list of deleted local doc ids.
    pub by_segment: BTreeMap<u64, Vec<u32>>,
}

impl Tombstones {
    /// Record that local doc `local` of segment `seg` is deleted.
    pub fn mark(&mut self, seg: u64, local: u32) {
        let list = self.by_segment.entry(seg).or_default();
        if list.binary_search(&local).is_err() {
            list.push(local);
            list.sort_unstable();
        }
    }

    /// True when local doc `local` of segment `seg` is deleted.
    pub fn is_deleted(&self, seg: u64, local: u32) -> bool {
        self.by_segment
            .get(&seg)
            .map(|v| v.binary_search(&local).is_ok())
            .unwrap_or(false)
    }

    /// Number of deleted documents recorded.
    pub fn count(&self) -> usize {
        self.by_segment.values().map(|v| v.len()).sum()
    }
}

/// The reader-visible segment set.
#[derive(Debug, Default)]
pub struct SegmentSet {
    pub segments: Vec<Arc<Segment>>,
    /// segment id -> immutable deleted-local bitmap.
    pub bitmaps: HashMap<u64, Arc<crate::engine::bitmap::BitSet>>,
}

impl SegmentSet {
    pub fn snapshot(&self) -> Vec<Arc<Segment>> {
        self.segments.clone()
    }

    /// A cloned read handle: snapshots the reader-visible state together with
    /// the segment bitmaps, so one query sees one consistent view.
    pub fn clone_view(&self) -> SegmentSet {
        SegmentSet {
            segments: self.segments.clone(),
            bitmaps: self.bitmaps.clone(),
        }
    }
}

/// Mutable runtime state guarded by one lock.
#[derive(Debug, Default)]
pub struct Runtime {
    pub next_seq: u64,
    pub next_segment_id: u64,
    /// Legacy per-segment tombstone lists (REQ-02 moves queries off these).
    pub tombstones: Tombstones,
    /// Visible keys in memory writes -> write seq (REQ-01 repurposes this).
    /// The starter leaves this map unused; a candidate may store its in-memory
    /// key index here.
    pub memory_keys: BTreeMap<String, u64>,
    pub buffer: WriteBuffer,
    /// key -> (segment id, local id) of the latest on-disk version.
    pub disk_keys: HashMap<String, (u64, u32)>,
    /// key -> seq of the latest on-disk version.
    pub disk_seq: HashMap<String, u64>,
}

impl Runtime {
    pub fn new() -> Self {
        Runtime::default()
    }
}

/// Flush scheduling parameters shared with a background flusher.
#[derive(Clone, Debug)]
pub struct FlushPolicy {
    pub every: usize,
    pub paused: Arc<AtomicBool>,
    pub done: Arc<AtomicBool>,
}

impl Default for FlushPolicy {
    fn default() -> Self {
        FlushPolicy {
            every: 4,
            paused: Arc::new(AtomicBool::new(false)),
            done: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl FlushPolicy {
    pub fn pause(&self) {
        self.done.store(false, Ordering::SeqCst);
        self.paused.store(true, Ordering::SeqCst);
    }

    pub fn release(&self) {
        self.done.store(true, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
    }

    pub fn can_flush(&self) -> bool {
        !self.paused.load(Ordering::SeqCst)
    }
}

/// Result of a query along with the read counters it produced.
#[derive(Clone, Debug, Default)]
pub struct QueryOutcome {
    pub hits: Vec<Hit>,
    /// Number of per-posting tombstone table lookups the query performed.
    pub tombstone_lookups: u64,
}

/// Query the on-disk segments only (starter behaviour).
pub fn query_disk(
    segments: &[Arc<Segment>],
    tombstones: &Tombstones,
    q: &str,
) -> TernResult<QueryOutcome> {
    let terms = tokenize(q);
    if terms.is_empty() {
        return Err(TernError::EmptyQuery);
    }
    let mut hits: Vec<Hit> = Vec::new();
    let mut lookups = 0u64;
    for seg in segments {
        // A doc matches only when every query token occurs in it (AND).
        let mut best: BTreeMap<u32, u32> = BTreeMap::new();
        let mut matched_counts: BTreeMap<u32, usize> = BTreeMap::new();
        for term in &terms {
            if let Some(postings) = seg.terms.get(term) {
                for (local, tf) in postings {
                    lookups += 1;
                    if tombstones.is_deleted(seg.id, *local) {
                        continue;
                    }
                    *best.entry(*local).or_insert(0) += *tf;
                    *matched_counts.entry(*local).or_insert(0) += 1;
                }
            }
        }
        best.retain(|local, _| matched_counts.get(local).copied().unwrap_or(0) == terms.len());
        for (local, tf_total) in best {
            if let Some(doc) = seg.docs.get(local as usize) {
                let doc_len = tokenize(&doc.body).len() as u32;
                hits.push(Hit {
                    key: doc.key.clone(),
                    score: score_doc(tf_total, doc_len),
                    seq: doc.seq,
                    segment: seg.id,
                });
            }
        }
    }
    let mut hits = dedup_by_key(hits);
    sort_hits(&mut hits);
    Ok(QueryOutcome {
        hits,
        tombstone_lookups: lookups,
    })
}

/// Build a segment from pending writes.
pub fn build_segment(id: u64, pending: Vec<PendingWrite>) -> Segment {
    let docs: Vec<(String, u64, String)> = pending
        .into_iter()
        .map(|p| (p.key, p.seq, p.body))
        .collect();
    Segment::build(id, docs)
}

/// Resolve a key to the on-disk location of its newest version.
pub fn resolve_doc(runtime: &Runtime, key: &str) -> Option<(u64, u32)> {
    runtime.disk_keys.get(key).copied()
}

/// Query the in-memory write buffer (REQ-01 starter shape: this function
/// exists so a candidate can hook the memory layer into `Engine::query`).
/// The starter buffer has no index, so it returns no hits.
pub fn query_mem(
    _buffer: &WriteBuffer,
    _tombstones: &Tombstones,
    q: &str,
) -> TernResult<QueryOutcome> {
    let terms = tokenize(q);
    if terms.is_empty() {
        return Err(TernError::EmptyQuery);
    }
    Ok(QueryOutcome {
        hits: Vec::new(),
        tombstone_lookups: 0,
    })
}

/// A snapshot of the reader-visible state.
pub struct ReadView {
    pub segments: Vec<Arc<Segment>>,
}

/// Take the current read view.
pub fn read_view(set: &RwLock<SegmentSet>) -> ReadView {
    let guard = set.read().unwrap_or_else(|e| e.into_inner());
    ReadView {
        segments: guard.snapshot(),
    }
}

/// The docs vector of a segment, exposed for the core.
pub fn docs_of(seg: &Segment) -> &[SegDoc] {
    &seg.docs
}
