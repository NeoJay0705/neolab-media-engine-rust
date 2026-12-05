//! Port of `src/recording/storage/index.ts`: the re-exports and `createObjectStore`.

pub mod dir;
pub mod s3;
pub mod types;

use std::rc::Rc;

use crate::config::StorageConfig;

pub use dir::DirStore;
pub use s3::{S3Options, S3Store, amz_date_of, encode_key, s3_target, sign_v4};
pub use types::{ObjectStore, PutFuture, PutOptions, StoreError};

/// Builds the store of `recording.storage`. Keys already carry the configured prefix (the recorder adds it).
pub fn create_object_store(storage: &StorageConfig) -> Rc<dyn ObjectStore> {
    match storage {
        StorageConfig::Dir(d) => Rc::new(DirStore::new(&d.path)),
        StorageConfig::S3(s) => Rc::new(S3Store::new(S3Options::from(s))),
    }
}
