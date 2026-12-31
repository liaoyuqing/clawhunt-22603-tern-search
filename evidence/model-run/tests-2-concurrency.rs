use std::sync::Arc;
use std::thread;

use tern::engine::doc::Doc;
use tern::engine::index::{Engine, Options};

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    p.push(format!("tern-conc-{}-{}-{}", tag, std::process::id(), nanos));
    p
}

#[test]
fn concurrent_queries_see_old_or_new_set() {
    let dir = tmpdir("swap");
    let eng = Engine::open(&dir, Options::default()).unwrap();
    for i in 0..8 {
        eng.add_document(Doc::new(format!("k{}", i), "alpha bravo")).unwrap();
        eng.flush().unwrap();
    }
    let h = Arc::new(eng.handle());
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let h = Arc::clone(&h);
        let stop = Arc::clone(&stop);
        readers.push(thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let hits = h.query("alpha").unwrap();
                assert!(hits.len() == 8 || hits.is_empty(), "mixed or partial view: {}", hits.len());
            }
        }));
    }
    for _ in 0..10 {
        eng.compact().unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    for r in readers {
        r.join().unwrap();
    }
    assert_eq!(eng.query("alpha").unwrap().len(), 8);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn delete_while_compacting_wins() {
    let dir = tmpdir("race");
    let eng = Arc::new(Engine::open(&dir, Options::default()).unwrap());
    for i in 0..20 {
        eng.add_document(Doc::new(format!("k{}", i), "alpha")).unwrap();
        eng.flush().unwrap();
    }
    let e2 = Arc::clone(&eng);
    let t = thread::spawn(move || {
        e2.delete("k3").unwrap();
    });
    eng.compact().unwrap();
    t.join().unwrap();
    let hits = eng.query("alpha").unwrap();
    assert!(!hits.iter().any(|h| h.key == "k3"));
    assert_eq!(hits.len(), 19);
    let _ = std::fs::remove_dir_all(&dir);
}
