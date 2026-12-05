//! Port of `src/recording/storage/types.ts`: the `ObjectStore` interface, `PutOptions` and `StoreHttpError`.
//!
//! Rust shape (M4 addendum M4-D3): `put` takes the segment as its list of part `Bytes` (design §4, no concatenation) and
//! returns a local (non-`Send`) boxed future; the Node rejection (`Error`, `StoreHttpError`, the abort reason) is a
//! [`StoreError`] with the JS `name`, the `message` and, for an HTTP answer, the `status`.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use bytes::Bytes;

use crate::evloop::{AbortReason, AbortSignal};

#[derive(Clone)]
pub struct PutOptions {
    pub content_type: String,
    pub cache_control: String,
    /// Aborts the request (P10 D6 request timeout, D11 shutdown).
    pub signal: Option<AbortSignal>,
}

/// What `put` rejects with: the error's `name` (`Error`, `TypeError`, `StoreHttpError`, `AbortError`, `TimeoutError`, ...),
/// its `message` and, for a non-2xx answer of the service (Node `StoreHttpError`), the HTTP `status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreError {
    pub name: String,
    pub message: String,
    pub status: Option<u16>,
}

impl StoreError {
    /// `new Error(message)`.
    pub fn new(message: impl Into<String>) -> StoreError {
        StoreError::named("Error", message)
    }

    /// An error with another `name` (`TypeError` for what `fetch` throws).
    pub fn named(name: &str, message: impl Into<String>) -> StoreError {
        StoreError {
            name: name.to_string(),
            message: message.into(),
            status: None,
        }
    }

    /// `new StoreHttpError(message, status)`.
    pub fn http(message: impl Into<String>, status: u16) -> StoreError {
        StoreError {
            name: "StoreHttpError".to_string(),
            message: message.into(),
            status: Some(status),
        }
    }

    /// Whether this is a `StoreHttpError` (`instanceof StoreHttpError`).
    pub fn is_http(&self) -> bool {
        self.name == "StoreHttpError"
    }
}

impl From<AbortReason> for StoreError {
    /// The abort reason itself is what `throwIfAborted` / `fetch` reject with.
    fn from(r: AbortReason) -> StoreError {
        StoreError {
            name: r.name,
            message: r.message,
            status: None,
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StoreError {}

pub type PutFuture = Pin<Box<dyn Future<Output = Result<(), StoreError>>>>;

/// P10 D12. `put` resolves once the object is stored and rejects on any failure (HTTP status, network, abort).
pub trait ObjectStore {
    fn put(&self, key: &str, body: Vec<Bytes>, opts: PutOptions) -> PutFuture;
}
