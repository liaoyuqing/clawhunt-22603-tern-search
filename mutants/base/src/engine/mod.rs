//! Engine modules.
//!
//! `rt`, `bitmap` and `merge` are the modules the feature work is allowed to
//! touch; every other module is frozen baseline behaviour.

pub mod bitmap;
pub mod clock;
pub mod doc;
pub mod error;
pub mod gen;
pub mod hit;
pub mod index;
pub mod merge;
pub mod rt;
pub mod score;
pub mod segment;
pub mod stats;
