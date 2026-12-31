# Mutants V1-V5

Each mutant is a diff applied on top of the reference patch; `python scripts/mutants.py`
rebuilds them, grades each against the hidden suite and writes `mutants.json`.

| id | file | defect | caught by |
| --- | --- | --- | --- |
| V1 | V1_duplicate_hits.patch | per-key dedup dropped: same key appears once per layer | rt_duplicate_key_in_memory_returns_single_hit, rt_query_merges_memory_and_disk_with_dedup, rt_write_seq_is_strictly_increasing_and_used_as_visibility |
| V2 | V2_no_memory_delete_filter.patch | query omits the memory layer | 7 rt_* / reg_* cases |
| V3 | V3_unpinned_bitmap_snapshot.patch | merge reads a fresh live bitmap instead of the fixed snapshot and does not re-check racing deletes | mg_delete_racing_compaction_is_never_resurrected |
| V4 | V4_non_atomic_set_swap.patch | visible set cleared and refilled under two write locks | mg_concurrent_queries_see_old_or_new_set_only |
| V5 | V5_no_memory_layer.patch | the in-memory layer is never populated (feature absent) | 8 rt_* / reg_* cases |

`mutants.json` holds the per-mutant grade output: `cases_total`, `cases_passed`,
`failed_cases` and `caught` (true when the mutant fails at least one hidden case).
