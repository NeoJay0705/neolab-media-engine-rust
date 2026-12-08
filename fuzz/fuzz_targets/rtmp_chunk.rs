//! `ChunkParser` alone. The first two input bytes choose the mode and the push split; the rest is pushed in pieces.
//!
//! - byte 0, bit 0: `initial_limit` = `Some(65536)` (pre-admission mode) or `None`; bit 1: lift the limit (`lift_limit()`)
//!   before push number `1 + (byte 0 >> 2) % 8`;
//! - byte 1: the number `n` (0..=15) of split bytes that follow (each one the length of a piece, in units of 16 bytes + 16);
//! - the rest of the input is pushed in those pieces, the remainder in a last push.
//!
//! After every successful push `buffered_bytes()` must not exceed the active incomplete-bytes limit: 65536 (`min(65536,
//! max_message_bytes)`) before the lift, `2 * max_message_bytes` after it (or from the start with `None`). The first `Err` (a
//! protocol error) ends the input; panics abort the process (panic hook).
#![no_main]

use std::cell::Cell;
use std::rc::Rc;

use bytes::Bytes;
use libfuzzer_sys::fuzz_target;
use neolab_media_engine::rtmp::chunk::{ChunkParser, ChunkParserOptions};
use neolab_media_engine_fuzz::install_panic_hook;

/// Small enough that the limits are reachable by an input of a few hundred KiB.
const MAX_MESSAGE_BYTES: usize = 256 * 1024;

fuzz_target!(|data: &[u8]| {
    install_panic_hook();
    if data.len() < 2 {
        return;
    }
    let (mode, nsplit) = (data[0], usize::from(data[1] & 15));
    if data.len() < 2 + nsplit {
        return;
    }
    let splits = &data[2..2 + nsplit];
    let body = &data[2 + nsplit..];
    let initial = (mode & 1 == 1).then_some(65536usize);
    let lift_at = (mode & 2 != 0).then(|| 1 + usize::from(mode >> 2) % 8);

    let delivered = Rc::new(Cell::new(0usize));
    let d = Rc::clone(&delivered);
    let parser = ChunkParser::new(ChunkParserOptions {
        max_message_bytes: MAX_MESSAGE_BYTES,
        initial_limit: initial,
        on_message: Box::new(move |m| {
            d.set(d.get() + m.payload.len());
        }),
    });
    let mut lifted = initial.is_none();
    let mut rest = body;
    let mut push_no = 0usize;
    let mut sizes = splits.iter();
    while !rest.is_empty() {
        let n = match sizes.next() {
            Some(&b) => ((usize::from(b) + 1) * 16).min(rest.len()),
            None => rest.len(),
        };
        let (piece, r) = rest.split_at(n);
        rest = r;
        push_no += 1;
        if lift_at == Some(push_no) && !lifted {
            parser.lift_limit();
            lifted = true;
        }
        if parser.push(Bytes::copy_from_slice(piece)).is_err() {
            return;
        }
        let limit = if lifted {
            2 * MAX_MESSAGE_BYTES
        } else {
            65536usize.min(MAX_MESSAGE_BYTES)
        };
        assert!(
            parser.buffered_bytes() <= limit,
            "buffered_bytes {} above the active limit {limit} (lifted: {lifted})",
            parser.buffered_bytes()
        );
    }
});
