//! Tokenisation, scoring and result shaping shared by every layer.
//!
//! The scoring function is part of the frozen baseline behaviour: a feature
//! patch must not change the relevance score of a legal query.

use crate::engine::hit::Hit;

/// Lower-case alphanumeric tokenisation.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Relevance of one document: matched term frequency over a length penalty.
///
/// The formula only depends on the document, never on corpus statistics, so
/// the score of a document does not change when the index is flushed or
/// merged.
pub fn score_doc(tf_total: u32, doc_len: u32) -> f64 {
    if tf_total == 0 {
        return 0.0;
    }
    (tf_total as f64) / (1.0 + ((doc_len as f64) + 1.0).ln())
}

/// Keep the newest version of every key.
pub fn dedup_by_key(hits: Vec<Hit>) -> Vec<Hit> {
    let mut best: Vec<Hit> = Vec::new();
    for hit in hits {
        match best.iter_mut().find(|x| x.key == hit.key) {
            Some(slot) => {
                if hit.seq > slot.seq {
                    *slot = hit;
                }
            }
            None => best.push(hit),
        }
    }
    best
}

/// Order results by score, then by write sequence, then by key.
pub fn sort_hits(hits: &mut [Hit]) {
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(b.seq.cmp(&a.seq))
            .then(a.key.cmp(&b.key))
    });
}
