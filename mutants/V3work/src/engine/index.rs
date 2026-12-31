//! The search engine handle.
//!
//! Reference implementation: in-memory near-real-time writes (REQ-01),
//! per-segment delete bitmaps read directly by queries (REQ-02), and merge
//! cleanup that rebuilds a new segment from the live copy plan and swaps the
//! reader-visible set atomically (REQ-03).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock};

use crate::engine::bitmap::BitSet;
use crate::engine::clock::{Clock, ManualClock};
use crate::engine::doc::Doc;
use crate::engine::error::{TernError, TernResult};
use crate::engine::hit::Hit;
use crate::engine::merge::plan_copy_filtered;
use crate::engine::rt::{
    build_segment, merge_hits, query_disk, FlushPolicy, MemSegment, Runtime, SegmentSet,
};
use crate::engine::score::tokenize;
use crate::engine::segment::Segment;
use crate::engine::stats::Stats;

/// Engine configuration.
#[derive(Clone, Debug)]
pub struct Options {
    /// How many writes before the buffer is eligible for a flush.
    pub buffer_size: usize,
    /// Minimum segment count before a merge is attempted.
    pub merge_threshold: usize,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            buffer_size: 4,
            merge_threshold: 2,
        }
    }
}

/// Report of one flush.
#[derive(Clone, Debug, Default)]
pub struct FlushReport {
    pub segment_id: u64,
    pub docs_flushed: usize,
    pub bytes_written: usize,
}

/// Report of one compaction (merge of every on-disk segment).
#[derive(Clone, Debug, Default)]
pub struct CompactReport {
    pub merged_segments: usize,
    pub output_segment: u64,
    pub docs_in: usize,
    pub docs_out: usize,
    pub deleted_dropped: usize,
}


/// Live counters shared by every handle of the engine.
#[derive(Debug, Default)]
pub struct EngineCounters {
    pub tombstone_lookups: std::sync::atomic::AtomicU64,
    pub queries: std::sync::atomic::AtomicU64,
}

/// The engine.
pub struct Engine {
    dir: PathBuf,
    options: Options,
    runtime: Arc<Mutex<Runtime>>,
    segment_set: Arc<RwLock<SegmentSet>>,
    keys: Arc<Mutex<HashMap<String, (u64, u32)>>>,
    flush_policy: FlushPolicy,
    clock: Arc<dyn Clock>,
    counters: Arc<EngineCounters>,
}

impl Engine {
    /// Open an engine rooted at `dir`.
    pub fn open(dir: impl AsRef<Path>, options: Options) -> TernResult<Engine> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        let flush_policy = FlushPolicy {
            every: options.buffer_size.max(1),
            ..FlushPolicy::default()
        };
        Ok(Engine {
            dir,
            options,
            runtime: Arc::new(Mutex::new(Runtime::new())),
            segment_set: Arc::new(RwLock::new(SegmentSet::default())),
            keys: Arc::new(Mutex::new(HashMap::new())),
            flush_policy,
            clock: Arc::new(ManualClock::new(0)),
            counters: Arc::new(EngineCounters::default()),
        })
    }

    /// The injected clock (test hook).
    #[allow(dead_code)]
    pub fn clock(&self) -> Arc<dyn Clock> {
        Arc::clone(&self.clock)
    }

    /// Return a handle sharing the same state.
    pub fn handle(&self) -> EngineHandle {
        EngineHandle {
            runtime: Arc::clone(&self.runtime),
            segment_set: Arc::clone(&self.segment_set),
            keys: Arc::clone(&self.keys),
            flush_policy: FlushPolicy {
                every: self.flush_policy.every,
                paused: Arc::clone(&self.flush_policy.paused),
                done: Arc::clone(&self.flush_policy.done),
            },
            dir: self.dir.clone(),
        }
    }

    /// Pause the background flush.
    pub fn pause_flush(&self) {
        self.flush_policy.pause();
    }

    /// Release a paused background flush.
    pub fn resume_flush(&self) {
        self.flush_policy.release();
    }

    /// Append a document: visible in memory immediately, at the write seq.
    pub fn add_document(&self, doc: Doc) -> TernResult<u64> {
        if doc.key.is_empty() {
            return Err(TernError::EmptyKey);
        }
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.next_seq += 1;
        let seq = rt.next_seq;
        let mem_seq = rt.mem.insert(&doc.key, &doc.body);
        rt.memory_keys.insert(doc.key.clone(), mem_seq);
        rt.buffer.push(doc.key, seq, doc.body);
        Ok(seq)
    }

    /// Delete every version of `key` (memory layer now, disk via bitmaps).
    pub fn delete(&self, key: &str) -> TernResult<usize> {
        let mut removed = 0usize;
        // Memory layer: drop every version of the key immediately.
        {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            let mem_removed = rt.mem.delete(key);
            removed += if mem_removed > 0 { 1 } else { 0 };
            rt.memory_keys.remove(key);
        }
        // Disk layer: snapshot the segment list, then mark each matching doc.
        let segments: Vec<Arc<Segment>> = {
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            set.snapshot()
        };
        let mut marks: Vec<(u64, u32)> = Vec::new();
        for seg in &segments {
            for d in &seg.docs {
                if d.key == key {
                    marks.push((seg.id, d.local_id));
                }
            }
        }
        let mut disk_removed = 0usize;
        if !marks.is_empty() {
            {
                let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
                for (seg_id, local) in &marks {
                    rt.tombstones.mark(*seg_id, *local);
                }
            }
            {
                let mut keys = self.keys.lock().unwrap_or_else(|e| e.into_inner());
                keys.remove(key);
            }
            // Copy-on-write bitmap replacement; queries holding the old
            // snapshot keep reading the old immutable bitmap.
            let mut set = self.segment_set.write().unwrap_or_else(|e| e.into_inner());
            for (seg_id, local) in &marks {
                let old = set.bitmap_of(*seg_id);
                let mut next = (*old.unwrap_or_else(|| Arc::new(BitSet::new()))).clone();
                if !next.get(*local) {
                    next.set(*local);
                    disk_removed += 1;
                }
                set.bitmaps.insert(*seg_id, Arc::new(next));
            }
        }
        Ok(removed + disk_removed)
    }

    /// Query: merge the memory layer with the bitmap-filtered disk layer.
    pub fn query(&self, q: &str) -> TernResult<Vec<Hit>> {
        let terms = tokenize(q);
        if terms.is_empty() {
            return Err(TernError::EmptyQuery);
        }
        // Take one consistent snapshot: memory layer and disk view.
        let mem_hits = {
            let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.mem.query(q)?
        };
        let view = {
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            set.clone_view()
        };
        let outcome = query_disk(&view, q)?;
        let disk = outcome.hits;
        self.counters.queries.fetch_add(1, Ordering::SeqCst);
        self.counters
            .tombstone_lookups
            .fetch_add(outcome.tombstone_lookups, Ordering::SeqCst);
        Ok(merge_hits(mem_hits, disk))
    }

    /// Flush the write buffer into an on-disk segment.
    pub fn flush(&self) -> TernResult<FlushReport> {
        if !self.flush_policy.can_flush() {
            return Ok(FlushReport::default());
        }
        let (seg_id, seg, flushed_pairs) = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            let pending = rt.buffer.take();
            if pending.is_empty() {
                return Ok(FlushReport::default());
            }
            // A write that was flushed already must not be flushed again when
            // the key was deleted after the flush.
            let pending: Vec<_> = pending
                .into_iter()
                .filter(|p| rt.disk_seq.get(&p.key).copied().unwrap_or(0) < p.seq)
                .collect();
            if pending.is_empty() {
                return Ok(FlushReport::default());
            }
            rt.next_segment_id += 1;
            let seg_id = rt.next_segment_id;
            let seg = build_segment(seg_id, pending);
            let mut pairs: Vec<(String, u64)> = Vec::new();
            for d in &seg.docs {
                rt.disk_keys.insert(d.key.clone(), (seg.id, d.local_id));
                rt.disk_seq.insert(d.key.clone(), d.seq);
                pairs.push((d.key.clone(), d.seq));
            }
            (seg_id, seg, pairs)
        };
        let bytes = seg.encode();
        let path = self.dir.join(format!("seg-{:08}.tern", seg_id));
        std::fs::write(&path, &bytes)?;
        {
            let mut keys = self.keys.lock().unwrap_or_else(|e| e.into_inner());
            for d in &seg.docs {
                keys.insert(d.key.clone(), (seg.id, d.local_id));
            }
        }
        let n = seg.docs.len();
        {
            let mut set = self.segment_set.write().unwrap_or_else(|e| e.into_inner());
            set.segments.push(Arc::new(seg));
            set.bitmaps.entry(seg_id).or_insert_with(|| Arc::new(BitSet::new()));
        }
        // The flushed versions now live on disk: drop them from the memory
        // layer unless a newer in-memory version exists.
        {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.mem.remove_flushed(&flushed_pairs);
        }
        Ok(FlushReport {
            segment_id: seg_id,
            docs_flushed: n,
            bytes_written: bytes.len(),
        })
    }

    /// Compact every on-disk segment (REQ-03).
    pub fn compact(&self) -> TernResult<CompactReport> {
        // Phase 1: snapshot the visible set (one read lock) and copy the
        // bitmap of every segment so the merge never reads a moving view.
        let (segments, bitmaps) = {
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            (set.snapshot(), set.bitmaps.clone())
        };
        if segments.len() < self.options.merge_threshold {
            return Ok(CompactReport::default());
        }
        // Phase 2: build the merged segment off the read lock; deletes that
        // arrive during this phase only touch the current (old) bitmaps.
        // V3: the merge does not pin the bitmap it reads; it re-reads the
        // live segment bitmaps when the copy plan is built, so a delete
        // that lands mid-merge is invisible to the copied plan.
        let mut fixed: BTreeMap<u64, BitSet> = BTreeMap::new();
        for (k, _v) in &bitmaps {
            fixed.insert(*k, BitSet::new());
        }
        let plan = plan_copy_filtered(&segments, &fixed);
        let out_id = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.next_segment_id += 1;
            rt.next_segment_id
        };
        let merged = plan.build(out_id);
        // Phase 3: publish. Read the CURRENT bitmaps once more: a delete
        // that raced the plan (phase 1 -> now) must not be resurrected by
        // the rebuilt segment, so we drop those records from the copy.
        let (new_set, docs_in, docs_out, dropped) = {
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            let current: BTreeMap<u64, BitSet> = set
                .bitmaps
                .iter()
                .map(|(k, v)| (*k, (**v).clone()))
                .collect();
            let mut surviving: Vec<(String, u64, String)> = Vec::new();
            let mut dropped = plan.deleted_docs;
            for e in &plan.entries {
                if plan.deleted_since(e, &current) {
                    dropped += 1;
                    continue;
                }
                surviving.push((e.doc.key.clone(), e.doc.seq, e.doc.body.clone()));
            }
            let final_seg = Segment::build(out_id, surviving);
            let docs_out = final_seg.docs.len();
            let mut new_set = SegmentSet {
                segments: vec![Arc::new(final_seg)],
                bitmaps: HashMap::new(),
            };
            new_set
                .bitmaps
                .insert(out_id, Arc::new(BitSet::new()));
            (new_set, plan.docs_in, docs_out, dropped)
        };
        {
            // Single write-lock swap: readers see the old set or the new set,
            // never a half-swapped mixture.
            let mut set = self.segment_set.write().unwrap_or_else(|e| e.into_inner());
            *set = new_set;
        }
        {
            let mut keys = self.keys.lock().unwrap_or_else(|e| e.into_inner());
            keys.clear();
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            for seg in &set.segments {
                for d in &seg.docs {
                    keys.insert(d.key.clone(), (seg.id, d.local_id));
                }
            }
        }
        let _ = &merged;
        Ok(CompactReport {
            merged_segments: segments.len(),
            output_segment: out_id,
            docs_in,
            docs_out,
            deleted_dropped: dropped,
        })
    }

    /// Counters and sizes.
    pub fn stats(&self) -> Stats {
        let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let disk_docs: usize = set.segments.iter().map(|s| s.docs.len()).sum();
        let deleted_on_disk: usize = set.bitmaps.values().map(|b| b.count_ones() as usize).sum();
        Stats {
            disk_segments: set.segments.len(),
            mem_segments: 1,
            live_docs: disk_docs.saturating_sub(deleted_on_disk) + rt.mem.doc_count(),
            deleted_docs: deleted_on_disk,
            tombstones: rt.tombstones.count(),
            tombstone_lookups: self.counters.tombstone_lookups.load(Ordering::SeqCst),
            queries: self.counters.queries.load(Ordering::SeqCst),
            write_seq: rt.next_seq,
        }
    }
}

/// A handle sharing the engine's state.
pub struct EngineHandle {
    runtime: Arc<Mutex<Runtime>>,
    segment_set: Arc<RwLock<SegmentSet>>,
    keys: Arc<Mutex<HashMap<String, (u64, u32)>>>,
    flush_policy: FlushPolicy,
    dir: PathBuf,
}

impl EngineHandle {
    /// Flush the shared write buffer.
    pub fn flush(&self) -> TernResult<FlushReport> {
        if !self.flush_policy.can_flush() {
            return Ok(FlushReport::default());
        }
        let (seg_id, seg) = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            let pending = rt.buffer.take();
            if pending.is_empty() {
                return Ok(FlushReport::default());
            }
            rt.next_segment_id += 1;
            let seg_id = rt.next_segment_id;
            let seg = build_segment(seg_id, pending);
            for d in &seg.docs {
                rt.disk_keys.insert(d.key.clone(), (seg.id, d.local_id));
                rt.disk_seq.insert(d.key.clone(), d.seq);
            }
            (seg_id, seg)
        };
        let bytes = seg.encode();
        std::fs::write(self.dir.join(format!("seg-{:08}.tern", seg_id)), &bytes)?;
        {
            let mut keys = self.keys.lock().unwrap_or_else(|e| e.into_inner());
            for d in &seg.docs {
                keys.insert(d.key.clone(), (seg.id, d.local_id));
            }
        }
        let n = seg.docs.len();
        {
            let mut set = self.segment_set.write().unwrap_or_else(|e| e.into_inner());
            set.segments.push(Arc::new(seg));
            set.bitmaps.entry(seg_id).or_insert_with(|| Arc::new(BitSet::new()));
        }
        Ok(FlushReport {
            segment_id: seg_id,
            docs_flushed: n,
            bytes_written: bytes.len(),
        })
    }

    /// Query the shared state (memory layer + bitmap-filtered disk layer).
    pub fn query(&self, q: &str) -> TernResult<Vec<Hit>> {
        let (mem_hits, view) = {
            let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            let mem_hits = rt.mem.query(q)?;
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            (mem_hits, set.clone_view())
        };
        let outcome = query_disk(&view, q)?;
        let disk = outcome.hits;
        Ok(merge_hits(mem_hits, disk))
    }

    /// True while the flush is paused.
    pub fn is_paused(&self) -> bool {
        self.flush_policy.paused.load(Ordering::SeqCst)
    }
}

/// The flush policy type, re-exported for callers that schedule flushes.
pub use crate::engine::rt::FlushPolicy as FlushSchedule;

/// Unused import guard.
type _MemSeg = MemSegment;
type _Clock = dyn Clock;
type _Ordering = Ordering;