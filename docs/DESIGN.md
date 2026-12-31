# Tern search kernel - design notes

The engine is a compact full-text search kernel that borrows the shape of a
real LSM-style search core:

- **Write path**: `add_document` appends to an in-memory layer (REQ-01);
  `flush` builds a segment (`Segment::build`), encodes it with a frozen binary
  layout and a local FNV-1a checksum, writes `seg-<id>.tern`, and publishes it
  to the reader-visible set.
- **Read path**: `query` tokenises the query, evaluates the in-memory layer and
  every on-disk segment (all-term AND), filters through the per-segment delete
  bitmap (REQ-02), deduplicates by key (newest seq) and orders by score, seq, key.
- **Delete path**: `delete` drops the key from the memory layer and sets the
  local id in the segment bitmap (copy-on-write replacement so in-flight readers
  keep a consistent immutable snapshot).
- **Merge path**: `compact` takes a fixed bitmap snapshot, builds a copy plan of
  surviving docs, rebuilds a fresh segment off the lock and swaps the visible
  set under one write lock (REQ-03); racing deletes are re-checked before publish.

The scoring formula `score_doc(tf, len) = tf / (1 + ln(len + 1))` only depends on
the document, so scores are stable across flush and merge - this is what the
frozen-baseline regression tests assert.
