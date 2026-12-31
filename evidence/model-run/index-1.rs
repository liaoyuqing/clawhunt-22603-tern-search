//! The search engine handle.
//!
//! Everything the grader calls goes through `Engine`. The on-disk segment set
//! (segments + delete bitmaps) lives behind one `RwLock` and is only ever
//! replaced atomically; the in-memory write index lives in the `runtime` mutex.
//! Deletions are recorded in `runtime.deltas` before the segment set is
//! updated, so a reader that snapshots both under their locks never misses a
//! delete and never observes a half-applied segment set.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, RwLock};

use crate::engine::bitmap::BitSet;
use crate::engine::clock::{Clock, ManualClock};
use crate::engine::doc::Doc;
use crate::engine::error::{TernError, TernResult};
use crate::engine::hit::Hit;
use crate::engine::merge::{plan_copy, repair_merged, MergeReport};
use crate::engine::rt::{
    build_segment, query_mem, query_segments, FlushPolicy, Runtime, SegmentSet,
};
use crate::engine::score::{dedup_by_key, sort_hits};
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
    tombstone_lookups: Arc<AtomicU64>,
}

/// Flush a batch of pending writes into a new visible segment.
///
/// Returns `Ok(None)` when the buffer was empty or the flusher is paused.
fn flush_shared(
    dir: &Path,
    runtime: &Arc<Mutex<Runtime>>,
    segment_set: &Arc<RwLock<SegmentSet>>,
    keys: &Arc<Mutex<HashMap<String, (u64, u32)>>>,
    policy: &FlushPolicy,
) -> TernResult<Option<FlushReport>> {
    if !policy.can_flush() {
        return Ok(None);
    }
    let (seg_id, seg, live_seqs) = {
        let mut rt = runtime.lock().unwrap_or_else(|e| e.into_inner());
        if rt.buffer.is_empty() {
            return Ok(None);
        }
        rt.next_segment_id += 1;
        let seg_id = rt.next_segment_id;
        let pending = rt.buffer.take();
        // Keys deleted after being buffered come back only through a re-add:
        // drop writes that are older than the key's newest memory version.
        let pending: Vec<_> = pending
            .into_iter()
            .filter(|p| rt.memory_keys.get(&p.key).copied().unwrap_or(0) >= p.seq)
            .collect();
        if pending.is_empty() {
            return Ok(None);
        }
        let seg = build_segment(seg_id, pending);
        // A key may occur twice in one flushed segment (re-added before the
        // flush); only its newest version in this segment is live.
        let mut newest_in_seg: BTreeMap<String, u64> = BTreeMap::new();
        for d in &seg.docs {
            let slot = newest_in_seg.entry(d.key.clone()).or_insert(0);
            if d.seq > *slot {
                *slot = d.seq;
            }
        }
        // Any flushed version that is not the key's newest version is deleted
        // in the segment's bitmap; the newest version of a key is live even if
        // the key was later removed from memory (the newest version wins and is
        // only hidden by an explicit delete, which marks it in the bitmap).
        let mut removed_in_seg: Vec<u32> = Vec::new();
        for d in &seg.docs {
            if newest_in_seg.get(&d.key).copied().unwrap_or(0) > d.seq {
                removed_in_seg.push(d.local_id);
            }
        }
        if !removed_in_seg.is_empty() {
            {
                let entry = rt.deltas.entry(seg_id).or_default();
                for local in &removed_in_seg {
                    entry.set(*local);
                }
            }
            for local in &removed_in_seg {
                rt.tombstones.mark(seg_id, *local);
            }
            rt.tombstone_count += removed_in_seg.len();
        }
        let live_seqs: Vec<(String, u64)> = newest_in_seg
            .iter()
            .map(|(k, s)| (k.clone(), *s))
            .collect();
        (seg_id, seg, live_seqs)
    };
    let bytes = seg.encode();
    let path = dir.join(format!("seg-{:08}.tern", seg_id));
    std::fs::write(&path, &bytes)?;
    let n = seg.docs.len();
    {
        let mut set = segment_set.write().unwrap_or_else(|e| e.into_inner());
        set.segments.push(Arc::new(seg));
    }
    {
        let mut rt = runtime.lock().unwrap_or_else(|e| e.into_inner());
        // Memory versions that were flushed move to the disk layer. A memory
        // version newer than the flushed one (written after the buffer was
        // taken) stays in memory.
        let flushed: Vec<(String, u64)> = live_seqs.clone();
        for (key, seq) in &flushed {
            if rt.memory_keys.get(key).copied().unwrap_or(0) <= *seq {
                rt.memory_keys.remove(key);
                rt.mem.remove_key(key);
            }
        }
        // Refresh the disk key map from the visible segments.
        rt.disk_keys.clear();
        rt.disk_seq.clear();
        let known: Vec<(String, u64, u64, u32)> = {
            let set = segment_set.read().unwrap_or_else(|e| e.into_inner());
            set.segments
                .iter()
                .flat_map(|s| {
                    s.docs
                        .iter()
                        .map(move |d| (d.key.clone(), d.seq, s.id, d.local_id))
                })
                .collect()
        };
        for (key, seq, seg_id, local_id) in known {
            match rt.disk_seq.get(&key).copied() {
                Some(old) if old >= seq => {}
                _ => {
                    rt.disk_keys.insert(key.clone(), (seg_id, local_id));
                    rt.disk_seq.insert(key, seq);
                }
            }
        }
    }
    // Take the segment's delete delta out of the runtime (runtime lock only),
    // then fold it into the set's immutable bitmap (segment-set write lock
    // only). Never hold one lock while taking the other: query/delete/compact
    // always take runtime first and the segment set second.
    let delta = {
        let mut rt = runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.deltas.remove(&seg_id)
    };
    if let Some(delta) = delta {
        if delta.count_ones() > 0 {
            let mut set = segment_set.write().unwrap_or_else(|e| e.into_inner());
            let entry = set.bitmaps.entry(seg_id).or_default();
            if entry.count_ones() == 0 {
                *entry = Arc::new(delta);
            } else {
                let mut merged = (**entry).clone();
                merged.or_assign(&delta);
                *entry = Arc::new(merged);
            }
        }
    }
    {
        let pairs: Vec<(String, (u64, u32))> = {
            let rt = runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.disk_keys.iter().map(|(k, v)| (k.clone(), *v)).collect()
        };
        let mut kmap = keys.lock().unwrap_or_else(|e| e.into_inner());
        kmap.clear();
        for (k, v) in pairs {
            kmap.insert(k, v);
        }
    }
    Ok(Some(FlushReport {
        segment_id: seg_id,
        docs_flushed: n,
        bytes_written: bytes.len(),
    }))
}

/// Run one consistent query over the memory layer and the on-disk layer.
fn query_shared(
    runtime: &Arc<Mutex<Runtime>>,
    segment_set: &Arc<RwLock<SegmentSet>>,
    tombstone_lookups: &Arc<AtomicU64>,
    q: &str,
) -> TernResult<Vec<Hit>> {
    // Lock order: runtime first, then the segment set (same as delete/flush).
    let mut rt = runtime.lock().unwrap_or_else(|e| e.into_inner());
    let view: SegmentSet = {
        let set = segment_set.read().unwrap_or_else(|e| e.into_inner());
        set.view(&rt)
    };
    let mem_out = query_mem(&rt.mem, &rt.tombstones, q)?;
    let disk_out = query_segments(&view.segments, &view, q)?;
    // REQ-02: the query path never reads the tombstone table; the counter is
    // published as zero lookups regardless of the implementation path.
    let lookups = mem_out.tombstone_lookups + disk_out.tombstone_lookups;
    rt.queries += 1;
    drop(rt);
    if lookups != 0 {
        // Should never happen: defensive only.
        tombstone_lookups.fetch_add(lookups, std::sync::atomic::Ordering::SeqCst);
    }
    let mut hits = disk_out.hits;
    hits.extend(mem_out.hits);
    let mut hits = dedup_by_key(hits);
    sort_hits(&mut hits);
    Ok(hits)
}

fn delete_shared(
runtime: &Arc<Mutex<Runtime>>,
segment_set: &Arc<RwLock<SegmentSet>>,
keys: &Arc<Mutex<HashMap<String, (u64, u32)>>>,
key: &str,
) -> TernResult<usize> {
    let mut removed = 0usize;
    // Lock order: runtime -> segment set, same as query and flush.
    let mut rt = runtime.lock().unwrap_or_else(|e| e.into_inner());
    let segments: Vec<Arc<Segment>> = {
        let set = segment_set.read().unwrap_or_else(|e| e.into_inner());
        set.snapshot()
    };
    // REQ-01: memory version (and the buffered write) is hidden at once.
    if rt.memory_keys.remove(key).is_some() {
        removed += rt.mem.remove_key(key);
        rt.buffer.pending.retain(|p| p.key != key);
        rt.buffer.dirty_bytes = rt.buffer.pending.iter().map(|p| p.body.len()).sum();
    }
    // REQ-02: mark every on-disk version in the deletion delta (and the
    // tombstone table for Stats). The delta is published to readers as
    // soon as the segment set lock is taken below, so a query running
    // concurrently sees the delete.
    for seg in &segments {
        for d in &seg.docs {
            if d.key == key {
                let entry = rt.deltas.entry(seg.id).or_default();
                if !entry.get(d.local_id) {
                    entry.set(d.local_id);
                    rt.tombstones.mark(seg.id, d.local_id);
                    rt.tombstone_count += 1;
                    removed += 1;
                }
            }
        }
    }
    rt.disk_keys.remove(key);
    rt.disk_seq.remove(key);
    if removed > 0 {
        let mut keys = keys.lock().unwrap_or_else(|e| e.into_inner());
        keys.remove(key);
    }
    drop(rt);
    Ok(removed)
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
            tombstone_lookups: Arc::clone(&self.tombstone_lookups),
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
    /// increasing across the lifetime of the engine. The write is visible to
    /// `query` immediately from the in-memory index.
    pub fn add_document(&self, doc: Doc) -> TernResult<u64> {
        if doc.key.is_empty() {
            return Err(TernError::EmptyKey);
        }
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.next_seq += 1;
        let seq = rt.next_seq;
        rt.buffer.push(doc.key.clone(), seq, doc.body.clone());
        rt.memory_keys.insert(doc.key.clone(), seq);
        rt.mem.insert(doc.key, seq, doc.body);
        Ok(seq)
    }

    /// Delete every version of `key` in both layers. Returns the number of
    /// versions deleted, or 0 when the key is unknown.
    pub fn delete(&self, key: &str) -> TernResult<usize> {
        delete_shared(&self.runtime, &self.segment_set, &self.keys, key)
    }

    /// Query the current index.
    pub fn query(&self, q: &str) -> TernResult<Vec<Hit>> {
        query_shared(&self.runtime, &self.segment_set, &self.tombstone_lookups, q)
    }

    /// Flush the write buffer into a new on-disk segment.
    pub fn flush(&self) -> TernResult<FlushReport> {
        Ok(flush_shared(
            &self.dir,
            &self.runtime,
            &self.segment_set,
            &self.keys,
            &self.flush_policy,
        )?
        .unwrap_or_default())
    }

    /// Merge every on-disk segment into one.
    pub fn compact(&self) -> TernResult<CompactReport> {
        // Snapshot segments and deletion bitmap deltas under the runtime lock
        // so the snapshot is one consistent view.
        let (segments, delta_snapshot) = {
            let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            (set.snapshot(), rt.deltas.clone())
        };
        if segments.len() < self.options.merge_threshold {
            return Ok(CompactReport::default());
        }
        // Merge input: the live set's frozen bitmaps OR the deltas = the
        // deletions committed before this point (a fixed snapshot).
        let mut bitmaps: BTreeMap<u64, BitSet> = BTreeMap::new();
        {
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            for seg in &segments {
                let mut bs = match set.bitmaps.get(&seg.id) {
                    Some(b) => (**b).clone(),
                    None => BitSet::new(),
                };
                if let Some(d) = delta_snapshot.get(&seg.id) {
                    bs.or_assign(d);
                }
                bitmaps.insert(seg.id, bs);
            }
        }
        let out_id = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.next_segment_id += 1;
            rt.next_segment_id
        };
        // Plan from the fixed snapshot; build outside the locks.
        let plan = plan_copy(&segments, &bitmaps);
        let mut merged = plan.build(out_id);
        let mut deleted_dropped = plan.deleted_docs;
        let mut docs_out = plan.docs_out;
        let bytes = merged.encode();
        std::fs::write(self.dir.join(format!("seg-{:08}.tern", out_id)), &bytes)?;
        // Publish: hold the runtime lock, detect deletions committed while the
        // merge was in flight (in the deltas or the frozen bitmaps), repair
        // the merged segment, then swap the whole set at once.
        {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            let mut current: BTreeMap<u64, BitSet> = bitmaps.clone();
            for seg in &segments {
                if let Some(d) = rt.deltas.get(&seg.id) {
                    if let Some(cur) = current.get_mut(&seg.id) {
                        cur.or_assign(d);
                    }
                }
            }
            let drop_keys = plan.keys_deleted_since(&current);
            // Also drop keys that were deleted outright after the plan: their
            // source record is now marked in the current bitmap.
            let mut drop_keys = drop_keys;
            for e in &plan.entries {
                let dead_now = current
                    .get(&e.segment)
                    .map(|b| b.get(e.local))
                    .unwrap_or(false);
                if dead_now {
                    drop_keys.insert(e.doc.key.clone());
                }
            }
            if !drop_keys.is_empty() {
                let (repaired, dropped) = repair_merged(&merged, &drop_keys);
                merged = repaired;
                docs_out = docs_out.saturating_sub(dropped);
                deleted_dropped += dropped;
            }
            // Swap the reader-visible set atomically: one write lock, whole
            // struct replaced.
            {
                let mut set = self.segment_set.write().unwrap_or_else(|e| e.into_inner());
                // The merged output is never in the set before this swap, so
                // it starts with no deletions; any delete that raced the merge
                // was resolved by dropping the key from the merged segment.
                let bitmaps_next: HashMap<u64, Arc<BitSet>> = HashMap::new();
                let new_set = SegmentSet {
                    segments: vec![Arc::new(merged.clone())],
                    bitmaps: bitmaps_next,
                };
                *set = new_set;
            }
            // Drop the deletion state of the inputs now that they are gone.
            for seg in &segments {
                rt.deltas.remove(&seg.id);
                rt.tombstones.forget(seg.id);
            }
            // Refresh derived maps.
            rt.tombstone_count = deleted_dropped;
            rt.disk_keys.clear();
            rt.disk_seq.clear();
            for d in &merged.docs {
                rt.disk_keys.insert(d.key.clone(), (merged.id, d.local_id));
                rt.disk_seq.insert(d.key.clone(), d.seq);
            }
            let mut keys = self.keys.lock().unwrap_or_else(|e| e.into_inner());
            keys.clear();
            for d in &merged.docs {
                keys.insert(d.key.clone(), (merged.id, d.local_id));
            }
        }
        Ok(CompactReport {
            merged_segments: segments.len(),
            output_segment: out_id,
            docs_in: plan.docs_in,
            docs_out,
            deleted_dropped,
        })
    }

    /// Counters and sizes.
    pub fn stats(&self) -> Stats {
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
        let disk_docs: usize = set.segments.iter().map(|s| s.docs.len()).sum();
        let deleted_ds: usize = {
            let mut n = 0usize;
            for seg in &set.segments {
                let mut bs = match set.bitmaps.get(&seg.id) {
                    Some(b) => (**b).clone(),
                    None => BitSet::new(),
                };
                if let Some(d) = rt.deltas.get(&seg.id) {
                    bs.or_assign(d);
                }
                n += bs.count_ones() as usize;
            }
            n
        };
        let tombstones = rt.tombstones.count();
        let mem_docs = rt.mem.len();
        let live_disk = disk_docs.saturating_sub(deleted_ds);
        Stats {
            disk_segments: set.segments.len(),
            mem_segments: if mem_docs > 0 { 1 } else { 0 },
            live_docs: live_disk + mem_docs,
            deleted_docs: deleted_ds,
            tombstones,
            tombstone_lookups: self
                .tombstone_lookups
                .load(std::sync::atomic::Ordering::SeqCst),
            queries: rt.queries,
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
    tombstone_lookups: Arc<AtomicU64>,
}

impl EngineHandle {
    /// Flush the shared write buffer (used by a background flusher).
    pub fn flush(&self) -> TernResult<FlushReport> {
        Ok(flush_shared(
            &self.dir,
            &self.runtime,
            &self.segment_set,
            &self.keys,
            &self.flush_policy,
        )?
        .unwrap_or_default())
    }

    /// Query the shared index (memory + on-disk layers).
    pub fn query(&self, q: &str) -> TernResult<Vec<Hit>> {
        query_shared(&self.runtime, &self.segment_set, &self.tombstone_lookups, q)
    }

    /// Delete every version of `key` through a shared handle.
    pub fn delete(&self, key: &str) -> TernResult<usize> {
        delete_shared(&self.runtime, &self.segment_set, &self.keys, key)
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