use std::collections::BTreeMap;
use std::sync::Arc;

use tern::engine::bitmap::BitSet;
use tern::engine::doc::Doc;
use tern::engine::index::{Engine, Options};
use tern::engine::merge::merge_segments;
use tern::engine::score::{score_doc, tokenize};
use tern::engine::segment::Segment;

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    p.push(format!("tern-features-{}-{}-{}", tag, std::process::id(), nanos));
    p
}

#[test]
fn memory_visibility_and_seq_ordering() {
    let dir = tmpdir("memvis");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    let s1 = eng.add_document(Doc::new("k", "alpha bravo alpha")).unwrap();
    let s2 = eng.add_document(Doc::new("k", "alpha alpha charlie")).unwrap();
    assert!(s2 > s1);
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].seq, s2);
    assert_eq!(hits[0].segment, 0);
    assert_eq!(hits[0].score, score_doc(2, tokenize("alpha alpha charlie").len() as u32));

    eng.flush().unwrap();
    let hits = eng.query("charlie").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].seq, s2);
    assert!(hits[0].segment > 0);

    eng.delete("k").unwrap();
    assert!(eng.query("alpha").unwrap().is_empty());
    let s3 = eng.add_document(Doc::new("k", "charlie delta")).unwrap();
    assert!(s3 > s2);
    assert!(eng.query("alpha").unwrap().is_empty());
    let hits = eng.query("charlie").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].seq, s3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bitmap_queries_never_touch_tombstone_counter() {
    let dir = tmpdir("bitmap");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    eng.add_document(Doc::new("k2", "alpha charlie")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k3", "alpha delta")).unwrap();
    eng.flush().unwrap();
    eng.delete("k2").unwrap();
    let before = eng.stats().tombstone_lookups;
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 2);
    assert!(!hits.iter().any(|h| h.key == "k2"));
    assert_eq!(eng.stats().tombstone_lookups, before);

    let mut bs = BitSet::from_ids(&[0, 1, 1, 130]);
    assert!(bs.get(130));
    assert_eq!(bs.count_ones(), 3);
    let bm = bs.clone().freeze();
    assert!(bm.snapshot().is_deleted(130));
    bs.set(200);
    assert!(!bm.is_deleted(200));
    let mut a = BitSet::from_ids(&[1]);
    a.or_assign(&bs);
    assert!(a.get(200));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn merge_drops_deleted_and_rebuilds_terms() {
    let dir = tmpdir("merge");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    eng.add_document(Doc::new("k2", "alpha charlie")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k1", "alpha delta")).unwrap();
    eng.flush().unwrap();
    eng.delete("k2").unwrap();
    let rep = eng.compact().unwrap();
    assert_eq!(rep.docs_in, 3);
    assert_eq!(rep.docs_out, 2);
    assert_eq!(rep.deleted_dropped, 1);
    assert!(eng.query("charlie").unwrap().is_empty());
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].key, "k1");
    assert_eq!(hits[0].seq, 3);

    let s1 = Arc::new(Segment::build(1, vec![("a".into(), 1, "alpha".into())]));
    let s2 = Arc::new(Segment::build(2, vec![("b".into(), 2, "bravo".into())]));
    let mut bitmaps = BTreeMap::new();
    let mut dead = BitSet::new();
    dead.set(0);
    bitmaps.insert(1, dead);
    let (merged, r) = merge_segments(&[s1, s2], &bitmaps, 9);
    assert_eq!(r.docs_out, 1);
    assert_eq!(r.deleted_docs, 1);
    assert!(merged.terms.get("alpha").is_none());
    assert_eq!(merged.docs[0].local_id, 0);
    let _ = std::fs::remove_dir_all(&dir);
}