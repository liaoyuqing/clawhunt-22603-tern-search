# REQ-02 - delete-bitmap filtering

## Contract

- Every on-disk segment has an immutable deleted-local-id bitmap
  (`SegmentSet.bitmaps` in `rt.rs`, built from `bitmap::BitSet` /
  `bitmap::SegmentBitmap`).
- `Engine::query` filters deleted postings with the bitmap and never reads the
  tombstone table: `Stats.tombstone_lookups` must not increase across a query
  (`bm_query_does_not_touch_tombstone_table`).
- `delete(key)` marks every on-disk version of the key in the bitmap and hides
  it from all terms.
- The merge pass receives an immutable snapshot: `BitSet::clone()` /
  `SegmentBitmap::snapshot()` give the merger cheap shared ownership.

## Acceptance (hidden cases)

`bm_query_does_not_touch_tombstone_table`, `bm_delete_hides_disk_doc_across_segments`,
`bm_deleted_docs_hidden_on_every_term`, `bm_delete_multiple_versions_of_one_key`,
`bm_other_docs_in_same_segment_stay_readable`, `bm_delete_nonexistent_key_is_noop`.
