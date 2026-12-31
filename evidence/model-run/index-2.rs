//! The search engine handle.
//!
//! Writes are indexed in memory immediately; queries merge the in-memory
//! layer with the disk segments. Delete filtering uses immutable bitmaps.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, RwLock};

use crate::engine::bitmap::BitSet;
use crate::engine::clock::{Clock, ManualClock};
use crate::engine::doc::Doc;
use crate::engine::error::{TernError, TernResult};
use crate::engine::hit::Hit;
use crate::engine::merge::{merge_segments, MergeReport};
use crate::engine::segment::Segment;
use crate::engine::rt::{
    build_segment, query_all, FlushPolicy, Runtime, SegmentSet, WriteBuffer,
};
use crate::engine::score::tokenize;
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

impl From<MergeReport> for CompactReport {
    fn from(r: MergeReport) -> Self {
        CompactReport {
            merged_segments: r.input_segments,
            output_segment: r.output_segment,
            docs_in: r.docs_in,
            docs_out: r.docs_out,
            deleted_dropped: r.deleted_docs,
        }
    }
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
    tombstone_lookups: Arc<AtomicU64>,
}

impl Engine {
    /// Open an engine rooted at `dir`. The directory is created when missing.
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
            tombstone_lookups: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Return a handle sharing the same state; handy for a background flush
    /// thread or a concurrent reader.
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

    /// The injected clock (test hook); starts at zero until advanced.
    #[allow(dead_code)]
    pub fn clock(&self) -> Arc<dyn Clock> {
        Arc::clone(&self.clock)
    }

    /// Pause the background flush (the archived-state test uses this to
    /// freeze the write buffer before closing the engine).
    pub fn pause_flush(&self) {
        self.flush_policy.pause();
    }

    /// Release a paused background flush.
    pub fn resume_flush(&self) {
        self.flush_policy.release();
    }

    /// Append a document. The returned write sequence number is strictly
    /// increasing across the lifetime of the engine.
    pub fn add_document(&self, doc: Doc) -> TernResult<u64> {
        if doc.key.is_empty() {
            return Err(TernError::EmptyKey);
        }
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.next_seq += 1;
        let seq = rt.next_seq;
        rt.push_memory(doc.key, seq, doc.body);
        Ok(seq)
    }

    /// Delete every version of `key` in the memory and the disk layers.
    /// Returns the number of versions deleted, or 0 when unknown.
    pub fn delete(&self, key: &str) -> TernResult<usize> {
        let mut removed = 0usize;
        // Same lock order as query/compact/flush: runtime, then segment set.
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        removed += rt.delete_memory(key);
        let mut set = self.segment_set.write().unwrap_or_else(|e| e.into_inner());
        let segments = set.segments.clone();
        for seg in &segments {
            for d in &seg.docs {
                if d.key == key {
                    let mut bitmap = set
                        .bitmaps
                        .get(&seg.id)
                        .map(|b| (**b).clone())
                        .unwrap_or_default();
                    if !bitmap.get(d.local_id) {
                        bitmap.set(d.local_id);
                        set.bitmaps.insert(seg.id, Arc::new(bitmap));
                        removed += 1;
                    }
                    rt.tombstones.mark(seg.id, d.local_id);
                }
            }
        }
        rt.disk_keys.remove(key);
        rt.disk_versions.remove(key);
        rt.disk_seq.remove(key);
        drop(set);
        drop(rt);
        if removed > 0 {
            let mut keys = self.keys.lock().unwrap_or_else(|e| e.into_inner());
            keys.remove(key);
        }
        Ok(removed)
    }

    /// Query the current index, merging memory and disk layers.
    pub fn query(&self, q: &str) -> TernResult<Vec<Hit>> {
        let terms = tokenize(q);
        if terms.is_empty() {
            return Err(TernError::EmptyQuery);
        }
        // Hold the runtime lock while taking the segment-set read lock so a
        // query observes a consistent memory/disk pair.
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
        let outcome = query_all(&set, &rt, q)?;
        drop(set);
        drop(rt);
        Ok(outcome.hits)
    }

    /// Flush the write buffer into a new on-disk segment.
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
            rt.disk_keys.clear();
            rt.disk_versions.clear();
            rt.disk_seq.clear();
            for d in &seg.docs {
                rt.disk_keys.insert(d.key.clone(), (seg.id, d.local_id));
                rt.disk_versions
                    .entry(d.key.clone())
                    .or_default()
                    .push((seg.id, d.local_id));
                rt.disk_seq.insert(d.key.clone(), d.seq);
            }
            for key in seg.docs.iter().map(|d| d.key.clone()).collect::<Vec<_>>() {
                rt.memory_keys.remove(&key);
            }
            (seg_id, seg)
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
            let mut bitmaps = set.bitmaps.clone();
            bitmaps.insert(seg.id, Arc::new(BitSet::new()));
            set.bitmaps = bitmaps;
            set.segments.push(Arc::new(seg));
        }
        Ok(FlushReport {
            segment_id: seg_id,
            docs_flushed: n,
            bytes_written: bytes.len(),
        })
    }

    /// Merge every on-disk segment into one, dropping deleted records and
    /// swapping the reader-visible segment set atomically.
    pub fn compact(&self) -> TernResult<CompactReport> {
        // Take a consistent starting point: no write/delete may race the
        // snapshot and the segment-set clone while we capture them.
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let (segments, bitmap_snapshot) = {
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            (set.snapshot(), set.bitmaps.clone())
        };
        if segments.len() < self.options.merge_threshold {
            return Ok(CompactReport::default());
        }
        let out_id = rt.next_segment_id + 1;
        let mut bitmaps: BTreeMap<u64, BitSet> = BTreeMap::new();
        for seg in &segments {
            let bs = bitmap_snapshot
                .get(&seg.id)
                .map(|b| (**b).clone())
                .unwrap_or_default();
            bitmaps.insert(seg.id, bs);
        }
        rt.next_segment_id = out_id;
        drop(rt);

        // The expensive rebuild happens without holding any engine lock.
        let (merged, report) = merge_segments(&segments, &bitmaps, out_id);
        let bytes = merged.encode();
        std::fs::write(self.dir.join(format!("seg-{:08}.tern", out_id)), &bytes)?;
        let merged = Arc::new(merged);

        // Reconcile deletions that were committed while the merge was in
        // flight: a key tombstoned at publish time must not resurrect.
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let mut keys = self.keys.lock().unwrap_or_else(|e| e.into_inner());
        let mut set_guard = self.segment_set.write().unwrap_or_else(|e| e.into_inner());
        let mut dead_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
        for seg in &segments {
            if let Some(bm) = set_guard.bitmaps.get(&seg.id) {
                for d in &seg.docs {
                    if bm.get(d.local_id) {
                        dead_keys.insert(d.key.clone());
                    }
                }
            }
        }
        let mut published = vec![];
        for d in &merged.docs {
            if !dead_keys.contains(&d.key) {
                published.push((d.key.clone(), d.seq, d.body.clone()));
            }
        }
        let published_seg = if published.len() == merged.docs.len() {
            Arc::clone(&merged)
        } else {
            Arc::new(Segment::build(out_id, published))
        };
        let mut new_set = SegmentSet::default();
        new_set.segments.push(published_seg);
        new_set.bitmaps.insert(out_id, Arc::new(BitSet::new()));
        *set_guard = new_set;
        drop(set_guard);
        rt.tombstones.by_segment.clear();
        keys.clear();
        let mut new_disk_keys = HashMap::new();
        {
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            for seg in &set.segments {
                for d in &seg.docs {
                    keys.insert(d.key.clone(), (seg.id, d.local_id));
                    new_disk_keys.insert(d.key.clone(), (seg.id, d.local_id));
                }
            }
        }
        rt.disk_keys = new_disk_keys;
        Ok(report.into())
    }

    /// Counters and sizes.
    pub fn stats(&self) -> Stats {
        let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let disk_docs: usize = set.segments.iter().map(|s| s.docs.len()).sum();
        let tombstones: usize = set
            .bitmaps
            .values()
            .map(|b| b.count_ones() as usize)
            .sum::<usize>();
        Stats {
            disk_segments: set.segments.len(),
            mem_segments: 0,
            live_docs: disk_docs.saturating_sub(tombstones),
            deleted_docs: tombstones,
            tombstones,
            tombstone_lookups: self
                .tombstone_lookups
                .load(std::sync::atomic::Ordering::SeqCst),
            queries: 0,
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
    /// Flush the shared write buffer (used by a background flusher).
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
            rt.disk_keys.clear();
            rt.disk_versions.clear();
            rt.disk_seq.clear();
            for d in &seg.docs {
                rt.disk_keys.insert(d.key.clone(), (seg.id, d.local_id));
                rt.disk_versions
                    .entry(d.key.clone())
                    .or_default()
                    .push((seg.id, d.local_id));
                rt.disk_seq.insert(d.key.clone(), d.seq);
            }
            for key in seg.docs.iter().map(|d| d.key.clone()).collect::<Vec<_>>() {
                rt.memory_keys.remove(&key);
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
            let mut bitmaps = set.bitmaps.clone();
            bitmaps.insert(seg.id, Arc::new(BitSet::new()));
            set.bitmaps = bitmaps;
            set.segments.push(Arc::new(seg));
        }
        Ok(FlushReport {
            segment_id: seg_id,
            docs_flushed: n,
            bytes_written: bytes.len(),
        })
    }

    /// Query the shared segments.
    pub fn query(&self, q: &str) -> TernResult<Vec<Hit>> {
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
        query_all(&set, &rt, q).map(|o| o.hits)
    }

    /// True while the flush is paused.
    pub fn is_paused(&self) -> bool {
        self.flush_policy
            .paused
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// The flush policy type, re-exported for callers that schedule flushes.
pub use crate::engine::rt::FlushPolicy as FlushSchedule;

/// Unused import guard: `WriteBuffer` is part of the public runtime shape.
type _WriteBuffer = WriteBuffer;
type _Clock = dyn Clock;
type _Bitmap = Arc<BitSet>;