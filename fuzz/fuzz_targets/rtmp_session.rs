//! An in-process engine (started once per process, see `neolab_media_engine_fuzz::with_engine`) over loopback TCP. The input
//! is the client's whole byte stream (handshake first): it is written to a new connection, the write half is shut down, and the
//! target reads until the engine closes the connection or 500 ms pass without engine output.
#![no_main]

use libfuzzer_sys::fuzz_target;
use neolab_media_engine_fuzz::{SETTLE, exchange, with_engine};
use tokio::net::TcpStream;

fuzz_target!(|data: &[u8]| {
    with_engine(|e| {
        e.block_on(async {
            let Ok(mut s) = TcpStream::connect(("127.0.0.1", e.port)).await else {
                return;
            };
            let _ = s.set_nodelay(true);
            exchange(&mut s, data, &[], SETTLE).await;
        })
    });
});
