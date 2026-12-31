//! On-disk segment format and the in-memory representation of a segment.
//!
//! A segment is a flat file of records, encoding the version the engine
//! writes and reads:
//!
//! ```text
//! magic      : 8 bytes  = "TERNSEG1"
//! doc_count  : u32      number of live doc records
//! postings   : u32      number of (term, doc) posting entries
//! docs       : u64 + u32 + len? body   one per doc: key, body_len, body bytes
//! terms      : one per distinct token: term_len, term bytes, posting_count,
//!              then posting_count x (doc_local_id u32, tf u32)
//! checksum   : u64      FNV-1a 64 over every byte before it
//! ```
//!
//! The format is frozen: a feature patch must not change it. The checksum is
//! computed locally (no external crate is required); the dependency on the
//! vendored checksum crate lives only in the public smoke test.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::engine::error::{TernError, TernResult};
use crate::engine::score::tokenize;

pub const MAGIC: &[u8; 8] = b"TERNSEG1";
pub const TERM_RECORD_LIMIT: usize = 4096;

/// One document inside a segment.
#[derive(Clone, Debug)]
pub struct SegDoc {
    /// Segment-local document id, dense from zero.
    pub local_id: u32,
    /// Document key (unique across the index).
    pub key: String,
    /// Write sequence number of this document version.
    pub seq: u64,
    pub body: String,
}

/// A loaded segment.
#[derive(Clone, Debug, Default)]
pub struct Segment {
    /// Global segment id, assigned by the engine.
    pub id: u64,
    /// Documents in local-id order.
    pub docs: Vec<SegDoc>,
    /// Term -> postings, postings sorted by local id.
    pub terms: BTreeMap<String, Vec<(u32, u32)>>,
}

impl Segment {
    /// Build a segment from documents in order; local ids are dense.
    pub fn build(id: u64, docs: Vec<(String, u64, String)>) -> Segment {
        let mut seg = Segment {
            id,
            docs: Vec::with_capacity(docs.len()),
            terms: BTreeMap::new(),
        };
        for (idx, (key, seq, body)) in docs.into_iter().enumerate() {
            let local_id = idx as u32;
            let tokens = tokenize(&body);
            for tok in &tokens {
                let postings = seg.terms.entry(tok.clone()).or_default();
                match postings.last_mut() {
                    Some(last) if last.0 == local_id => last.1 += 1,
                    _ => postings.push((local_id, 1)),
                }
            }
            seg.docs.push(SegDoc {
                local_id,
                key,
                seq,
                body,
            });
        }
        seg
    }

    /// Number of documents in the segment.
    pub fn doc_count(&self) -> usize {
        self.docs.len()
    }

    /// Encode the segment into the frozen binary form.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(self.docs.len() as u32).to_le_bytes());
        let total_postings: u32 = self.terms.values().map(|v| v.len() as u32).sum();
        out.extend_from_slice(&total_postings.to_le_bytes());
        for d in &self.docs {
            out.extend_from_slice(&(d.key.len() as u64).to_le_bytes());
            out.extend_from_slice(d.key.as_bytes());
            out.extend_from_slice(&(d.body.len() as u32).to_le_bytes());
            out.extend_from_slice(d.body.as_bytes());
        }
        out.extend_from_slice(&(self.terms.len() as u32).to_le_bytes());
        for (term, postings) in &self.terms {
            out.extend_from_slice(&(term.len() as u32).to_le_bytes());
            out.extend_from_slice(term.as_bytes());
            out.extend_from_slice(&(postings.len() as u32).to_le_bytes());
            for (doc, tf) in postings {
                out.extend_from_slice(&doc.to_le_bytes());
                out.extend_from_slice(&tf.to_le_bytes());
            }
        }
        let checksum = fnv1a64(&out);
        out.extend_from_slice(&checksum.to_le_bytes());
        out
    }

    /// Decode a segment from the frozen binary form.
    pub fn decode(bytes: &[u8]) -> TernResult<Segment> {
        fn take<'a>(b: &'a [u8], at: &mut usize, n: usize) -> TernResult<&'a [u8]> {
            if *at + n > b.len() {
                return Err(TernError::CorruptSegment("truncated segment".into()));
            }
            let s = &b[*at..*at + n];
            *at += n;
            Ok(s)
        }
        if bytes.len() < 8 + 4 + 4 + 8 {
            return Err(TernError::CorruptSegment("segment too short".into()));
        }
        let body_len = bytes.len() - 8;
        let expect = fnv1a64(&bytes[..body_len]);
        let stored = u64::from_le_bytes(bytes[body_len..].try_into().unwrap());
        if expect != stored {
            return Err(TernError::CorruptSegment(format!(
                "checksum mismatch: stored {stored} expected {expect}"
            )));
        }
        let mut at = 0usize;
        if take(bytes, &mut at, 8)? != MAGIC {
            return Err(TernError::CorruptSegment("bad magic".into()));
        }
        let doc_count = u32::from_le_bytes(take(bytes, &mut at, 4)?.try_into().unwrap());
        let _posting_count = u32::from_le_bytes(take(bytes, &mut at, 4)?.try_into().unwrap());
        let mut docs = Vec::with_capacity(doc_count as usize);
        for _ in 0..doc_count {
            let klen = u64::from_le_bytes(take(bytes, &mut at, 8)?.try_into().unwrap()) as usize;
            let key = String::from_utf8_lossy(take(bytes, &mut at, klen)?).into_owned();
            let blen = u32::from_le_bytes(take(bytes, &mut at, 4)?.try_into().unwrap()) as usize;
            let body = String::from_utf8_lossy(take(bytes, &mut at, blen)?).into_owned();
            docs.push(SegDoc {
                local_id: docs.len() as u32,
                key,
                seq: 0,
                body,
            });
        }
        let term_count = u32::from_le_bytes(take(bytes, &mut at, 4)?.try_into().unwrap());
        let mut terms = BTreeMap::new();
        for _ in 0..term_count {
            let tlen = u32::from_le_bytes(take(bytes, &mut at, 4)?.try_into().unwrap()) as usize;
            let term = String::from_utf8_lossy(take(bytes, &mut at, tlen)?).into_owned();
            let pcount = u32::from_le_bytes(take(bytes, &mut at, 4)?.try_into().unwrap());
            let mut postings = Vec::with_capacity(pcount as usize);
            for _ in 0..pcount {
                let doc = u32::from_le_bytes(take(bytes, &mut at, 4)?.try_into().unwrap());
                let tf = u32::from_le_bytes(take(bytes, &mut at, 4)?.try_into().unwrap());
                postings.push((doc, tf));
            }
            terms.insert(term, postings);
        }
        if at != body_len {
            return Err(TernError::CorruptSegment("trailing bytes in segment".into()));
        }
        Ok(Segment {
            id: 0,
            docs,
            terms,
        })
    }

    /// Write the segment to `path`.
    pub fn save(&self, path: &Path) -> TernResult<()> {
        fs::write(path, self.encode())?;
        Ok(())
    }

    /// Load a segment from `path`.
    pub fn load(path: &Path) -> TernResult<Segment> {
        let bytes = fs::read(path)?;
        Segment::decode(&bytes)
    }
}

/// FNV-1a 64-bit checksum.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}