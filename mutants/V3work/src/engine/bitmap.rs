//! Delete bitmap (reference overlay for REQ-02).
//!
//! `BitSet` is the mutable builder; `SegmentBitmap` freezes it into an
//! immutable, cheaply cloneable view attached to each on-disk segment. The
//! query path only ever reads the frozen bitmap, never the tombstone table.

use std::sync::Arc;

/// Growable bitset over doc ids.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BitSet {
    bits: Vec<u64>,
}

impl BitSet {
    pub fn new() -> Self {
        BitSet { bits: Vec::new() }
    }

    /// Build a bitmap from deleted local ids.
    pub fn from_ids(ids: &[u32]) -> Self {
        let mut bs = BitSet::new();
        for id in ids {
            bs.set(*id);
        }
        bs
    }

    /// Freeze into an immutable view.
    pub fn freeze(self) -> SegmentBitmap {
        SegmentBitmap::new(self)
    }

    pub fn set(&mut self, id: u32) {
        let word = (id / 64) as usize;
        if word >= self.bits.len() {
            self.bits.resize(word + 1, 0);
        }
        self.bits[word] |= 1u64 << (id % 64);
    }

    pub fn get(&self, id: u32) -> bool {
        let word = (id / 64) as usize;
        self.bits
            .get(word)
            .map(|w| w & (1u64 << (id % 64)) != 0)
            .unwrap_or(false)
    }

    pub fn clear(&mut self, id: u32) {
        let word = (id / 64) as usize;
        if let Some(w) = self.bits.get_mut(word) {
            *w &= !(1u64 << (id % 64));
        }
    }

    pub fn len_bits(&self) -> usize {
        self.bits.len() * 64
    }

    pub fn count_ones(&self) -> u32 {
        self.bits.iter().map(|w| w.count_ones()).sum()
    }

    /// Orthogonal OR: `self |= other`.
    pub fn or_assign(&mut self, other: &BitSet) {
        if other.bits.len() > self.bits.len() {
            self.bits.resize(other.bits.len(), 0);
        }
        for (i, w) in other.bits.iter().enumerate() {
            self.bits[i] |= *w;
        }
    }
}

/// An immutable bitmap view of one segment's deleted local ids.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentBitmap {
    bits: Arc<BitSet>,
}

impl SegmentBitmap {
    pub fn new(bits: BitSet) -> Self {
        SegmentBitmap {
            bits: Arc::new(bits),
        }
    }

    pub fn is_deleted(&self, local: u32) -> bool {
        self.bits.get(local)
    }

    /// Cheap copy shared with the background merger.
    pub fn snapshot(&self) -> SegmentBitmap {
        SegmentBitmap {
            bits: Arc::clone(&self.bits),
        }
    }

    pub fn deleted_count(&self) -> u32 {
        self.bits.count_ones()
    }
}
