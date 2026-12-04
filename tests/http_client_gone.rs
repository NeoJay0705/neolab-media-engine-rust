//! RO (R-04): a client that goes away while a non-streaming response is being written ends the response with `close` (no
//! `finish`): the `close` hooks of the request-duration and responses metrics run (`node:src/http/server.ts:194-204`,
//! `node:src/control/server.ts:212-224`). Compared with the Node engine (`$NODE_ENGINE_DIR/dist/http/server.js`) for the same
//! sequence: a 48 MiB segment is requested, the client reads a first chunk and drops the connection with the rest unread.

mod helpers;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use bytes::Bytes;
use helpers::harness::{p2_required, run, wait_until};
use helpers::hls::*;
use helpers::node::run_node;
use neolab_media_engine::hls::store::PipelineOutput;
use neolab_media_engine::http::server::{HttpMetrics, MediaKind};
use neolab_media_engine::media::rendition::{
    PipelinePart, PipelineSegmentEnd, PipelineSegmentStart,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const SIZE: usize = 48 << 20;

#[derive(Default)]
struct Rec {
    requests: RefCell<Vec<String>>,
    responses: RefCell<Vec<(String, u16)>>,
    bytes: RefCell<Vec<usize>>,
}

impl HttpMetrics for Rec {
    fn output_bytes(&self, n: usize) {
        self.bytes.borrow_mut().push(n);
    }
    fn media_request(&self, kind: MediaKind, _secs: f64) {
        self.requests.borrow_mut().push(kind.as_str().to_string());
    }
    fn http_response(&self, listener: &str, code: u16) {
        self.responses
            .borrow_mut()
            .push((listener.to_string(), code));
    }
}

fn hls_config() -> Value {
    let mut raw = json!({
        "nodeId": "node-test",
        "hook": { "url": "http://127.0.0.1:1/hook", "secret": "s" },
        "http": { "host": "127.0.0.1", "port": 0 },
        "hls": { "partTargetMs": 500, "segmentTargetMs": 2000, "maxSegmentDurationSec": 4,
                 "extraWindowSegments": 0, "holdTimeoutMs": 300, "retentionMs": 60000 },
    });
    for (k, v) in p2_required().as_object().unwrap() {
        raw[k] = v.clone();
    }
    raw
}

const NODE_BODY: &str = r#"
const { createHttpServer } = await import(dir + "/dist/http/server.js");
const { HlsStore } = await import(dir + "/dist/hls/store.js");
const { parseConfig } = await import(dir + "/dist/config/index.js");
const { createLogger } = await import(dir + "/dist/log/index.js");
const net = await import("node:net");
const config = parseConfig(input.config);
const logger = createLogger(() => {});
const store = new HlsStore({ hls: config.hls, logger, now: () => 1000000 });
const rec = { requests: [], responses: [] };
const metrics = {
  outputBytes() {},
  mediaRequest(kind) { rec.requests.push(kind); },
  httpResponse(listener, code) { rec.responses.push([listener, code]); },
};
const server = createHttpServer({ config, logger, store, metrics });
const { port } = await server.listen();
const out = store.output("conn-1", "stream-1");
out.init(0, Buffer.from("INIT-0"), { codecs: "avc1.64001f,mp4a.40.2", width: 640, height: 360, channels: 2, sampleRate: 48000 });
out.segmentStart({ msn: 0, initVersion: 0, discontinuity: false, programDateTime: 1767225600000 });
out.part({ msn: 0, index: 0, durationSec: 2, independent: true, bytes: Buffer.alloc(input.size) });
out.segmentEnd({ msn: 0, durationSec: 2, frameRate: 0 });
out.segmentStart({ msn: 1, initVersion: 0, discontinuity: false, programDateTime: 1767225602000 });
const sock = net.connect(port, "127.0.0.1");
sock.on("error", () => {});
await new Promise((r) => sock.once("connect", r));
sock.write("GET /live/conn-1/seg-0.m4s HTTP/1.1\r\nHost: x\r\n\r\n");
await new Promise((r) => sock.once("data", r));
sock.destroy(); // the rest of the response is unread: the kernel resets the connection
await new Promise((r) => setTimeout(r, 1000));
process.stdout.write(JSON.stringify(rec));
store.close();
await server.close();
process.exit(0);
"#;

fn producer_with_big_segment(f: &HlsFixture) {
    let p = Producer::new(f.store.output(CID, SID));
    p.init(0);
    p.segment_start(0, SegOpts::default());
    f.store.output(CID, SID).part(PipelinePart {
        msn: 0,
        index: 0,
        duration_sec: 2.0,
        independent: true,
        bytes: Bytes::from(vec![0u8; SIZE]),
        gap: false,
    });
    let out = f.store.output(CID, SID);
    out.segment_end(PipelineSegmentEnd {
        msn: 0,
        duration_sec: 2.0,
        frame_rate: 0.0,
        gap: false,
    });
    out.segment_start(PipelineSegmentStart {
        msn: 1,
        init_version: 0,
        discontinuity: false,
        program_date_time: utc_2026_01_01(2),
        disc_before: None,
    });
}

#[tokio::test]
async fn client_closing_during_a_large_response_runs_the_close_hooks_like_node() {
    run(60000, async {
        let node = run_node(NODE_BODY, &json!({ "config": hls_config(), "size": SIZE }));
        assert_eq!(
            node,
            json!({ "requests": ["media"], "responses": [["media", 200]] }),
            "what Node records"
        );

        let rec = Rc::new(Rec::default());
        let f = start_hls_with(HlsOptions {
            metrics: Some(rec.clone()),
            ..Default::default()
        })
        .await;
        producer_with_big_segment(&f);
        let mut s = TcpStream::connect(f.base()).await.unwrap();
        s.write_all(b"GET /live/conn-1/seg-0.m4s HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut first = [0u8; 4096];
        assert!(s.read(&mut first).await.unwrap() > 0);
        drop(s); // the rest is unread: the kernel resets the connection
        wait_until(
            || !rec.requests.borrow().is_empty(),
            5000,
            "the close hooks of the aborted response",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(*rec.requests.borrow(), ["media"]);
        assert_eq!(*rec.responses.borrow(), [("media".to_string(), 200u16)]);
        assert!(
            rec.bytes.borrow().is_empty() || *rec.bytes.borrow() == [SIZE],
            "{:?}",
            rec.bytes.borrow()
        );
        f.stop().await;
    })
    .await;
}
