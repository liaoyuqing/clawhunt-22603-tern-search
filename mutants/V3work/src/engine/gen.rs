//! Synthetic corpus generator.
//!
//! Every document, term and deletion sequence in this task is generated from
//! a seed. No real web crawl, no user query log, no credential is involved.

use crate::engine::clock::SharedRng;
use crate::engine::doc::Doc;

/// Fixed vocabulary of the synthetic corpus.
pub const CORPUS_VOCAB: [&str; 12] = [
    "alpha",
    "bravo",
    "charlie",
    "delta",
    "echo",
    "foxtrot",
    "golf",
    "hotel",
    "india",
    "juliett",
    "kilo",
    "lima",
];

/// Build a deterministic synthetic corpus of `docs` documents.
pub fn generate_corpus(seed: u64, docs: usize) -> Vec<Doc> {
    let rng = SharedRng::new(seed);
    let mut out = Vec::with_capacity(docs);
    for i in 0..docs {
        let len = 8 + (rng.next_u64() % 17) as usize;
        let mut body = String::new();
        for j in 0..len {
            let word = CORPUS_VOCAB[(rng.next_u64() % CORPUS_VOCAB.len() as u64) as usize];
            if j > 0 {
                body.push(' ');
            }
            body.push_str(word);
        }
        out.push(Doc::new(format!("doc-{:06}", i), body));
    }
    out
}
