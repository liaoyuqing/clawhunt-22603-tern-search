//! Segment merger.
//!
//! Reference implementation for REQ-03: the merge reads the delete bitmap
//! (a fixed copy taken before the merge starts), drops every dead doc record,
//! rebuilds a fresh segment from the surviving docs and hands the engine a
//! replacement set that is swapped in atomically.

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

/// One surviving doc record of the copy plan.
#[derive(Clone, Debug)]
pub struct CopyEntry {
    /// Segment the record was copied from.
    pub segment: u64,
    /// Local id it had in that segment.
    pub local: u32,
    /// The doc record itself.
    pub doc: SegDoc,
}

/// A plan describing which doc records to copy into the merged segment.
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
    /// Build the merged segment: every surviving record gets a fresh local id.
    pub fn build(&self, id: u64) -> Segment {
        let docs: Vec<(String, u64, String)> = self
            .entries
            .iter()
            .map(|e| (e.doc.key.clone(), e.doc.seq, e.doc.body.clone()))
            .collect();
        Segment::build(id, docs)
    }

    /// True when the source record was deleted after the plan was taken.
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

/// Collect only the surviving doc records (REQ-03).
///
/// `bitmaps` is the per-segment delete bitmap; the plan copies the bitmap
/// itself (a fixed snapshot) so later deletes cannot change it mid-merge.
pub fn plan_copy_filtered(inputs: &[Arc<Segment>], bitmaps: &BTreeMap<u64, BitSet>) -> CopyPlan {
    let mut plan = CopyPlan::default();
    for (seg_id, bitmap) in bitmaps {
        plan.bitmaps.insert(*seg_id, bitmap.clone());
    }
    for seg in inputs {
        let bitmap = plan.bitmaps.get(&seg.id);
        for d in &seg.docs {
            plan.docs_in += 1;
            if bitmap.map(|b| b.get(d.local_id)).unwrap_or(false) {
                plan.deleted_docs += 1;
                continue;
            }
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
pub fn merge_segments(
    inputs: &[Arc<Segment>],
    bitmaps: &BTreeMap<u64, BitSet>,
    out_id: u64,
) -> (Segment, MergeReport) {
    let plan = plan_copy_filtered(inputs, bitmaps);
    let out = plan.build(out_id);
    let report = MergeReport {
        input_segments: inputs.len(),
        output_segment: out_id,
        docs_in: plan.docs_in,
        docs_out: plan.docs_out,
        deleted_docs: plan.deleted_docs,
    };
    (out, report)
}
