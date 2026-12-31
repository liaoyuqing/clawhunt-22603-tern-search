//! Runtime layer: the write buffer, the background flush and the query path.
//!
//! REQ-01: writes are indexed in memory immediately and queries merge the
//! memory and disk layers. REQ-02: the disk layer filters deleted postings
//! with immutable per-segment bitmaps rather than the tombstone table.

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
    /// term -> sorted list of (seq, tf) for memory postings.
    pub postings: BTreeMap<String, Vec<(u64, u32)>>,
    /// seq -> (key, token count) for memory documents.
    pub docs: BTreeMap<u64, (String, u32)>,
}

impl WriteBuffer {
    pub fn push(&mut self, key: String, seq: u64, body: String) {
        let tokens = tokenize(&body);
        for term in &tokens {
            let postings = self.postings.entry(term.clone()).or_default();
            match postings.last_mut() {
                Some(last) if last.0 == seq => last.1 += 1,
                _ => postings.push((seq, 1)),
            }
        }
        self.docs.insert(seq, (key.clone(), tokens.len() as u32));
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
        self.postings.clear();
        self.docs.clear();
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
}

/// Mutable runtime state guarded by one lock.
#[derive(Debug, Default)]
pub struct Runtime {
    pub next_seq: u64,
    pub next_segment_id: u64,
    /// Legacy per-segment tombstone lists (REQ-02 moves queries off these).
    pub tombstones: Tombstones,
    /// Visible keys in memory writes -> latest write seq.
    pub memory_keys: BTreeMap<String, u64>,
    pub buffer: WriteBuffer,
    /// key -> (segment id, local id) of the newest on-disk version.
    pub disk_keys: HashMap<String, (u64, u32)>,
    /// All on-disk versions by key, oldest to newest.
    pub disk_versions: HashMap<String, Vec<(u64, u32)>>,
    /// key -> seq of the newest on-disk version.
    pub disk_seq: HashMap<String, u64>,
}

impl Runtime {
    pub fn new() -> Self {
        Runtime::default()
    }

    /// Record a memory write and make it the newest visible version of its key.
    pub fn push_memory(&mut self, key: String, seq: u64, body: String) {
        self.buffer.push(key.clone(), seq, body);
        self.memory_keys.insert(key, seq);
    }

    /// Remove every memory version of `key` from the memory index.
    pub fn delete_memory(&mut self, key: &str) -> usize {
        let mut removed = 0usize;
        let mut dead_seqs: Vec<u64> = Vec::new();
        self.buffer.pending.retain(|p| {
            if p.key == key {
                dead_seqs.push(p.seq);
                removed += 1;
                self.buffer.dirty_bytes = self.buffer.dirty_bytes.saturating_sub(p.body.len());
                false
            } else {
                true
            }
        });
        for seq in &dead_seqs {
            self.buffer.docs.remove(seq);
            for postings in self.buffer.postings.values_mut() {
                postings.retain(|p| p.0 != *seq);
            }
        }
        self.buffer.postings.retain(|_, p| !p.is_empty());
        self.memory_keys.remove(key);
        removed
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

/// Query the in-memory write buffer. Deleted keys are absent from the index.
pub fn query_mem(buffer: &WriteBuffer, q: &str) -> TernResult<QueryOutcome> {
    let terms = tokenize(q);
    if terms.is_empty() {
        return Err(TernError::EmptyQuery);
    }
    let mut best: BTreeMap<u64, u32> = BTreeMap::new();
    let mut matched_counts: BTreeMap<u64, usize> = BTreeMap::new();
    for term in &terms {
        if let Some(postings) = buffer.postings.get(term) {
            for (seq, tf) in postings {
                if buffer.docs.contains_key(seq) {
                    *best.entry(*seq).or_insert(0) += *tf;
                    *matched_counts.entry(*seq).or_insert(0) += 1;
                }
            }
        }
    }
    let mut hits: Vec<Hit> = Vec::new();
    for (seq, tf_total) in best {
        if matched_counts.get(&seq).copied().unwrap_or(0) != terms.len() {
            continue;
        }
        if let Some((key, doc_len)) = buffer.docs.get(&seq) {
            hits.push(Hit {
                key: key.clone(),
                score: score_doc(tf_total, *doc_len),
                seq,
                segment: 0,
            });
        }
    }
    sort_hits(&mut hits);
    Ok(QueryOutcome {
        hits,
        tombstone_lookups: 0,
    })
}

/// Query the on-disk segments only, filtering with the delete bitmaps.
pub fn query_disk(
    segments: &[Arc<Segment>],
    bitmaps: &HashMap<u64, Arc<BitSet>>,
    q: &str,
) -> TernResult<QueryOutcome> {
    let terms = tokenize(q);
    if terms.is_empty() {
        return Err(TernError::EmptyQuery);
    }
    let mut hits: Vec<Hit> = Vec::new();
    for seg in segments {
        let bitmap = bitmaps.get(&seg.id);
        let deleted = |local: u32| bitmap.map(|b| b.get(local)).unwrap_or(false);
        let mut best: BTreeMap<u32, u32> = BTreeMap::new();
        let mut matched_counts: BTreeMap<u32, usize> = BTreeMap::new();
        for term in &terms {
            if let Some(postings) = seg.terms.get(term) {
                for (local, tf) in postings {
                    if deleted(*local) {
                        continue;
                    }
                    *best.entry(*local).or_insert(0) += *tf;
                    *matched_counts.entry(*local).or_insert(0) += 1;
                }
            }
        }
        best.retain(|local, _| {
            matched_counts.get(local).copied().unwrap_or(0) == terms.len()
        });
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

/// Query a consistent snapshot of the disk layer and the memory buffer,
/// returning one hit per key (the newest seq wins).
pub fn query_all(
    set: &SegmentSet,
    runtime: &Runtime,
    q: &str,
) -> TernResult<QueryOutcome> {
    let disk = query_disk(&set.segments, &set.bitmaps, q)?;
    let mem = query_mem(&runtime.buffer, q)?;
    let mut hits = disk.hits;
    hits.extend(mem.hits);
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
