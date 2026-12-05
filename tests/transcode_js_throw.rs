//! RT (Rust only): a JS `throw` that the port emulates must not print a Rust panic message.
//!
//! A publisher whose AV1 sequence header says 20000 x 1080 is admitted with a transcode ladder. When the real transcoder
//! factory starts its first session, `build_ffmpeg_args` returns a RangeError (`node:src/transcode/command.ts:86`, source width
//! outside 2..=16384), which Node lets throw up to the RTMP connection's catch: `fail` closes with `protocol_error` /
//! `internal_error` and logs `internal error` with the message; Node writes nothing to stderr. The Rust code unwinds to the
//! `catch_unwind` of `Connection::on_message`; with `panic!` the panic hook would first print `thread ... panicked at` to stderr.
//!
//! Why a hook counter and not stderr: libtest captures what the default hook prints into the test's buffer, so an in-process
//! test cannot read the real stderr; and a process-level test would need the whole publish scenario (hook server, AV1 stream)
//! outside the harness. This file has one test, so replacing the process-wide panic hook is safe, and the hook runs exactly
//! when the default hook would have printed. FFmpeg never starts (the error is raised before the spawn).

mod helpers;

use std::sync::atomic::{AtomicUsize, Ordering};

use helpers::codec_vectors::{Av1SeqOpts, av1_record, build_av1_sequence_header, ex_video, obu};
use helpers::e2e::{FullOptions, start_full};
use helpers::harness::{run, wait_for};
use helpers::rtmp_client::RawRtmpClient;
use serde_json::json;

static HOOK_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Node: `internal error` log line (error = the RangeError message) and close reason `protocol_error` (detail `internal_error`);
/// no panic hook run (Rust: nothing on stderr).
#[tokio::test]
async fn a_js_throw_of_the_transcoder_closes_the_connection_without_the_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        HOOK_CALLS.fetch_add(1, Ordering::SeqCst);
        eprintln!("panic hook: {info}"); // captured by libtest: shown when the test fails
    }));
    run(15_000, async {
        let f = start_full(FullOptions {
            keys: Some(json!({
                "wide": {
                    "streamId": "s-wide",
                    "transcode": [{"height": 480, "bitrate": 1_000_000, "maxFrameRate": 30}],
                },
            })),
            transcode: Some(json!({ "encoder": "cpu", "maxEncoders": 2 })),
            ..Default::default() // the real transcoder factory
        })
        .await;
        let c = RawRtmpClient::connect(f.rtmp_port).await.unwrap();
        c.handshake().await;
        c.start_publish("wide", "live");
        c.until(|| c.on_status().is_some(), "publish status", 5000)
            .await
            .unwrap();
        assert_eq!(
            c.on_status_code().as_deref(),
            Some("NetStream.Publish.Start")
        );
        c.send_message(6, 8, 1, 0, &[0xaf, 0x00, 0x12, 0x10]); // AAC configuration
        let seq = obu(
            1,
            &build_av1_sequence_header(&Av1SeqOpts::new(20_000, 1080)),
        );
        c.send_message(
            7,
            9,
            1,
            0,
            &ex_video(1, 0, Some("av01"), &av1_record(&seq, None, None)),
        );
        // enough frames for the frame rate measurement (8 frames over 200 ms), then the session spawn
        for i in 0..10u32 {
            let frame_type = if i == 0 { 1 } else { 2 };
            c.send_message(
                7,
                9,
                1,
                i64::from(i * 40),
                &ex_video(frame_type, 1, Some("av01"), &obu(6, &[0u8; 8])),
            );
        }
        c.send_message(6, 8, 1, 10, &[0xaf, 0x01, 0x21, 0x00]); // an AAC frame
        let line = wait_for(
            || f.logs_of("internal error").into_iter().next(),
            5000,
            "the internal error log line",
        )
        .await;
        assert_eq!(line["level"], "error");
        assert_eq!(
            line["error"],
            "transcode command: invalid source width: 20000"
        );
        let closed = wait_for(|| f.closed_logs().into_iter().next(), 5000, "closed log").await;
        assert_eq!(closed["reason"], "protocol_error");
        assert_eq!(closed["detail"], "internal_error");
        assert_eq!(
            HOOK_CALLS.load(Ordering::SeqCst),
            0,
            "the panic hook ran (it prints to stderr)"
        );
        c.destroy();
        f.stop().await;
    })
    .await;
}
