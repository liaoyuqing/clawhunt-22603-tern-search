//! Runtime layer: in-memory near-real-time index (REQ-01) and bitmap-filtered
//! disk queries (REQ-02).
//!
//! Reference implementation for the Tern feature task.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use crate::engine::bitmap::BitSet;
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

/// Per-segment deletion records (legacy table, kept for the archived shape).
#[derive(Debug, Default)]
pub struct Tombstones {
    pub by_segment: BTreeMap<u64, Vec<u32>>,
}

impl Tombstones {
    pub fn mark(&mut self, seg: u64, local: u32) {
        let list = self.by_segment.entry(seg).or_default();
        if list.binary_search(&local).is_err() {
            list.push(local);
            list.sort_unstable();
        }
    }

    pub fn is_deleted(&self, seg: u64, local: u32) -> bool {
        self.by_segment
            .get(&seg)
            .map(|v| v.binary_search(&local).is_ok())
            .unwrap_or(false)
    }

    pub fn count(&self) -> usize {
        self.by_segment.values().map(|v| v.len()).sum()
    }
}

/// One in-memory segment: docs keyed by `(key, seq)` plus a token index.
#[derive(Debug, Default)]
pub struct MemSegment {
    pub next_seq: u64,
    /// In-memory documents: (key, seq) -> body.
    pub docs: HashMap<(String, u64), String>,
    /// token -> set of (key, seq) pairs containing the token.
    pub terms: HashMap<String, Vec<(String, u64)>>,
}

impl MemSegment {
    /// Insert a document version, returning the write sequence it got.
    pub fn insert(&mut self, key: &str, body: &str) -> u64 {
        self.next_seq += 1;
        let seq = self.next_seq;
        let tokens = tokenize(body);
        for tok in &tokens {
            let list = self.terms.entry(tok.clone()).or_default();
            list.push((key.to_string(), seq));
        }
        self.docs.insert((key.to_string(), seq), body.to_string());
        seq
    }

    /// True when the memory layer holds at least one version of the key.
    pub fn has_key(&self, key: &str) -> bool {
        self.docs.keys().any(|(k, _)| k == key)
    }

    /// Remove a key from the in-memory layer (all its versions); returns the
    /// number of document versions removed.
    pub fn delete(&mut self, key: &str) -> usize {
        for list in self.terms.values_mut() {
            list.retain(|(k, _)| k != key);
        }
        let before = self.docs.len();
        self.docs.retain(|(k, _), _| k != key);
        before - self.docs.len()
    }

    /// Search the in-memory layer.
    pub fn query(&self, q: &str) -> TernResult<Vec<Hit>> {
        let terms = tokenize(q);
        if terms.is_empty() {
            return Err(TernError::EmptyQuery);
        }
        let mut best: BTreeMap<(String, u64), u32> = BTreeMap::new();
        let mut matched: HashMap<(String, u64), usize> = HashMap::new();
        for term in &terms {
            let mut seen: std::collections::HashSet<(String, u64)> = std::collections::HashSet::new();
            if let Some(list) = self.terms.get(term) {
                for pair in list {
                    *best.entry(pair.clone()).or_insert(0) += 1;
                    if seen.insert(pair.clone()) {
                        *matched.entry(pair.clone()).or_insert(0) += 1;
                    }
                }
            }
        }
        let mut hits = Vec::new();
        for ((key, seq), tf_total) in best {
            if matched.get(&(key.clone(), seq)).copied().unwrap_or(0) != terms.len() {
                continue;
            }
            if let Some(body) = self.docs.get(&(key.clone(), seq)) {
                let doc_len = tokenize(body).len() as u32;
                hits.push(Hit {
                    key,
                    score: score_doc(tf_total, doc_len),
                    seq,
                    segment: 0,
                });
            }
        }
        Ok(hits)
    }

    pub fn doc_count(&self) -> usize {
        self.docs.len()
    }

    /// Remove versions that were flushed to disk (same key and seq), unless
    /// a newer version of the key exists in memory.
    pub fn remove_flushed(&mut self, flushed: &[(String, u64)]) {
        for (key, seq) in flushed {
            let newer = self.docs.keys().any(|(k, s)| k == key && *s > *seq);
            if newer {
                continue;
            }
            self.docs.remove(&(key.clone(), *seq));
            for list in self.terms.values_mut() {
                list.retain(|(k, s)| !(k == key && *s == *seq));
            }
        }
    }

    /// Drain the layer into pending writes.
    pub fn drain(&mut self) -> Vec<PendingWrite> {
        let mut out: Vec<PendingWrite> = self
            .docs
            .iter()
            .map(|((k, s), b)| PendingWrite {
                key: k.clone(),
                seq: *s,
                body: b.clone(),
            })
            .collect();
        out.sort_by_key(|p| p.seq);
        *self = MemSegment::default();
        out
    }
}

/// The in-memory key -> seq map (repurposed from the starter's `memory_keys`).
pub type MemoryKeys = HashMap<String, u64>;

/// The reader-visible segment set plus the bitmap view.
#[derive(Debug, Default)]
pub struct SegmentSet {
    pub segments: Vec<Arc<Segment>>,
    /// segment id -> immutable deleted-local bitmap (REQ-02).
    pub bitmaps: HashMap<u64, Arc<BitSet>>,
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

    pub fn bitmap_of(&self, seg_id: u64) -> Option<Arc<BitSet>> {
        self.bitmaps.get(&seg_id).cloned()
    }
}

/// Mutable runtime state guarded by one lock.
#[derive(Debug, Default)]
pub struct Runtime {
    pub next_seq: u64,
    pub next_segment_id: u64,
    /// Legacy per-segment tombstone lists, refreshed on every delete so the
    /// archived-state shape and older readers keep working.
    pub tombstones: Tombstones,
    /// Key -> write seq of the newest in-memory write.
    pub memory_keys: MemoryKeys,
    /// Visible keys in the memory layer -> write seq.
    pub mem: MemSegment,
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
    /// REQ-02: disk queries read the bitmap directly, so this stays 0.
    pub tombstone_lookups: u64,
}

/// Query the on-disk segments using their delete bitmaps (REQ-02).
///
/// The tombstones table is never consulted: every posting lookup goes through
/// the immutable bitmap attached to the segment in the reader's snapshot, so
/// a deleted doc costs one bit test instead of a hash/binary lookup.
pub fn query_disk(
    view: &SegmentSet,
    q: &str,
) -> TernResult<QueryOutcome> {
    let terms = tokenize(q);
    if terms.is_empty() {
        return Err(TernError::EmptyQuery);
    }
    let mut hits: Vec<Hit> = Vec::new();
    for seg in &view.segments {
        let bitmap = view.bitmap_of(seg.id);
        // A doc matches only when every query token occurs in it (AND).
        let mut best: BTreeMap<u32, u32> = BTreeMap::new();
        let mut matched_counts: BTreeMap<u32, usize> = BTreeMap::new();
        for term in &terms {
            if let Some(postings) = seg.terms.get(term) {
                for (local, tf) in postings {
                    let deleted = bitmap
                        .as_ref()
                        .map(|b| b.get(*local))
                        .unwrap_or(false);
                    if deleted {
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
        tombstone_lookups: 0,
    })
}

/// Merge the memory-layer hits with the disk hits and dedup by key.
pub fn merge_hits(mut mem: Vec<Hit>, disk: Vec<Hit>) -> Vec<Hit> {
    mem.extend(disk);
    let mut hits = dedup_by_key(mem);
    sort_hits(&mut hits);
    hits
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
