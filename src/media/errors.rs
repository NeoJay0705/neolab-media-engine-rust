//! Port of `node:src/media/errors.ts`.

use std::fmt;

/// A media-level protocol violation. `detail` is the string passed to `SinkControl.fail()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaError {
    pub detail: String,
}

impl MediaError {
    pub fn new(detail: impl Into<String>) -> MediaError {
        MediaError {
            detail: detail.into(),
        }
    }
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for MediaError {}
