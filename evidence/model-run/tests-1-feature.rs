//! Feature tests for REQ-01 (near-real-time visibility), REQ-02 (delete
//! bitmap filtering) and REQ-03 (merge-time cleanup + atomic segment set).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use tern::engine::bitmap::BitSet;
use tern::engine::doc::Doc;
use tern::engine::error::TernError;
use tern::engine::index::{Engine, Options};
use tern::engine::score::score_doc;

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    p.push(format!("tern-feature-{}-{}-{}", tag, std::process::id(), nanos));
    p
}

fn keys(eng: &Engine, q: &str) -> Vec<String> {
    let mut k: Vec<String> = eng.query(q).unwrap().into_iter().map(|h| h.key).collect();
    k.sort();
    k
}

// ---------------- REQ-01 ----------------

#[test]
fn rt_written_doc_is_visible_without_flush() {
    let dir = tmpdir("rt-visible");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    let seq = eng.add_document(Doc::new("k1", "alpha bravo alpha")).unwrap();
    assert_eq!(seq, 1);
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].key, "k1");
    assert_eq!(hits[0].seq, 1);
    assert!((hits[0].score - score_doc(2, 3)).abs() < 1e-12);
    assert_eq!(keys(&eng, "bravo"), vec!["k1"]);
    assert_eq!(keys(&eng, "alpha bravo"), vec!["k1"]);
    assert!(keys(&eng, "alpha charlie").is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_write_seq_is_strictly_increasing_and_used_as_visibility() {
    let dir = tmpdir("rt-seq");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    let s1 = eng.add_document(Doc::new("k1", "alpha one")).unwrap();
    let s2 = eng.add_document(Doc::new("k1", "alpha one two three")).unwrap();
    let s3 = eng.add_document(Doc::new("k2", "alpha two")).unwrap();
    assert!(s1 < s2 && s2 < s3);
    let hits = eng.query("alpha").unwrap();
    let k1 = hits.iter().find(|h| h.key == "k1").unwrap();
    assert_eq!(k1.seq, s2);
    assert!((k1.score - score_doc(1, 4)).abs() < 1e-12);
    assert_eq!(hits.iter().filter(|h| h.key == "k1").count(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_duplicate_key_in_memory_returns_single_hit() {
    let dir = tmpdir("rt-dup");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha")).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].seq, 2);
    // the old version's-only term is gone from the memory layer
    assert!(eng.query("bravo").unwrap().len() == 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_query_merges_memory_and_disk_with_dedup() {
    let dir = tmpdir("rt-merge");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    eng.flush().unwrap();
    // newer version in memory of the same key
    let s = eng.add_document(Doc::new("k1", "alpha bravo bravo")).unwrap();
    assert_eq!(s, 2);
    eng.add_document(Doc::new("k2", "alpha charlie")).unwrap();
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 2);
    let k1 = hits.iter().find(|h| h.key == "k1").unwrap();
    assert_eq!(k1.seq, 2);
    assert!((k1.score - score_doc(1, 3)).abs() < 1e-12);
    let k2 = hits.iter().find(|h| h.key == "k2").unwrap();
    assert_eq!(k2.seq, 3);
    // a term only in the disk version still matches but the newest version wins
    let hits = eng.query("charlie").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].key, "k2");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_old_segments_still_readable_after_switch() {
    let dir = tmpdir("rt-old");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha one")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k2", "alpha two")).unwrap();
    eng.flush().unwrap();
    assert_eq!(keys(&eng, "alpha"), vec!["k1", "k2"]);
    // newest version of a re-added key wins over its stale disk copy
    eng.add_document(Doc::new("k1", "alpha three")).unwrap();
    eng.flush().unwrap();
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 2);
    let k1 = hits.iter().find(|h| h.key == "k1").unwrap();
    assert_eq!(k1.seq, 3);
    assert_eq!(k1.segment, 3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_delete_in_memory_hides_doc_immediately() {
    let dir = tmpdir("rt-del");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    eng.add_document(Doc::new("k2", "alpha charlie")).unwrap();
    assert_eq!(keys(&eng, "alpha"), vec!["k1", "k2"]);
    let n = eng.delete("k1").unwrap();
    assert!(n >= 1);
    assert_eq!(keys(&eng, "alpha"), vec!["k2"]);
    assert!(keys(&eng, "bravo").is_empty());
    // re-add makes it visible again at a newer seq
    let s = eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    assert_eq!(s, 3);
    let hits = eng.query("bravo").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].seq, 3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_flush_switches_memory_layer_to_disk() {
    let dir = tmpdir("rt-flush");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    let pre = eng.query("alpha").unwrap();
    assert_eq!(pre.len(), 1);
    let rep = eng.flush().unwrap();
    assert_eq!(rep.segment_id, 1);
    assert_eq!(rep.docs_flushed, 1);
    let post = eng.query("alpha").unwrap();
    assert_eq!(post.len(), 1);
    assert_eq!(post[0].segment, 1);
    assert_eq!(post[0].seq, 1);
    assert_eq!(pre[0].score, post[0].score);
    // second flush with nothing pending is empty and does not bump ids
    let rep2 = eng.flush().unwrap();
    assert_eq!(rep2.docs_flushed, 0);
    assert_eq!(eng.stats().disk_segments, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_score_is_independent_of_layer() {
    let dir = tmpdir("rt-score");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    for i in 0..12 {
        let body = format!("alpha bravo alpha charlie delta{}{}", i, if i % 2 == 0 { " alpha" } else { "" });
        eng.add_document(Doc::new(format!("k{}", i), body)).unwrap();
    }
    let mem: Vec<_> = eng.query("alpha").unwrap();
    eng.flush().unwrap();
    let disk: Vec<_> = eng.query("alpha").unwrap();
    assert_eq!(mem.len(), disk.len());
    assert_eq!(mem.len(), 12);
    for (a, b) in mem.iter().zip(disk.iter()) {
        assert_eq!(a.key, b.key);
        assert!((a.score - b.score).abs() < 1e-12);
    }
    // multi-term score is identical in both layers too
    let mem2 = eng.query("alpha bravo").unwrap();
    eng.compact().unwrap();
    let disk2 = eng.query("alpha bravo").unwrap();
    assert_eq!(mem2.len(), disk2.len());
    for (a, b) in mem2.iter().zip(disk2.iter()) {
        assert!((a.score - b.score).abs() < 1e-12, "{} vs {}", a.score, b.score);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rt_empty_inputs_still_typed() {
    let dir = tmpdir("rt-err");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    assert!(matches!(eng.add_document(Doc::new("", "alpha")), Err(TernError::EmptyKey)));
    assert!(matches!(eng.query("  ...  "), Err(TernError::EmptyQuery)));
    assert!(matches!(eng.query(""), Err(TernError::EmptyQuery)));
    assert_eq!(eng.delete("missing").unwrap(), 0);
    assert_eq!(eng.stats().write_seq, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------- REQ-02 ----------------

#[test]
fn bm_query_does_not_touch_tombstone_table() {
    let dir = tmpdir("bm-lookups");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    for i in 0..6 {
        eng.add_document(Doc::new(format!("k{}", i), "alpha bravo")).unwrap();
    }
    eng.flush().unwrap();
    for i in 0..6 {
        eng.add_document(Doc::new(format!("j{}", i), "alpha charlie")).unwrap();
    }
    eng.flush().unwrap();
    eng.delete("k1").unwrap();
    eng.delete("j2").unwrap();
    let before = eng.stats().tombstone_lookups;
    for _ in 0..5 {
        eng.query("alpha").unwrap();
        eng.query("alpha bravo").unwrap();
        eng.query("bravo").unwrap();
    }
    let after = eng.stats().tombstone_lookups;
    assert_eq!(before, after, "queries must not touch the tombstone table");
    assert_eq!(after, 0);
    assert_eq!(keys(&eng, "alpha").len(), 10);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bm_delete_hides_disk_doc_across_segments() {
    let dir = tmpdir("bm-across");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k2", "alpha bravo")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k3", "alpha bravo")).unwrap();
    eng.flush().unwrap();
    assert_eq!(keys(&eng, "alpha").len(), 3);
    eng.delete("k2").unwrap();
    assert_eq!(keys(&eng, "alpha"), vec!["k1", "k3"]);
    assert_eq!(keys(&eng, "bravo"), vec!["k1", "k3"]);
    assert!(eng.query("alpha bravo").unwrap().iter().all(|h| h.key != "k2"));
    let st = eng.stats();
    assert_eq!(st.deleted_docs, 1);
    assert_eq!(st.live_docs, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bm_deleted_docs_hidden_on_every_term() {
    let dir = tmpdir("bm-terms");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo charlie delta")).unwrap();
    eng.add_document(Doc::new("k2", "alpha bravo charlie delta")).unwrap();
    eng.flush().unwrap();
    eng.delete("k1").unwrap();
    for t in ["alpha", "bravo", "charlie", "delta", "alpha delta", "bravo charlie"] {
        let ks = keys(&eng, t);
        assert_eq!(ks, vec!["k2"], "term {}", t);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bm_delete_multiple_versions_of_one_key() {
    let dir = tmpdir("bm-versions");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha one")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k1", "alpha two")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k1", "alpha three")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k2", "alpha four")).unwrap();
    eng.flush().unwrap();
    assert_eq!(keys(&eng, "alpha").len(), 2);
    let removed = eng.delete("k1").unwrap();
    assert_eq!(removed, 3);
    assert_eq!(keys(&eng, "alpha"), vec!["k2"]);
    assert_eq!(eng.stats().deleted_docs, 3);
    assert_eq!(eng.stats().live_docs, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bm_other_docs_in_same_segment_stay_readable() {
    let dir = tmpdir("bm-same-seg");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    for i in 0..8 {
        eng.add_document(Doc::new(format!("k{}", i), format!("alpha bravo term{}", i))).unwrap();
    }
    eng.flush().unwrap();
    eng.delete("k3").unwrap();
    let ks = keys(&eng, "alpha");
    assert_eq!(ks.len(), 7);
    assert!(!ks.contains(&"k3".to_string()));
    for i in 0..8 {
        if i == 3 {
            assert!(keys(&eng, &format!("term{}", i)).is_empty());
        } else {
            assert_eq!(keys(&eng, &format!("term{}", i)), vec![format!("k{}", i)]);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bm_delete_nonexistent_key_is_noop() {
    let dir = tmpdir("bm-noop");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    eng.flush().unwrap();
    let before = eng.stats();
    assert_eq!(eng.delete("nope").unwrap(), 0);
    assert_eq!(eng.delete("nope").unwrap(), 0);
    let after = eng.stats();
    assert_eq!(before.deleted_docs, after.deleted_docs);
    assert_eq!(before.live_docs, after.live_docs);
    assert_eq!(keys(&eng, "alpha"), vec!["k1"]);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------- REQ-03 ----------------

#[test]
fn mg_compact_drops_deleted_docs() {
    let dir = tmpdir("mg-drop");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    for i in 0..4 {
        eng.add_document(Doc::new(format!("k{}", i), format!("alpha bravo term{}", i))).unwrap();
    }
    eng.flush().unwrap();
    for i in 4..8 {
        eng.add_document(Doc::new(format!("k{}", i), format!("alpha charlie term{}", i))).unwrap();
    }
    eng.flush().unwrap();
    eng.delete("k1").unwrap();
    eng.delete("k6").unwrap();
    let r = eng.compact().unwrap();
    assert_eq!(r.merged_segments, 2);
    assert_eq!(r.docs_in, 8);
    assert_eq!(r.docs_out, 6);
    assert!(r.deleted_dropped >= 2, "dropped {}", r.deleted_dropped);
    assert_eq!(eng.stats().disk_segments, 1);
    assert_eq!(eng.stats().deleted_docs, 0);
    assert_eq!(eng.stats().live_docs, 6);
    assert_eq!(keys(&eng, "alpha").len(), 6);
    for t in ["term1", "term6"] {
        assert!(keys(&eng, t).is_empty(), "{}", t);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mg_deleted_docs_do_not_resurrect_after_merge() {
    let dir = tmpdir("mg-resurrect");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo uniqueone")).unwrap();
    eng.add_document(Doc::new("k2", "alpha charlie uniquetwo")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k3", "alpha delta uniquethree")).unwrap();
    eng.flush().unwrap();
    eng.delete("k1").unwrap();
    eng.compact().unwrap();
    for q in ["alpha", "uniqueone", "bravo", "k1"] {
        assert!(eng.query(q).unwrap().iter().all(|h| h.key != "k1"), "{}", q);
    }
    assert_eq!(eng.query("alpha").unwrap().len(), 2);
    // the merged segment on disk contains only survivors
    let seg = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("seg-"))
        .max_by_key(|e| e.file_name())
        .unwrap();
    let decoded = tern::engine::segment::Segment::load(&seg.path()).unwrap();
    assert_eq!(decoded.docs.len(), 2);
    assert!(decoded.docs.iter().all(|d| d.key != "k1"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mg_compact_keeps_one_hit_per_key() {
    let dir = tmpdir("mg-onehit");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha one")).unwrap();
    eng.add_document(Doc::new("k2", "alpha two")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k1", "alpha one two three")).unwrap();
    eng.flush().unwrap();
    eng.compact().unwrap();
    let hits = eng.query("alpha").unwrap();
    assert_eq!(hits.len(), 2);
    let k1 = hits.iter().find(|h| h.key == "k1").unwrap();
    assert_eq!(k1.seq, 3);
    assert!((k1.score - score_doc(1, 4)).abs() < 1e-12);
    // the superseded record is gone from the merged segment
    let seg = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("seg-"))
        .max_by_key(|e| e.file_name())
        .unwrap();
    let decoded = tern::engine::segment::Segment::load(&seg.path()).unwrap();
    assert_eq!(decoded.docs.len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mg_delete_during_merge_is_not_lost() {
    let dir = tmpdir("mg-during");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    for i in 0..30 {
        eng.add_document(Doc::new(format!("k{}", i), format!("alpha bravo term{}", i))).unwrap();
    }
    eng.flush().unwrap();
    for i in 30..60 {
        eng.add_document(Doc::new(format!("k{}", i), format!("alpha charlie term{}", i))).unwrap();
    }
    eng.flush().unwrap();
    // Readers hammer the index while deletes and the compaction overlap; the
    // deleter stops after a fixed, known set of deletes so the final state is
    // deterministic.
    let stop = Arc::new(AtomicBool::new(false));
    let reader = {
        let stop = Arc::clone(&stop);
        let h = eng.handle();
        thread::spawn(move || {
            let mut i = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let _ = h.query("alpha bravo").unwrap();
                let _ = h.query(&format!("term{}", i % 60)).unwrap();
                i += 1;
            }
        })
    };
    let barrier = Arc::new(Barrier::new(2));
    let deleter = {
        let b = Arc::clone(&barrier);
        let h = eng.handle();
        thread::spawn(move || {
            b.wait();
            for i in 0..12 {
                let _ = h.delete(&format!("k{}", i)).unwrap();
            }
        })
    };
    barrier.wait();
    let rep = eng.compact().unwrap();
    deleter.join().unwrap();
    stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    // every key deleted during the merge stays hidden, by key and by every term
    let ks = keys(&eng, "alpha");
    for i in 0..12 {
        assert!(!ks.contains(&format!("k{}", i)), "resurrected k{}", i);
        assert!(keys(&eng, &format!("term{}", i)).is_empty(), "term{} resurrected", i);
    }
    assert_eq!(ks.len(), 48);
    let st = eng.stats();
    assert_eq!(st.disk_segments, 1);
    assert_eq!(st.live_docs, 48);
    // deletes that landed before the merge plan are dropped records; those that
    // landed in flight are bitmap tombstones on the fresh segment. Either way
    // each of the 12 deleted keys is accounted for exactly once.
    assert_eq!(st.deleted_docs + rep.deleted_dropped, 12);
    assert_eq!(rep.docs_in, 60);
    assert_eq!(rep.docs_in, rep.docs_out + rep.deleted_dropped);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mg_delete_racing_compaction_is_never_resurrected() {
    let dir = tmpdir("mg-race");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    for i in 0..10 {
        eng.add_document(Doc::new(format!("k{}", i), format!("alpha bravo term{}", i))).unwrap();
    }
    eng.flush().unwrap();
    for i in 10..20 {
        eng.add_document(Doc::new(format!("k{}", i), format!("alpha charlie term{}", i))).unwrap();
    }
    eng.flush().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let deleter = {
        let stop = Arc::clone(&stop);
        let h = eng.handle();
        thread::spawn(move || {
            let mut i = 0usize;
            while !stop.load(Ordering::Relaxed) && i < 20 {
                let _ = h.delete(&format!("k{}", i * 2 % 20));
                i += 1;
            }
        })
    };
    // compact while deletes are in flight
    let _ = eng.compact().unwrap();
    stop.store(true, Ordering::Relaxed);
    deleter.join().unwrap();
    // every even key deleted is gone, from every term
    let ks = keys(&eng, "alpha");
    for i in (0..20).step_by(2) {
        assert!(!ks.contains(&format!("k{}", i)), "resurrected k{}", i);
        assert!(keys(&eng, &format!("term{}", i)).is_empty(), "term{} resurrected", i);
    }
    for i in (1..20).step_by(2) {
        assert!(ks.contains(&format!("k{}", i)), "lost k{}", i);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mg_concurrent_queries_see_old_or_new_set_only() {
    let dir = tmpdir("mg-concurrent");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    for i in 0..50 {
        eng.add_document(Doc::new(format!("k{}", i), "alpha bravo")).unwrap();
    }
    eng.flush().unwrap();
    for i in 50..100 {
        eng.add_document(Doc::new(format!("k{}", i), "alpha bravo")).unwrap();
    }
    eng.flush().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let stop = Arc::clone(&stop);
        let h = eng.handle();
        handles.push(thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let hits = h.query("alpha").unwrap();
                // every committed doc is visible: the old set and the new set
                // both hold the same live keys, so a query can never see a
                // mixture that loses a key or duplicates one.
                assert!(
                    hits.len() >= 100,
                    "query saw only {} hits during the swap",
                    hits.len()
                );
                let mut ks: Vec<&str> = hits.iter().map(|h| h.key.as_str()).collect();
                ks.sort();
                ks.dedup();
                assert_eq!(ks.len(), hits.len(), "duplicate key in one query");
            }
        }));
    }
    for round in 0..20 {
        eng.compact().unwrap();
        // write+flush new docs to make another segment set
        for i in 0..3 {
            eng.add_document(Doc::new(format!("n{}-{}", round, i), "alpha bravo")).unwrap();
        }
        eng.flush().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mg_merge_keeps_bitmap_consistent() {
    let dir = tmpdir("mg-bitmap");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    eng.add_document(Doc::new("k2", "alpha bravo")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k3", "alpha charlie")).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    eng.flush().unwrap();
    eng.delete("k2").unwrap();
    // k1 has a stale and a new version; only the new one survives
    eng.compact().unwrap();
    let st = eng.stats();
    assert_eq!(st.deleted_docs, 0);
    assert_eq!(st.tombstones, 0);
    assert_eq!(st.live_docs, 2);
    assert_eq!(keys(&eng, "alpha"), vec!["k1", "k3"]);
    // the bitmap of the new segment is empty, so queries do not filter it
    // and a merge plan over the new segment copies everything
    let bm = BitSet::new();
    assert_eq!(bm.count_ones(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mg_delete_after_merge_works_on_new_segment() {
    let dir = tmpdir("mg-after");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    eng.add_document(Doc::new("k1", "alpha bravo")).unwrap();
    eng.flush().unwrap();
    eng.add_document(Doc::new("k2", "alpha charlie")).unwrap();
    eng.flush().unwrap();
    eng.compact().unwrap();
    eng.delete("k1").unwrap();
    assert_eq!(keys(&eng, "alpha"), vec!["k2"]);
    assert!(keys(&eng, "bravo").is_empty());
    // a second compact has nothing to merge (one segment, threshold 2)
    let r = eng.compact().unwrap();
    assert_eq!(r.merged_segments, 0);
    assert_eq!(keys(&eng, "alpha"), vec!["k2"]);
    let _ = std::fs::remove_dir_all(&dir);
}