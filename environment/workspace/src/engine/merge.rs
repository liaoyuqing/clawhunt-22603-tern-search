//! Segment merger.
//!
//! The starter merger copies every doc record it sees and rebuilds the
//! inverted index: tombstones are not applied, so deleted documents come
//! back to life after a merge. REQ-03 changes this module to copy only live
//! docs and to replace the reader-visible segment set atomically.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::engine::bitmap::BitSet;
use crate::engine::segment::{SegDoc, Segment};

/// Statistics of one merge pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeReport {
    pub input_segments: usize,
    pub output_segment: u64,
    pub docs_in: usize,
    pub docs_out: usize,
    pub deleted_docs: usize,
}

/// One surviving doc record of a copy plan.
#[derive(Clone, Debug)]
pub struct CopyEntry {
    pub segment: u64,
    pub local: u32,
    pub doc: SegDoc,
}

/// A plan describing which doc records to copy.
#[derive(Clone, Debug, Default)]
pub struct CopyPlan {
    pub entries: Vec<CopyEntry>,
    pub docs_in: usize,
    pub docs_out: usize,
    pub deleted_docs: usize,
    /// The bitmap snapshot the plan was computed from, one per input.
    pub bitmaps: BTreeMap<u64, BitSet>,
}

impl CopyPlan {
    /// Build the merged segment from the plan.
    pub fn build(&self, id: u64) -> Segment {
        let docs: Vec<(String, u64, String)> = self
            .entries
            .iter()
            .map(|e| (e.doc.key.clone(), e.doc.seq, e.doc.body.clone()))
            .collect();
        Segment::build(id, docs)
    }

    /// True when a source record was deleted after the plan was taken.
    pub fn deleted_since(&self, entry: &CopyEntry, current: &BTreeMap<u64, BitSet>) -> bool {
        let old = self.bitmaps.get(&entry.segment);
        let now = current.get(&entry.segment);
        let was_dead = old.map(|b| b.get(entry.local)).unwrap_or(false);
        let is_dead = now.map(|b| b.get(entry.local)).unwrap_or(false);
        !was_dead && is_dead
    }
}

/// Collect every doc record of the inputs; tombstones are ignored (starter).
pub fn plan_copy(inputs: &[Arc<Segment>]) -> CopyPlan {
    let mut plan = CopyPlan::default();
    for seg in inputs {
        for d in &seg.docs {
            plan.docs_in += 1;
            plan.entries.push(CopyEntry {
                segment: seg.id,
                local: d.local_id,
                doc: d.clone(),
            });
        }
    }
    plan.docs_out = plan.entries.len();
    plan
}

/// Build a segment from a copy plan.
pub fn build_from_plan(id: u64, plan: &CopyPlan) -> Segment {
    plan.build(id)
}

/// Merge the given segments into one new segment with the given id.
///
/// `bitmaps` is the per-segment delete bitmap. The starter merger ignores it
/// and copies every doc record; REQ-03 changes that.
pub fn merge_segments(
    inputs: &[Arc<Segment>],
    _bitmaps: &BTreeMap<u64, BitSet>,
    out_id: u64,
) -> (Segment, MergeReport) {
    let plan = plan_copy(inputs);
    let out = plan.build(out_id);
    let report = MergeReport {
        input_segments: inputs.len(),
        output_segment: out_id,
        docs_in: plan.docs_in,
        docs_out: plan.docs_out,
        deleted_docs: 0,
    };
    (out, report)
}
