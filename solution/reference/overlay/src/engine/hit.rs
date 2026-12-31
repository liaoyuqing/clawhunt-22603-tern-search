//! A single search result.

#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    /// Document key (unique across the whole index).
    pub key: String,
    /// Relevance score, higher is better.
    pub score: f64,
    /// Write sequence number of the matched document version.
    pub seq: u64,
    /// Segment the matched document version lives in.
    pub segment: u64,
}
