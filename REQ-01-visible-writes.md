# REQ-01 - near-real-time visibility

## Contract

- `Engine::add_document(doc)` returns a write sequence number `seq` that is
  strictly increasing and is the ordering used to pick the newest version of a key.
- The document is queryable through `Engine::query(q)` immediately, without a flush.
- Querying merges the in-memory layer and the on-disk layer: one hit per key,
  the version with the newest `seq` wins. A legal query's score is
  `score_doc(tf_total, doc_len)` in both layers.
- After a successful `flush()` the flushed version is servable from the disk
  layer (hit `segment` is the flushed segment id) and older segments remain readable.
- `delete(key)` hides the key from both layers at once; re-adding the key makes
  it visible again at a newer `seq`.

## Boundaries

- Empty key -> `TernError::EmptyKey`; empty query -> `TernError::EmptyQuery`.
- `add_document` on an existing key keeps both versions in the memory layer;
  query deduplicates by key (newest `seq`).
- After the memory version is flushed, a stale disk copy of the same key must
  not win over the newer disk version.

## Acceptance (hidden cases)

`rt_written_doc_is_visible_without_flush`, `rt_write_seq_is_strictly_increasing_and_used_as_visibility`,
`rt_duplicate_key_in_memory_returns_single_hit`, `rt_query_merges_memory_and_disk_with_dedup`,
`rt_old_segments_still_readable_after_switch`, `rt_delete_in_memory_hides_doc_immediately`,
`rt_flush_switches_memory_layer_to_disk`, `rt_score_is_independent_of_layer`,
`rt_empty_inputs_still_typed`.
