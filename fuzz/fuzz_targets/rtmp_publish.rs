//! Like `rtmp_session`, but the target first performs a valid handshake, `connect`, `createStream` and `publish` (key
//! `FUZZ-KEY-0123456789`, app `live`) and waits for `NetStream.Publish.Start`; the input is the continuation of that client
//! chunk stream.
//!
//! State of the client chunk stream the input continues (see `neolab_media_engine_fuzz::handshake_publish`): chunk size 128
//! (default, never changed by the prefix); the prefix used csid 3 for `connect` (msid 0), `createStream` (msid 0) and `publish`
//! (msid 1) with timestamp 0, every one with a fmt 0 header (so fmt 1/2/3 continuations on csid 3 refer to the `publish`
//! message: type 20, msid 1, timestamp 0, length of the publish payload). The stream id of the published stream is 1; the seeds
//! send audio on csid 6 and video on csid 7 (msid 1), each message starting with a fmt 0 header.
#![no_main]

use libfuzzer_sys::fuzz_target;
use neolab_media_engine_fuzz::{exchange, handshake_publish, with_engine};

fuzz_target!(|data: &[u8]| {
    with_engine(|e| {
        e.block_on(async {
            let Some(mut s) = handshake_publish(e.port).await else {
                eprintln!("rtmp_publish: no NetStream.Publish.Start; input skipped");
                return;
            };
            exchange(&mut s, data, &[], std::time::Duration::ZERO).await;
        })
    });
});
