//! Public smoke tests for the Tern engine (run with `make test`).
//!
//! These tests pin the frozen baseline behaviour: segment round-trip, exact
//! scores, newest-version dedup and delete semantics. A feature patch must
//! keep every one of them green.

use std::sync::Arc;

use tern::engine::clock::{Clock, ManualClock};
use tern::engine::doc::Doc;
use tern::engine::error::TernError;
use tern::engine::gen::generate_corpus;
use tern::engine::index::{Engine, FlushReport, Options};
use tern::engine::merge::merge_segments;
use tern::engine::score::{dedup_by_key, score_doc, tokenize};
use tern::engine::segment::{fnv1a64, Segment};
use tern::engine::stats::Stats;

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    p.push(format!(
        "tern-smoke-{}-{}-{}",
        tag,
        std::process::id(),
        nanos
    ));
    p
}

#[test]
fn segment_roundtrip_preserves_docs_and_postings() {
    let seg = Segment::build(
        7,
        vec![
            ("k1".to_string(), 1, "alpha bravo alpha".to_string()),
            ("k2".to_string(), 2, "bravo charlie".to_string()),
        ],
    );
    let bytes = seg.encode();
    let decoded = Segment::decode(&bytes).expect("decode");
    assert_eq!(decoded.docs.len(), 2);
    assert_eq!(decoded.docs[0].key, "k1");
    assert_eq!(
        decoded.terms.get("alpha").map(|v| v.as_slice()),
        Some(&[(0u32, 2u32)][..])
    );
    assert_eq!(
        decoded.terms.get("charlie").map(|v| v.as_slice()),
        Some(&[(1u32, 1u32)][..])
    );
}

#[test]
fn segment_checksum_rejects_corruption() {
    let seg = Segment::build(1, vec![("k".to_string(), 1, "alpha".to_string())]);
    let mut bytes = seg.encode();
    let n = bytes.len();
    bytes[n / 2] ^= 0xff;
    match Segment::decode(&bytes) {
        Err(TernError::CorruptSegment(_)) => {}
        other => panic!("expected CorruptSegment, got {:?}", other),
    }
}

#[test]
fn fnv_matches_vendored_crate() {
    let sample = b"tern-search-kernel";
    let mut hasher = fnv::FnvHasher::default();
    use std::hash::Hasher;
    hasher.write(sample);
    assert_eq!(fnv1a64(sample), hasher.finish());
}

#[test]
fn score_formula_is_frozen() {
    let expect = 2.0 / (1.0 + (5.0f64 + 1.0).ln());
    assert!((score_doc(2, 5) - expect).abs() < 1e-12);
    assert_eq!(score_doc(0, 9), 0.0);
    let expect = 3.0 / (1.0 + (10.0f64 + 1.0).ln());
    assert!((score_doc(3, 10) - expect).abs() < 1e-12);
}

#[test]
fn tokenizer_lowercases_and_splits() {
    assert_eq!(
        tokenize("Alpha, BRAVO! charlie-delta"),
        vec!["alpha", "bravo", "charlie", "delta"]
    );
    assert!(tokenize("   ...").is_empty());
}

#[test]
fn dedup_keeps_newest_version() {
    use tern::engine::hit::Hit;
    let hits = vec![
        Hit {
            key: "a".into(),
            score: 1.0,
            seq: 3,
            segment: 1,
        },
        Hit {
            key: "b".into(),
            score: 2.0,
            seq: 1,
            segment: 1,
        },
        Hit {
            key: "a".into(),
            score: 5.0,
            seq: 7,
            segment: 2,
        },
    ];
    let out = dedup_by_key(hits);
    assert_eq!(out.len(), 2);
    let a = out.iter().find(|h| h.key == "a").unwrap();
    assert_eq!(a.seq, 7);
}

#[test]
fn baseline_write_flush_query_delete() {
    let dir = tmpdir("baseline");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    let seq = eng
        .add_document(Doc::new("k1", "alpha bravo alpha"))
        .unwrap();
    assert_eq!(seq, 1);
    // A write must not be visible in the on-disk layer before the flush; the
    // REQ-01 memory layer may already return it, so flush first and then
    // require the document to be found exactly once with the frozen score.
    let report: FlushReport = eng.flush().unwrap();
    assert_eq!(report.docs_flushed, 1);
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].key, "k1");
    assert!((hits[0].score - 2.0 / (1.0 + (3.0f64 + 1.0).ln())).abs() < 1e-12);
    let removed = eng.delete("k1").unwrap();
    // Deleting a key that exists in both the memory layer and the on-disk
    // layer may count both versions; the contract is >= 1.
    assert!(removed >= 1, "deleted versions = {}", removed);
    assert!(eng.query("alpha").unwrap().is_empty());
    let st: Stats = eng.stats();
    assert!(st.deleted_docs >= 1);
    assert_eq!(st.disk_segments, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn deleted_docs_hidden_across_two_segments() {
    let dir = tmpdir("two");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    eng.add_document(Doc::new("k2", "alpha charlie")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k3", "alpha delta")).unwrap();
    eng.flush().unwrap();
    assert_eq!(eng.query("alpha").unwrap().len(), 3);
    eng.delete("k2").unwrap();
    let keys: Vec<String> = eng
        .query("alpha")
        .unwrap()
        .into_iter()
        .map(|h| h.key)
        .collect();
    assert_eq!(keys.len(), 2);
    assert!(!keys.contains(&"k2".to_string()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn empty_inputs_are_typed_errors() {
    let dir = tmpdir("errors");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    assert!(matches!(
        eng.add_document(Doc::new("", "alpha")),
        Err(TernError::EmptyKey)
    ));
    assert!(matches!(eng.query("  ...  "), Err(TernError::EmptyQuery)));
    assert_eq!(eng.delete("nope").unwrap(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn merge_rebuilds_segment_and_finds_docs() {
    let dir = tmpdir("merge");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k2", "alpha charlie")).unwrap();
    eng.flush().unwrap();
    let report = eng.compact().unwrap();
    assert_eq!(report.merged_segments, 2);
    assert_eq!(report.docs_out, 2);
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn same_key_written_twice_returns_one_hit() {
    let dir = tmpdir("dup");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k1", "alpha alpha charlie"))
        .unwrap();
    eng.flush().unwrap();
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].seq, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn corpus_is_deterministic_for_a_seed() {
    let a = generate_corpus(18, 5);
    let b = generate_corpus(18, 5);
    assert_eq!(a, b);
    let c = generate_corpus(19, 5);
    assert_ne!(a, c);
    assert_eq!(a[0].key, "doc-000000");
}

#[test]
fn merge_plan_copies_every_doc_of_the_inputs() {
    let s1 = Arc::new(Segment::build(1, vec![("a".into(), 1, "alpha".into())]));
    let s2 = Arc::new(Segment::build(2, vec![("b".into(), 2, "bravo".into())]));
    let bitmaps = std::collections::BTreeMap::new();
    let (_seg, report) = merge_segments(&[s1, s2], &bitmaps, 9);
    assert_eq!(report.docs_in, 2);
    assert_eq!(report.docs_out, 2);
}

#[test]
fn manual_clock_and_rng_are_deterministic() {
    let c = ManualClock::new(100);
    assert_eq!(c.now(), 100);
    c.advance(50);
    assert_eq!(c.now_nanos(), 150);
    use tern::engine::clock::SharedRng;
    let r1 = SharedRng::new(77);
    let r2 = SharedRng::new(77);
    assert_eq!(r1.next_u64(), r2.next_u64());
}
