//! Injectable clock and random source.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Monotonic time source the engine may consult.
pub trait Clock: Send + Sync {
    fn now_nanos(&self) -> u64;
}

/// Deterministic clock used by tests and graders.
#[derive(Debug)]
pub struct ManualClock {
    nanos: AtomicU64,
}

impl ManualClock {
    pub fn new(start: u64) -> Self {
        ManualClock {
            nanos: AtomicU64::new(start),
        }
    }

    pub fn advance(&self, delta: u64) -> u64 {
        self.nanos.fetch_add(delta, Ordering::SeqCst) + delta
    }

    pub fn now(&self) -> u64 {
        self.nanos.load(Ordering::SeqCst)
    }
}

impl Clock for ManualClock {
    fn now_nanos(&self) -> u64 {
        self.nanos.load(Ordering::SeqCst)
    }
}

/// Seeded random source shared by threads (xorshift64*).
#[derive(Debug)]
pub struct SharedRng {
    state: Mutex<u64>,
    seed: u64,
}

impl SharedRng {
    pub fn new(seed: u64) -> Self {
        let state = if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        };
        SharedRng {
            state: Mutex::new(state),
            seed,
        }
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    pub fn next_u64(&self) -> u64 {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut x = *guard;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        *guard = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}
