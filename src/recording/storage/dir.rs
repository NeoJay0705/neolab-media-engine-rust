//! Port of `src/recording/storage/dir.ts`: `DirStore`.
//!
//! M4 addendum M4-D1: the writes go through `tokio::fs` (tokio's blocking pool, as Node uses libuv's thread pool), so the
//! engine thread never waits for the disk. The signal is checked at the Node points: at the start, after `mkdir`, before
//! each write chunk (`fs.promises.writeFile` with a signal) and before `rename`. The temporary file is completely written
//! and flushed before `rename`; it is removed when anything fails.

use std::io;

use bytes::Bytes;
use tokio::io::AsyncWriteExt;

use super::types::{ObjectStore, PutFuture, PutOptions, StoreError};
use crate::evloop::AbortSignal;
use crate::jsfmt::json_quote;
use crate::nodeerr;

/// `kWriteFileMaxChunkSize` of Node's `fs/promises` (the signal is checked once per chunk).
const WRITE_CHUNK: usize = 512 * 1024;

/// P10 D13: writes `<path>/<key>` through a temporary file in the same directory and a rename (development and tests).
pub struct DirStore {
    root: String,
}

impl DirStore {
    /// `path.resolve(path)`.
    pub fn new(path: &str) -> DirStore {
        DirStore {
            root: resolve(path),
        }
    }
}

impl ObjectStore for DirStore {
    fn put(&self, key: &str, body: Vec<Bytes>, opts: PutOptions) -> PutFuture {
        let root = self.root.clone();
        let key = key.to_string();
        Box::pin(async move { put(&root, &key, body, opts).await })
    }
}

/// `path.resolve` for POSIX paths: relative to the working directory, `.` and `..` and repeated `/` removed.
fn resolve(path: &str) -> String {
    let full = if path.starts_with('/') {
        path.to_string()
    } else {
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".to_string());
        format!("{cwd}/{path}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in full.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

fn invalid_key(key: &str) -> StoreError {
    let mut q = String::new();
    json_quote(key, &mut q);
    StoreError::new(format!("invalid object key: {q}"))
}

/// A Node system error message: `<CODE>: <message>, <syscall> '<path>'[ -> '<dest>']`.
fn fs_error(e: &io::Error, syscall: &str, path: &str, dest: Option<&str>) -> StoreError {
    let Some((code, message)) = e.raw_os_error().and_then(nodeerr::lookup) else {
        return StoreError::new(e.to_string());
    };
    let dest = dest.map_or(String::new(), |d| format!(" -> '{d}'"));
    StoreError::new(format!("{code}: {message}, {syscall} '{path}'{dest}"))
}

fn throw_if_aborted(signal: &Option<AbortSignal>) -> Result<(), StoreError> {
    match signal {
        Some(s) => s.throw_if_aborted().map_err(StoreError::from),
        None => Ok(()),
    }
}

/// 8 random bytes as 16 lower-case hex characters (`randomBytes(8).toString("hex")`).
fn random_hex() -> String {
    let mut b = [0u8; 8];
    // SAFETY: the buffer is valid for 8 bytes; getrandom for at most 256 bytes does not block once the system is up.
    let n = unsafe { libc::getrandom(b.as_mut_ptr().cast(), b.len(), 0) };
    if n != b.len() as isize {
        // Not expected; fall back to the clock and the address of the buffer so the names still differ.
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        b = (t ^ (b.as_ptr() as u64).rotate_left(32)).to_le_bytes();
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

async fn put(root: &str, key: &str, body: Vec<Bytes>, opts: PutOptions) -> Result<(), StoreError> {
    throw_if_aborted(&opts.signal)?;
    let bad = key.is_empty()
        || key.starts_with('/')
        || key.contains('\0')
        || key.contains('\\')
        || key
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..");
    if bad {
        return Err(invalid_key(key));
    }
    let dest = resolve(&format!("{root}/{key}"));
    if !dest.starts_with(&format!("{root}/")) {
        return Err(invalid_key(key));
    }
    let dir = match dest.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &dest[..i],
    };
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| fs_error(&e, "mkdir", dir, None))?;
    throw_if_aborted(&opts.signal)?;
    let tmp = format!("{}/.{}.tmp", dir.trim_end_matches('/'), random_hex());
    let result = write_and_rename(&tmp, &dest, &body, &opts.signal).await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

async fn write_and_rename(
    tmp: &str,
    dest: &str,
    body: &[Bytes],
    signal: &Option<AbortSignal>,
) -> Result<(), StoreError> {
    write_file(tmp, body, signal).await?;
    throw_if_aborted(signal)?;
    tokio::fs::rename(tmp, dest)
        .await
        .map_err(|e| fs_error(&e, "rename", tmp, Some(dest)))
}

/// `writeFile(tmp, body, { signal })`: the signal is checked before the open and before each chunk; an abort there rejects
/// with Node's `AbortError`. The data is flushed to the file before it is closed.
async fn write_file(
    path: &str,
    body: &[Bytes],
    signal: &Option<AbortSignal>,
) -> Result<(), StoreError> {
    let aborted = || {
        signal
            .as_ref()
            .is_some_and(|s| s.is_aborted())
            .then(|| StoreError::named("AbortError", "The operation was aborted"))
    };
    if let Some(e) = aborted() {
        return Err(e);
    }
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|e| fs_error(&e, "open", path, None))?;
    for part in body {
        for chunk in part.chunks(WRITE_CHUNK) {
            if let Some(e) = aborted() {
                return Err(e);
            }
            file.write_all(chunk)
                .await
                .map_err(|e| fs_error(&e, "write", path, None))?;
        }
    }
    file.flush()
        .await
        .map_err(|e| fs_error(&e, "write", path, None))
}
