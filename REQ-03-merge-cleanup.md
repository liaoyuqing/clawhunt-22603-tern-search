# REQ-03 - merge-time tombstone cleanup and atomic segment-set swap

## Contract

- `Engine::compact()` reads a fixed bitmap snapshot of the segments it merges,
  copies only surviving documents into one fresh segment and reports
  `deleted_dropped >= number of deleted docs`.
- A deleted document must not come back to life after a merge (not by key, not
  by any of its terms).
- The reader-visible segment set is replaced atomically: concurrent queries
  observe either the old set or the new set, never a mixture / empty set.
- A delete committed while a merge is in flight must win: after the compact
  returns the deleted key stays hidden.
- Same-key versions merged away keep a single hit (newest `seq`).

## Acceptance (hidden cases)

`mg_compact_drops_deleted_docs`, `mg_deleted_docs_do_not_resurrect_after_merge`,
`mg_compact_keeps_one_hit_per_key`, `mg_delete_during_merge_is_not_lost`,
`mg_delete_racing_compaction_is_never_resurrected`,
`mg_concurrent_queries_see_old_or_new_set_only`, `mg_merge_keeps_bitmap_consistent`.
