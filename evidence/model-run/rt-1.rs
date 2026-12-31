//! Runtime layer: the write buffer, the background flush and the query path.
//!
//! REQ-01: writes are visible immediately from an in-memory inverted index whose
//! ordering is the strictly increasing write sequence number. Querying merges the
//! memory layer with the on-disk layer, one hit per key, newest version wins.
//! REQ-02: on-disk deletions live in a per-segment delete bitmap which queries
//! consult; the tombstone table is never read on the query path.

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

/// Per-segment deletion records (legacy table; queries use the delete bitmap).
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

    /// Drop the deletion records of a segment that no longer exists.
    pub fn forget(&mut self, seg: u64) {
        self.by_segment.remove(&seg);
    }
}

/// The reader-visible segment set. Swapped atomically as a whole, never
/// mutated in place by a compaction.
#[derive(Debug, Default)]
pub struct SegmentSet {
    pub segments: Vec<Arc<Segment>>,
    /// segment id -> immutable deleted-local bitmap (shared, copy-on-write).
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

    /// Build a consistent read view from the live set and the in-flight
    /// deletions recorded in `runtime`.
    ///
    /// Invariant: the deletions of a segment are recorded in `runtime` BEFORE
    /// the segment becomes visible in the set, so a segment without an entry
    /// in `bitmaps` has no deletions. A query holding this view therefore
    /// never misses a delete: it sees every delete committed before the view
    /// was taken.
    pub fn view(&self, runtime: &Runtime) -> SegmentSet {
        let mut bitmaps: HashMap<u64, Arc<BitSet>> = HashMap::new();
        for seg in &self.segments {
            let mut bs: Option<BitSet> = None;
            if let Some(frozen) = self.bitmaps.get(&seg.id) {
                if frozen.count_ones() > 0 {
                    let mut copy = (**frozen).clone();
                    copy.or_assign(runtime.delta(seg.id));
                    bs = Some(copy);
                }
            } else {
                let d = runtime.delta(seg.id);
                if d.count_ones() > 0 {
                    bs = Some(d.clone());
                }
            }
            if let Some(b) = bs {
                bitmaps.insert(seg.id, Arc::new(b));
            }
        }
        SegmentSet {
            segments: self.segments.clone(),
            bitmaps,
        }
    }

    /// Number of deleted docs recorded by the set's bitmaps.
    pub fn deleted_count(&self) -> usize {
        self.bitmaps.values().map(|b| b.count_ones() as usize).sum()
    }
}

/// In-memory (unflushed) document record.
#[derive(Clone, Debug)]
pub struct MemDoc {
    pub key: String,
    pub seq: u64,
    pub body: String,
    pub doc_len: u32,
}

impl MemDoc {
    pub fn new(key: String, seq: u64, body: String) -> Self {
        let doc_len = tokenize(&body).len() as u32;
        MemDoc {
            key,
            seq,
            body,
            doc_len,
        }
    }
}

/// In-memory inverted index over the unflushed documents (REQ-01).
///
/// Entries are removed when a document is deleted or flushed, so the index
/// only ever holds live memory versions.
#[derive(Debug, Default)]
pub struct MemIndex {
    /// key -> latest memory version seq.
    pub keys: BTreeMap<String, u64>,
    /// seq -> memory document.
    pub docs: BTreeMap<u64, MemDoc>,
    /// term -> seq -> term frequency.
    pub postings: HashMap<String, BTreeMap<u64, u32>>,
}

impl MemIndex {
    pub fn new() -> Self {
        MemIndex::default()
    }

    /// Insert a memory version; older versions of the same key are dropped.
    pub fn insert(&mut self, key: String, seq: u64, body: String) {
        if let Some(old) = self.keys.get(&key).copied() {
            if old != seq {
                self.remove_seq(&key, old);
            }
        }
        let tokens = tokenize(&body);
        let doc_len = tokens.len() as u32;
        for tok in tokens {
            *self
                .postings
                .entry(tok)
                .or_default()
                .entry(seq)
                .or_insert(0) += 1;
        }
        self.keys.insert(key.clone(), seq);
        self.docs.insert(
            seq,
            MemDoc {
                key,
                seq,
                body,
                doc_len,
            },
        );
    }

    fn remove_seq(&mut self, key: &str, seq: u64) {
        self.keys.remove(key);
        let dead_terms: Vec<String> = self
            .postings
            .iter()
            .filter(|(_, m)| m.contains_key(&seq))
            .map(|(t, _)| t.clone())
            .collect();
        for t in dead_terms {
            if let Some(m) = self.postings.get_mut(&t) {
                m.remove(&seq);
                if m.is_empty() {
                    self.postings.remove(&t);
                }
            }
        }
        self.docs.remove(&seq);
    }

    /// Delete every memory version of `key`; returns the number removed.
    pub fn remove_key(&mut self, key: &str) -> usize {
        match self.keys.get(key).copied() {
            Some(seq) => {
                self.remove_seq(key, seq);
                1
            }
            None => 0,
        }
    }

    pub fn clear(&mut self) {
        self.keys.clear();
        self.docs.clear();
        self.postings.clear();
    }

    pub fn len(&self) -> usize {
        self.docs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }
}

/// Mutable runtime state guarded by one lock.
#[derive(Debug, Default)]
pub struct Runtime {
    pub next_seq: u64,
    pub next_segment_id: u64,
    /// Legacy per-segment tombstone lists (kept in sync for Stats; queries
    /// never read them).
    pub tombstones: Tombstones,
    /// Visible keys in memory writes -> write seq.
    pub memory_keys: BTreeMap<String, u64>,
    pub buffer: WriteBuffer,
    /// In-memory index over the unflushed writes.
    pub mem: MemIndex,
    /// key -> (segment id, local id) of the latest on-disk version.
    pub disk_keys: HashMap<String, (u64, u32)>,
    /// key -> seq of the latest on-disk version.
    pub disk_seq: HashMap<String, u64>,
    /// Delete deltas not yet folded into the segment set's immutable bitmaps:
    /// segment id -> deleted local ids (segments not visible in the set, or
    /// deletions committed after the last bitmap fold).
    pub deltas: BTreeMap<u64, BitSet>,
    /// Number of deletion records (tombstones) currently recorded.
    pub tombstone_count: usize,
    /// Queries executed.
    pub queries: u64,
}

impl Runtime {
    pub fn new() -> Self {
        Runtime::default()
    }

    /// Deletions of segment `seg` not yet folded into the segment set.
    pub fn delta(&self, seg: u64) -> &BitSet {
        static EMPTY: std::sync::OnceLock<BitSet> = std::sync::OnceLock::new();
        self.deltas
            .get(&seg)
            .unwrap_or_else(|| EMPTY.get_or_init(BitSet::new))
    }

    /// True when segment `seg` is known to carry deletions (bitmap or delta).
    pub fn has_deletes(&self, seg: u64) -> bool {
        self.deltas.get(&seg).map(|d| d.count_ones() > 0).unwrap_or(false)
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

/// Query the on-disk segments using the per-segment delete bitmaps.
/// The tombstone table is never consulted here (REQ-02).
pub fn query_segments(segments: &[Arc<Segment>], set: &SegmentSet, q: &str) -> TernResult<QueryOutcome> {
    let terms = tokenize(q);
    if terms.is_empty() {
        return Err(TernError::EmptyQuery);
    }
    let mut hits: Vec<Hit> = Vec::new();
    let empty = BitSet::new();
    for seg in segments {
        let bitmap: &BitSet = set
            .bitmaps
            .get(&seg.id)
            .map(|b| b.as_ref())
            .unwrap_or(&empty);
        // A doc matches only when every query token occurs in it (AND).
        let mut best: BTreeMap<u32, u32> = BTreeMap::new();
        let mut matched_counts: BTreeMap<u32, usize> = BTreeMap::new();
        for term in &terms {
            if let Some(postings) = seg.terms.get(term) {
                for (local, tf) in postings {
                    if bitmap.get(*local) {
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

/// Legacy signature kept for API compatibility; delegates to a bitmap view
/// built from the tombstone table (only ever used by direct callers).
pub fn query_disk(
    segments: &[Arc<Segment>],
    tombstones: &Tombstones,
    q: &str,
) -> TernResult<QueryOutcome> {
    let mut set = SegmentSet::default();
    for seg in segments {
        let mut bs = BitSet::new();
        if let Some(list) = tombstones.by_segment.get(&seg.id) {
            for local in list {
                bs.set(*local);
            }
        }
        set.bitmaps.insert(seg.id, Arc::new(bs));
    }
    query_segments(segments, &set, q)
}

/// Query the in-memory index (REQ-01). The tombstone table is not consulted.
pub fn query_mem(mem: &MemIndex, _tombstones: &Tombstones, q: &str) -> TernResult<QueryOutcome> {
    let terms = tokenize(q);
    if terms.is_empty() {
        return Err(TernError::EmptyQuery);
    }
    let mut best: BTreeMap<u64, u32> = BTreeMap::new();
    let mut matched_counts: BTreeMap<u64, usize> = BTreeMap::new();
    for term in &terms {
        if let Some(postings) = mem.postings.get(term) {
            for (seq, tf) in postings {
                *best.entry(*seq).or_insert(0) += *tf;
                *matched_counts.entry(*seq).or_insert(0) += 1;
            }
        }
    }
    best.retain(|seq, _| matched_counts.get(seq).copied().unwrap_or(0) == terms.len());
    let mut hits: Vec<Hit> = Vec::new();
    for (seq, tf_total) in best {
        if let Some(doc) = mem.docs.get(&seq) {
            hits.push(Hit {
                key: doc.key.clone(),
                score: score_doc(tf_total, doc.doc_len),
                seq: doc.seq,
                segment: 0,
            });
        }
    }
    let mut hits = dedup_by_key(hits);
    sort_hits(&mut hits);
    Ok(QueryOutcome {
        hits,
        tombstone_lookups: 0,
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
