//! Hidden grader suite for Tern (loaded into `tests/hidden.rs` by `make grade`).
//!
//! Each `#[test]` is one graded case. Case names are stable contract names:
//! `rt_*` (REQ-01), `bm_*` (REQ-02), `mg_*` (REQ-03) and `reg_*` (frozen
//! baseline). A feature patch is graded by running the whole suite; the pass
//! line is `all_pass=true`.

use std::collections::BTreeSet;
use std::sync::Arc;

use tern::engine::clock::{Clock, ManualClock};
use tern::engine::doc::Doc;
use tern::engine::error::TernError;
use tern::engine::gen::{generate_corpus, CORPUS_VOCAB};
use tern::engine::index::{Engine, Options};
use tern::engine::score::tokenize;
use tern::engine::segment::Segment;

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    p.push(format!(
        "tern-hidden-{}-{}-{}",
        tag,
        std::process::id(),
        nanos
    ));
    p
}

fn keys(hits: &[tern::Hit]) -> Vec<String> {
    hits.iter().map(|h| h.key.clone()).collect()
}

fn sorted_keys(hits: &[tern::Hit]) -> Vec<String> {
    let mut v = keys(hits);
    v.sort();
    v
}

// ---------------------------------------------------------------------------
// REQ-01: in-memory near-real-time visibility
// ---------------------------------------------------------------------------

#[test]
fn rt_written_doc_is_visible_without_flush() {
    let dir = tmpdir("visible");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo alpha"))
        .unwrap();
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 1, "written doc must be visible before flush");
    assert_eq!(hits[0].key, "k1");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_write_seq_is_strictly_increasing_and_used_as_visibility() {
    let dir = tmpdir("seq");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    let s1 = eng.add_document(Doc::new("k1", "alpha alpha")).unwrap();
    let s2 = eng
        .add_document(Doc::new("k1", "alpha bravo bravo"))
        .unwrap();
    let s3 = eng.add_document(Doc::new("k2", "alpha")).unwrap();
    assert!(s1 < s2 && s2 < s3, "write sequence must increase");
    let hits = eng.query("alpha").unwrap();
    let k1 = hits.iter().find(|h| h.key == "k1").unwrap();
    assert_eq!(k1.seq, s2, "newest version by write seq must win");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_duplicate_key_in_memory_returns_single_hit() {
    let dir = tmpdir("dedup");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("dup", "alpha charlie")).unwrap();
    eng.add_document(Doc::new("dup", "alpha alpha delta"))
        .unwrap();
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 1, "same key must not produce duplicate hits");
    assert_eq!(hits[0].seq, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_query_merges_memory_and_disk_with_dedup() {
    let dir = tmpdir("mergekv");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k1", "alpha alpha charlie"))
        .unwrap();
    eng.add_document(Doc::new("k2", "alpha delta")).unwrap();
    let hits = eng.query("alpha").unwrap();
    let ks = keys(&hits);
    assert_eq!(ks.len(), 2, "one hit per key: {:?}", ks);
    assert!(ks.contains(&"k1".to_string()) && ks.contains(&"k2".to_string()));
    let k1 = hits.iter().find(|h| h.key == "k1").unwrap();
    assert_eq!(k1.seq, 2, "memory version wins over disk version");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_old_segments_still_readable_after_switch() {
    let dir = tmpdir("oldseg");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("a", "alpha bravo")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("b", "alpha charlie")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("c", "alpha delta")).unwrap();
    let hits = eng.query("alpha").unwrap();
    let ks = sorted_keys(&hits);
    assert_eq!(
        ks,
        vec!["a", "b", "c"],
        "disk and memory layers must both be readable"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_delete_in_memory_hides_doc_immediately() {
    let dir = tmpdir("delmem");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("gone", "alpha bravo")).unwrap();
    let n = eng.delete("gone").unwrap();
    assert!(n >= 1, "delete must report at least one version");
    assert!(
        eng.query("alpha").unwrap().is_empty(),
        "deleted memory doc must be hidden"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_flush_switches_memory_layer_to_disk() {
    let dir = tmpdir("flushswitch");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    let r = eng.flush().unwrap();
    assert_eq!(r.docs_flushed, 1);
    let st = eng.stats();
    assert_eq!(st.disk_segments, 1);
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].segment, r.segment_id,
        "hit must come from the flushed disk segment"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_score_is_independent_of_layer() {
    let dir = tmpdir("score");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo alpha"))
        .unwrap();
    let mem = eng.query("alpha").unwrap();
    assert_eq!(mem.len(), 1);
    let expect = 2.0 / (1.0 + (3.0f64 + 1.0).ln());
    assert!((mem[0].score - expect).abs() < 1e-12, "score in memory");
    eng.flush().unwrap();
    let disk = eng.query("alpha").unwrap();
    assert_eq!(disk.len(), 1);
    assert!((disk[0].score - expect).abs() < 1e-12, "score after flush");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_empty_inputs_still_typed() {
    let dir = tmpdir("errs");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    assert!(matches!(
        eng.add_document(Doc::new("", "alpha")),
        Err(TernError::EmptyKey)
    ));
    assert!(matches!(eng.query(" ... "), Err(TernError::EmptyQuery)));
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// REQ-02: delete bitmap filtering
// ---------------------------------------------------------------------------

#[test]
fn bm_delete_hides_disk_doc_across_segments() {
    let dir = tmpdir("bmdel");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("a", "alpha bravo")).unwrap();
    eng.add_document(Doc::new("b", "alpha charlie")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("c", "alpha delta")).unwrap();
    eng.add_document(Doc::new("d", "alpha echo")).unwrap();
    eng.flush().unwrap();
    assert_eq!(eng.query("alpha").unwrap().len(), 4);
    eng.delete("b").unwrap();
    let ks = sorted_keys(&eng.query("alpha").unwrap());
    assert_eq!(ks, vec!["a", "c", "d"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bm_query_does_not_touch_tombstone_table() {
    // REQ-02: after the write is flushed, the query path reads the segment
    // delete bitmap. Stats exposes `tombstone_lookups`; the starter counts
    // one lookup per posting, a bitmap-filtered query performs none.
    let dir = tmpdir("bmlookup");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    for i in 0..32 {
        eng.add_document(Doc::new(format!("k{}", i), "alpha bravo charlie"))
            .unwrap();
    }
    eng.flush().unwrap();
    for i in 0..8 {
        eng.delete(&format!("k{}", i)).unwrap();
    }
    let before = eng.stats().tombstone_lookups;
    let hits = eng.query("alpha").unwrap();
    let after = eng.stats().tombstone_lookups;
    assert_eq!(hits.len(), 24, "deleted docs must be hidden");
    assert_eq!(
        after - before,
        0,
        "query must not consult the tombstone table"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bm_deleted_docs_hidden_on_every_term() {
    let dir = tmpdir("bmterms");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("a", "alpha bravo")).unwrap();
    eng.add_document(Doc::new("b", "alpha bravo")).unwrap();
    eng.flush().unwrap();
    eng.delete("a").unwrap();
    assert_eq!(eng.query("alpha").unwrap().len(), 1);
    assert_eq!(eng.query("bravo").unwrap().len(), 1);
    assert_eq!(eng.query("alpha bravo").unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
fn bm_delete_multiple_versions_of_one_key() {
    let dir = tmpdir("bmmulti");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k", "alpha one")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k", "alpha two")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k", "alpha three")).unwrap();
    eng.flush().unwrap();
    let n = eng.delete("k").unwrap();
    assert!(n >= 1);
    assert!(
        eng.query("alpha").unwrap().is_empty(),
        "all versions must be hidden"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bm_delete_nonexistent_key_is_noop() {
    let dir = tmpdir("bmnoop");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k", "alpha")).unwrap();
    eng.flush().unwrap();
    assert_eq!(eng.delete("nope").unwrap(), 0);
    assert_eq!(eng.query("alpha").unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bm_other_docs_in_same_segment_stay_readable() {
    let dir = tmpdir("bmstay");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("a", "alpha bravo")).unwrap();
    eng.add_document(Doc::new("b", "alpha alpha charlie"))
        .unwrap();
    eng.flush().unwrap();
    eng.delete("a").unwrap();
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].key, "b");
    assert_eq!(hits[0].score, 2.0 / (1.0 + (3.0f64 + 1.0).ln()));
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// REQ-03: merge-time tombstone cleanup and atomic segment-set swap
// ---------------------------------------------------------------------------

#[test]
fn mg_compact_drops_deleted_docs() {
    let dir = tmpdir("mgdrop");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("a", "alpha bravo")).unwrap();
    eng.add_document(Doc::new("b", "alpha charlie")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("c", "alpha delta")).unwrap();
    eng.add_document(Doc::new("d", "alpha echo")).unwrap();
    eng.flush().unwrap();
    eng.delete("b").unwrap();
    eng.delete("c").unwrap();
    let report = eng.compact().unwrap();
    assert_eq!(report.docs_out, 2, "merge must copy only the 2 live docs");
    assert!(
        report.deleted_dropped >= 2,
        "deleted docs dropped: {:?}",
        report.deleted_dropped
    );
    let ks = sorted_keys(&eng.query("alpha").unwrap());
    assert_eq!(ks, vec!["a", "d"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mg_deleted_docs_do_not_resurrect_after_merge() {
    let dir = tmpdir("mgresurrect");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("dead", "alpha bravo")).unwrap();
    eng.add_document(Doc::new("dead2", "alpha bravo")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("live", "alpha charlie")).unwrap();
    eng.flush().unwrap();
    eng.delete("dead").unwrap();
    eng.delete("dead2").unwrap();
    let report = eng.compact().unwrap();
    assert_eq!(report.docs_out, 1, "merge must rebuild from live docs only");
    assert!(report.deleted_dropped >= 2);
    assert_eq!(eng.query("alpha").unwrap().len(), 1);
    assert_eq!(eng.query("alpha").unwrap()[0].key, "live");
    assert_eq!(
        eng.query("bravo").unwrap().len(),
        0,
        "dead doc term must be gone"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mg_compact_keeps_one_hit_per_key() {
    let dir = tmpdir("mgdup");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k", "alpha one")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k", "alpha two")).unwrap();
    eng.flush().unwrap();
    eng.compact().unwrap();
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 1, "same key merged versions must dedup");
    assert_eq!(hits[0].seq, 2, "newest version survives");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mg_delete_during_merge_is_not_lost() {
    let dir = tmpdir("mgmid");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("a", "alpha bravo")).unwrap();
    eng.add_document(Doc::new("b", "alpha charlie")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("c", "alpha delta")).unwrap();
    eng.flush().unwrap();
    // A delete committed before compaction must not come back in the merge.
    eng.delete("b").unwrap();
    eng.compact().unwrap();
    let ks = sorted_keys(&eng.query("alpha").unwrap());
    assert!(
        !ks.contains(&"b".to_string()),
        "merged set resurrected deleted key b"
    );
    assert_eq!(ks, vec!["a", "c"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mg_concurrent_queries_see_old_or_new_set_only() {
    let dir = tmpdir("mgconcurrent");
    let eng = Arc::new(Engine::open(&dir, Options::default()).unwrap());
    for i in 0..8 {
        eng.add_document(Doc::new(format!("k{}", i), "alpha bravo"))
            .unwrap();
    }
    eng.flush().unwrap();
    for i in 8..16 {
        eng.add_document(Doc::new(format!("k{}", i), "alpha bravo"))
            .unwrap();
    }
    eng.flush().unwrap();
    eng.delete("k0").unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let e = Arc::clone(&eng);
        let s = Arc::clone(&stop);
        handles.push(std::thread::spawn(move || {
            let mut results: BTreeSet<usize> = BTreeSet::new();
            while !s.load(std::sync::atomic::Ordering::SeqCst) {
                let hits = e.query("alpha").unwrap();
                results.insert(hits.len());
            }
            results
        }));
    }
    let compactor = {
        let e = Arc::clone(&eng);
        std::thread::spawn(move || {
            for _ in 0..20 {
                e.compact().unwrap();
            }
        })
    };
    compactor.join().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(60));
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut all: BTreeSet<usize> = BTreeSet::new();
    for h in handles {
        for n in h.join().unwrap() {
            all.insert(n);
        }
    }
    // Only the 15 live docs or the 16 pre-delete docs may be observed.
    for n in &all {
        assert!(
            *n == 15 || *n == 16,
            "mixed segment set observed: {} hits",
            n
        );
    }
    assert!(
        all.contains(&15),
        "post-merge view (15 live docs) was never observed"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mg_merge_keeps_bitmap_consistent() {
    let dir = tmpdir("mgbitmap");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("a", "alpha bravo")).unwrap();
    eng.add_document(Doc::new("b", "alpha charlie")).unwrap();
    eng.flush().unwrap();
    eng.delete("a").unwrap();
    eng.compact().unwrap();
    eng.add_document(Doc::new("c", "alpha delta")).unwrap();
    eng.flush().unwrap();
    eng.delete("c").unwrap();
    let ks = sorted_keys(&eng.query("alpha").unwrap());
    assert_eq!(
        ks,
        vec!["b"],
        "bitmap must keep working after the segment set was swapped"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mg_delete_racing_compaction_is_never_resurrected() {
    let dir = tmpdir("mgrace");
    let eng = Arc::new(Engine::open(&dir, Options::default()).unwrap());
    for i in 0..200 {
        eng.add_document(Doc::new(
            format!("r{}", i),
            "alpha bravo charlie delta echo foxtrot",
        ))
        .unwrap();
    }
    eng.flush().unwrap();
    for i in 200..400 {
        eng.add_document(Doc::new(
            format!("r{}", i),
            "alpha bravo charlie delta echo foxtrot",
        ))
        .unwrap();
    }
    eng.flush().unwrap();
    // Start a compaction and delete a slice of keys while it is running.
    let e2 = Arc::clone(&eng);
    let compactor = std::thread::spawn(move || {
        e2.compact().unwrap();
    });
    for i in 0..50 {
        eng.delete(&format!("r{}", i)).unwrap();
    }
    compactor.join().unwrap();
    let hits = eng.query("alpha").unwrap();
    let ks = keys(&hits);
    for i in 0..50 {
        assert!(
            !ks.contains(&format!("r{}", i)),
            "key r{} resurrected after racing merge",
            i
        );
    }
    assert_eq!(ks.len(), 350, "only the 350 live keys may remain");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Frozen baseline regression
// ---------------------------------------------------------------------------

#[test]
fn reg_corpus_and_baseline_scores() {
    let docs = generate_corpus(18, 40);
    let dir = tmpdir("corpus");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    for d in &docs {
        eng.add_document(d.clone()).unwrap();
    }
    let hits = eng.query("alpha").unwrap();
    assert!(!hits.is_empty(), "corpus must contain alpha");
    for h in &hits {
        let body = &docs.iter().find(|d| d.key == h.key).unwrap().body;
        let tf = tokenize(body).iter().filter(|t| *t == "alpha").count() as u32;
        let len = tokenize(body).len() as u32;
        let expect = tf as f64 / (1.0 + (len as f64 + 1.0).ln());
        assert!(
            (h.score - expect).abs() < 1e-12,
            "baseline score drift for {}",
            h.key
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reg_score_range_and_ordering_are_frozen() {
    let dir = tmpdir("scores2");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("a", "alpha")).unwrap();
    eng.add_document(Doc::new("b", "alpha alpha")).unwrap();
    eng.flush().unwrap();
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 2);
    assert!(hits[0].score >= hits[1].score, "hits sorted by score");
    assert_eq!(hits[0].key, "b", "higher tf must rank first");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reg_multi_term_query_needs_all_terms() {
    let dir = tmpdir("multiterm");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("a", "alpha bravo")).unwrap();
    eng.add_document(Doc::new("b", "alpha charlie")).unwrap();
    eng.flush().unwrap();
    let hits = eng.query("alpha bravo").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].key, "a");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reg_tokenizer_and_segment_format_unchanged() {
    assert_eq!(
        tokenize("Hello, WORLD! alpha-beta"),
        vec!["hello", "world", "alpha", "beta"]
    );
    let seg = Segment::build(3, vec![("k".into(), 1, "alpha bravo".into())]);
    let bytes = seg.encode();
    let back = Segment::decode(&bytes).unwrap();
    assert_eq!(back.docs.len(), 1);
    assert_eq!(back.terms.get("alpha"), Some(&vec![(0u32, 1u32)]));
    let mut bad = bytes.clone();
    let n = bad.len();
    bad[n - 1] ^= 0xff;
    assert!(matches!(
        Segment::decode(&bad),
        Err(TernError::CorruptSegment(_))
    ));
}

#[test]
fn reg_clock_rng_injectable_determinism() {
    let c = ManualClock::new(5);
    c.advance(7);
    assert_eq!(c.now_nanos(), 12);
    let dir = tmpdir("clock");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    let _clock = eng.clock();
    assert_eq!(CORPUS_VOCAB.len(), 12);
    let _ = std::fs::remove_dir_all(&dir);
}
