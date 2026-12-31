//! The search engine handle.
//!
//! Everything the grader calls goes through `Engine`. The struct keeps the
//! on-disk segment set behind an `RwLock` and the tombstones behind a `Mutex`,
//! so a query only needs a read lock on the segment set and the deletion
//! table never blocks the write path.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use crate::engine::clock::{Clock, ManualClock};
use crate::engine::doc::Doc;
use crate::engine::error::{TernError, TernResult};
use crate::engine::hit::Hit;
use crate::engine::merge::{merge_segments, MergeReport};
use crate::engine::rt::{build_segment, query_disk, FlushPolicy, Runtime, SegmentSet, WriteBuffer};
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
    tombstone_lookups: Arc<std::sync::atomic::AtomicU64>,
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
            tombstone_lookups: Arc::new(std::sync::atomic::AtomicU64::new(0)),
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
        rt.buffer.push(doc.key, seq, doc.body);
        Ok(seq)
    }

    /// Delete every on-disk version of `key`. Returns the number of versions
    /// deleted, or 0 when the key is unknown.
    pub fn delete(&self, key: &str) -> TernResult<usize> {
        let mut removed = 0usize;
        let segments: Vec<Arc<Segment>> = {
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            set.snapshot()
        };
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        for seg in &segments {
            for d in &seg.docs {
                if d.key == key && !rt.tombstones.is_deleted(seg.id, d.local_id) {
                    rt.tombstones.mark(seg.id, d.local_id);
                    removed += 1;
                }
            }
        }
        drop(rt);
        if removed > 0 {
            let mut keys = self.keys.lock().unwrap_or_else(|e| e.into_inner());
            keys.remove(key);
        }
        Ok(removed)
    }

    /// Query the current index.
    pub fn query(&self, q: &str) -> TernResult<Vec<Hit>> {
        let terms = tokenize(q);
        if terms.is_empty() {
            return Err(TernError::EmptyQuery);
        }
        let segments: Vec<Arc<Segment>> = {
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            set.snapshot()
        };
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let outcome = query_disk(&segments, &rt.tombstones, q)?;
        self.tombstone_lookups.fetch_add(
            outcome.tombstone_lookups,
            std::sync::atomic::Ordering::SeqCst,
        );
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
            for d in &seg.docs {
                rt.disk_keys.insert(d.key.clone(), (seg.id, d.local_id));
                rt.disk_seq.insert(d.key.clone(), d.seq);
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
            set.segments.push(Arc::new(seg));
        }
        Ok(FlushReport {
            segment_id: seg_id,
            docs_flushed: n,
            bytes_written: bytes.len(),
        })
    }

    /// Merge every on-disk segment into one.
    pub fn compact(&self) -> TernResult<CompactReport> {
        let segments: Vec<Arc<Segment>> = {
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            set.snapshot()
        };
        if segments.len() < self.options.merge_threshold {
            return Ok(CompactReport::default());
        }
        let out_id = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.next_segment_id += 1;
            rt.next_segment_id
        };
        // Snapshot the delete state as per-segment bitmaps (the starter still
        // copies every doc record; REQ-03 makes the merger honour the bitmaps).
        let bitmaps = {
            let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            let mut m: std::collections::BTreeMap<u64, crate::engine::bitmap::BitSet> =
                std::collections::BTreeMap::new();
            for seg in &segments {
                let mut bs = crate::engine::bitmap::BitSet::new();
                if let Some(list) = rt.tombstones.by_segment.get(&seg.id) {
                    for local in list {
                        bs.set(*local);
                    }
                }
                m.insert(seg.id, bs);
            }
            m
        };
        let (merged, report) = merge_segments(&segments, &bitmaps, out_id);
        let bytes = merged.encode();
        std::fs::write(self.dir.join(format!("seg-{:08}.tern", out_id)), &bytes)?;
        {
            let mut set = self.segment_set.write().unwrap_or_else(|e| e.into_inner());
            set.segments = vec![Arc::new(merged)];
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
        Ok(report.into())
    }

    /// Counters and sizes.
    pub fn stats(&self) -> Stats {
        let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let disk_docs: usize = set.segments.iter().map(|s| s.docs.len()).sum();
        let tombstones = rt.tombstones.count();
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
        }
        Ok(FlushReport {
            segment_id: seg_id,
            docs_flushed: n,
            bytes_written: bytes.len(),
        })
    }

    /// Query the shared segments.
    pub fn query(&self, q: &str) -> TernResult<Vec<Hit>> {
        let segments: Vec<Arc<Segment>> = {
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            set.snapshot()
        };
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        query_disk(&segments, &rt.tombstones, q).map(|o| o.hits)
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
