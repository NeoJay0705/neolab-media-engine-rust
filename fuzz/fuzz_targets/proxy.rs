//! `ProxyParser`: the result for the whole input equals the result for the same input pushed in pieces (split points from the
//! first bytes). Byte 0 = the number `n` (0..=7) of split bytes; each split byte is a piece length (1 + value % 128 bytes).
//! Equal means: `NotDone` stays `NotDone`; `Done` has the same address and, with the bytes pushed after the completing piece, the
//! same rest; an error has the same message.
#![no_main]

use libfuzzer_sys::fuzz_target;
use neolab_media_engine::rtmp::proxy::{ProxyParser, ProxyResult};
use neolab_media_engine_fuzz::install_panic_hook;

fuzz_target!(|data: &[u8]| {
    install_panic_hook();
    let Some((&n, data)) = data.split_first() else {
        return;
    };
    let n = usize::from(n & 7);
    if data.len() < n {
        return;
    }
    let (splits, input) = data.split_at(n);

    let whole = ProxyParser::new().push(input);

    // pieces
    let mut p = ProxyParser::new();
    let mut rest = input;
    let mut sizes = splits.iter();
    let mut piecewise: Result<ProxyResult, _> = Ok(ProxyResult::NotDone);
    while !rest.is_empty() {
        let len = match sizes.next() {
            Some(&b) => (1 + usize::from(b) % 128).min(rest.len()),
            None => rest.len(),
        };
        let (piece, r) = rest.split_at(len);
        rest = r;
        match p.push(piece) {
            Ok(ProxyResult::NotDone) => {}
            Ok(ProxyResult::Done {
                address,
                rest: mut head,
            }) => {
                head.extend_from_slice(rest);
                piecewise = Ok(ProxyResult::Done {
                    address,
                    rest: head,
                });
                break;
            }
            Err(e) => {
                piecewise = Err(e);
                break;
            }
        }
    }
    assert_eq!(
        whole, piecewise,
        "whole-input and split-input results differ (splits {splits:?})"
    );
});
