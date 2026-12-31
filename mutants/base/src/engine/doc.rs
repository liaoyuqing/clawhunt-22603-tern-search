//! The document record that callers hand to the engine.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Doc {
    pub key: String,
    pub body: String,
}

impl Doc {
    pub fn new(key: impl Into<String>, body: impl Into<String>) -> Self {
        Doc {
            key: key.into(),
            body: body.into(),
        }
    }
}
