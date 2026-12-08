//! Shared code of the fuzz targets (review-closeout design D3, requirement R3.2).
//!
//! - [`install_panic_hook`]: every panic is printed and aborts the process, so a panic that an engine `catch_unwind`
//!   would turn into a connection close is a finding too (`resume_unwind` of `js_throw` does not run the hook).
//! - [`Engine`] / [`with_engine`]: an in-process engine started once per fuzz process on its own `current_thread` runtime
//!   and `LocalSet`, wired like `src/main.rs` + `src/engine.rs` (and `tests/helpers/e2e.rs::start_full`) wire the RTMP
//!   ingest: the real `RtmpServer`, the real media pipeline and HLS store, `transcode.encoder: none`, no recording, no
//!   HTTP / metadata / control servers. The publish hook is an in-process HTTP stub on 127.0.0.1 that allows every publish
//!   with a unique stream id.
//! - [`exchange`]: one fuzz input over one TCP connection.
//! - [`handshake_publish`]: the valid prefix of `rtmp_publish`.

use std::cell::Cell;
use std::convert::Infallible;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use neolab_media_engine::config::parse_config;
use neolab_media_engine::hls::store::{HlsStore, StoreOptions};
use neolab_media_engine::log::{Logger, create_logger};
use neolab_media_engine::media::pipeline::{PipelineDeps, create_media_pipeline};
use neolab_media_engine::media::rendition::PipelineOutput;
use neolab_media_engine::rtmp::amf0::{Amf0Object, Amf0Value, encode};
use neolab_media_engine::rtmp::chunk::{ChunkParser, ChunkParserOptions, ChunkWriter};
use neolab_media_engine::rtmp::server::{
    IngestInfo, MediaSink, RtmpServerOptions, SinkControl, SinkFactory, create_rtmp_server,
};
use neolab_media_engine::rtmp::sink::SinkError;
use neolab_media_engine::transcode::types::{Transcoder, TranscoderFactory, TranscoderHost};
use neolab_media_engine::transcode::{
    TranscodeRuntimeOptions, create_transcode_runtime, pipeline_transcode,
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::LocalSet;

/// The stream key of the `rtmp_publish` prefix and of the seeds.
pub const STREAM_KEY: &str = "FUZZ-KEY-0123456789";
/// The application name of `connect` / `publish`.
pub const APP: &str = "live";
/// No engine output for this long ends the wait of [`exchange`].
pub const QUIET: Duration = Duration::from_millis(500);
/// `settle` of `rtmp_session`: the pause between the last written byte and the write-half shutdown (lets the hook answer first;
/// see [`exchange`]). `rtmp_publish` passes zero: its connection is admitted already.
pub const SETTLE: Duration = Duration::from_millis(15);

pub fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            eprintln!("PANIC: {info}");
            eprintln!("{}", std::backtrace::Backtrace::force_capture());
            std::process::abort();
        }));
    });
}

struct NoopTranscoder;

impl Transcoder for NoopTranscoder {
    fn close(&self) {}
}

pub struct Engine {
    rt: tokio::runtime::Runtime,
    local: LocalSet,
    /// The RTMP port on 127.0.0.1.
    pub port: u16,
    // The engine objects stay alive as long as the process.
    _keep: Vec<Box<dyn std::any::Any>>,
}

impl Engine {
    /// Runs `f` on the engine's runtime; engine tasks make progress only while this runs.
    pub fn block_on<F: std::future::Future>(&self, f: F) -> F::Output {
        self.local.block_on(&self.rt, f)
    }
}

thread_local! {
    // A leaked engine: it lives until the process ends and is never dropped by the thread-local destructor at exit (a drop
    // there would panic inside the runtime's own thread-local access and abort a run that ends normally).
    static ENGINE: Cell<Option<&'static Engine>> = const { Cell::new(None) };
}

/// The engine of this process (started on first use).
pub fn with_engine<R>(f: impl FnOnce(&Engine) -> R) -> R {
    install_panic_hook();
    let e = ENGINE.with(|c| match c.get() {
        Some(e) => e,
        None => {
            let e: &'static Engine = Box::leak(Box::new(start_engine()));
            c.set(Some(e));
            e
        }
    });
    f(e)
}

static STREAM_SEQ: AtomicU64 = AtomicU64::new(0);

/// An HTTP/1.1 stub on 127.0.0.1 answering `{"allow": true, "streamId": "<unique>"}` to every request.
async fn start_hook_stub() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::task::spawn_local(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            tokio::task::spawn_local(async move {
                let svc = service_fn(|req: hyper::Request<hyper::body::Incoming>| async move {
                    let _ = req.into_body().collect().await;
                    let id = STREAM_SEQ.fetch_add(1, Ordering::Relaxed);
                    let body = json!({ "allow": true, "streamId": format!("fz-{id}") });
                    Ok::<_, Infallible>(
                        hyper::Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(Full::new(Bytes::from(serde_json::to_vec(&body).unwrap())))
                            .unwrap(),
                    )
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    port
}

fn start_engine() -> Engine {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = LocalSet::new();
    // Optional (`FUZZ_FAKE_TRANSCODER=1`): `encoder: cpu` with a transcoder that does nothing, so that HEVC / AV1 / Opus / FLAC /
    // AC-3 sessions are not closed at the capacity gate (T2) of `encoder: none` and their frames reach the parsers.
    let fake_transcoder = std::env::var_os("FUZZ_FAKE_TRANSCODER").is_some();
    let (port, keep) = local.block_on(&rt, async {
        let hook_port = start_hook_stub().await;
        let raw = json!({
            "nodeId": "node-fuzz",
            "rtmp": {
                "host": "127.0.0.1",
                "port": 0,
                // Generous: nothing fires within one input.
                "idleTimeoutMs": 10000,
                "startupTimeoutMs": 10000,
                "noMediaTimeoutMs": 10000,
                "maxConnections": 100000,
            },
            "hook": { "url": format!("http://127.0.0.1:{hook_port}/"), "secret": "HOOKSECRET-fuzz", "timeoutMs": 5000 },
            "http": { "host": "127.0.0.1", "port": 0 },
            "hls": {},
            "transcode": if fake_transcoder { json!({ "encoder": "cpu", "maxEncoders": 64 }) } else { json!({ "encoder": "none" }) },
            // The other sections every valid config needs (fake values, nothing listens).
            "control": { "host": "127.0.0.1", "port": 0, "secret": "CONTROLSECRET-fuzz" },
            "metadata": { "secret": "METADATASECRET-fuzz" },
            "events": { "url": "http://127.0.0.1:1/events" },
            "advertise": { "mediaUrl": "http://127.0.0.1:8080", "controlUrl": "http://127.0.0.1:8090" },
        });
        let config = Rc::new(parse_config(&raw).unwrap_or_else(|e| panic!("config: {e}")));
        // Logs go to a sink that drops them (the lines are still formatted); `FUZZ_LOG=1` prints them to stderr (debugging).
        let print = std::env::var_os("FUZZ_LOG").is_some();
        let logger: Logger = create_logger(
            Some(Rc::new(move |s: &str| {
                if print {
                    eprint!("{s}");
                }
            })),
            None,
            None,
        );
        let store = HlsStore::new(StoreOptions {
            hls: config.hls.clone(),
            logger: Some(logger.clone()),
            mono: None,
        });
        let transcode = Rc::new(create_transcode_runtime(
            &config.transcode,
            &logger,
            TranscodeRuntimeOptions {
                factory: fake_transcoder.then(|| {
                    Rc::new(|_host: TranscoderHost| Rc::new(NoopTranscoder) as Rc<dyn Transcoder>)
                        as TranscoderFactory
                }),
                runner: None,
                hooks: None,
            },
        ));
        let sink_factory: SinkFactory = {
            let (config, logger, store, transcode) = (
                config.clone(),
                logger.clone(),
                store.clone(),
                Rc::clone(&transcode),
            );
            Rc::new(
                move |info: IngestInfo, ctl: SinkControl| -> Result<Rc<dyn MediaSink>, SinkError> {
                    let output = store.output(&info.connection_id, &info.stream_id);
                    let t = pipeline_transcode(&transcode, &info);
                    let pipeline = create_media_pipeline(
                        PipelineDeps {
                            hls: config.hls.clone(),
                            timestamp_tolerance_ms: Some(config.rtmp.timestamp_tolerance_ms as i64),
                            timestamp_jump_ms: Some(config.rtmp.timestamp_jump_ms as i64),
                            logger: logger.clone(),
                            add_rendition: Some(output.factory()),
                            output: output as Rc<dyn PipelineOutput>,
                            transcode: t,
                            now: None,
                        },
                        ctl,
                    );
                    Ok(Rc::new(pipeline) as Rc<dyn MediaSink>)
                },
            )
        };
        let mut so = RtmpServerOptions::new(
            config.clone(),
            "node-fuzz",
            "boot-fuzz",
            logger.clone(),
            sink_factory,
        );
        so.transcode_capacity = Some(Rc::clone(&transcode.capacity));
        let rtmp = create_rtmp_server(so).unwrap_or_else(|e| panic!("{e}"));
        let r = rtmp
            .listen()
            .await
            .unwrap_or_else(|e| panic!("listen: {e}"));
        let keep: Vec<Box<dyn std::any::Any>> = vec![
            Box::new(rtmp),
            Box::new(store),
            Box::new(transcode),
            Box::new(config),
            Box::new(logger),
        ];
        (r.port, keep)
    });
    Engine {
        rt,
        local,
        port,
        _keep: keep,
    }
}

/// Reads from `s` until EOF / an error (`true`) or until `quiet` passes without data (`false`). Data is passed to `on_data`.
pub async fn read_until_quiet(
    s: &mut (impl AsyncReadExt + Unpin),
    quiet: Duration,
    mut on_data: impl FnMut(&[u8]),
) -> bool {
    let mut buf = vec![0u8; 16384];
    loop {
        match tokio::time::timeout(quiet, s.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => return true,
            Ok(Ok(n)) => on_data(&buf[..n]),
            Err(_) => return false,
        }
    }
}

/// Splits `data` into pieces at positions derived from `splits` (each byte: a piece length of 1..=256 * 16 bytes).
fn pieces<'a>(data: &'a [u8], splits: &[u8]) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    let mut rest = data;
    for &b in splits {
        if rest.is_empty() {
            break;
        }
        let n = ((usize::from(b) + 1) * 16).min(rest.len());
        let (a, r) = rest.split_at(n);
        out.push(a);
        rest = r;
    }
    if !rest.is_empty() {
        out.push(rest);
    }
    out
}

/// Writes `input` over `s` (in pieces chosen by `splits`), waits for the engine to settle, shuts down the write half and reads
/// until the engine closes the connection or [`QUIET`] passes without output. The socket is dropped by the caller.
///
/// Deviation from "shut down right after the write": the target first waits up to `settle` for the engine to close or
/// answer. A client EOF that arrives before the hook answers could end the connection before the buffered media is
/// processed; the pause lets valid sessions reach the media pipeline.
pub async fn exchange(s: &mut TcpStream, input: &[u8], splits: &[u8], settle: Duration) {
    let mut closed = false;
    for p in pieces(input, splits) {
        if s.write_all(p).await.is_err() {
            closed = true;
            break;
        }
    }
    if !closed && !settle.is_zero() {
        // data (or EOF) from the engine within `settle`: keep reading, the shutdown follows when it is quiet
        closed = read_until_quiet(s, settle, |_| {}).await;
    }
    if !closed {
        let _ = s.shutdown().await;
        read_until_quiet(s, QUIET, |_| {}).await;
    }
}

fn s(v: &str) -> Amf0Value {
    Amf0Value::String(v.to_string())
}

/// The client chunk stream of the `rtmp_publish` prefix, in order (the input continues it):
/// - chunk size: the default 128 (no Set Chunk Size is sent);
/// - csid 3 (all commands): `connect` (msid 0, tx 1), `createStream` (msid 0, tx 2), `publish` (msid 1, type 20, tx 0,
///   args null, [`STREAM_KEY`], [`APP`]); every message starts with a fmt 0 header and ts 0;
/// - the seeds send audio on csid 6 and video on csid 7 (msid 1, fmt 0 first chunk, fmt 3 continuations).
///
/// Returns the connected, handshaken and publishing stream after `NetStream.Publish.Start`, or `None` when the engine did not
/// answer as expected (then the input is not run).
pub async fn handshake_publish(port: u16) -> Option<TcpStream> {
    let mut sock = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
    // no Nagle: small writes after an unanswered one would wait for the delayed ACK (40 ms)
    sock.set_nodelay(true).ok()?;
    // C0 + C1 (version 3, 1536 bytes of 7), wait for S0 + S1 + S2, C2.
    let mut c0c1 = vec![3u8];
    c0c1.extend_from_slice(&[7u8; 1536]);
    sock.write_all(&c0c1).await.ok()?;
    let mut hs = vec![0u8; 1 + 2 * 1536];
    tokio::time::timeout(Duration::from_secs(5), sock.read_exact(&mut hs))
        .await
        .ok()?
        .ok()?;
    sock.write_all(&[0u8; 1536]).await.ok()?;
    let w = ChunkWriter::new();
    let mut o = Amf0Object::new();
    o.insert("app", s(APP));
    o.insert("tcUrl", s(&format!("rtmp://127.0.0.1/{APP}")));
    let mut out = Vec::new();
    for (msid, vals) in [
        (
            0,
            vec![s("connect"), Amf0Value::Number(1.0), Amf0Value::Object(o)],
        ),
        (
            0,
            vec![s("createStream"), Amf0Value::Number(2.0), Amf0Value::Null],
        ),
        (
            1,
            vec![
                s("publish"),
                Amf0Value::Number(0.0),
                Amf0Value::Null,
                s(STREAM_KEY),
                s(APP),
            ],
        ),
    ] {
        out.extend_from_slice(&w.write(3, 20, msid, 0, &encode(&vals).ok()?).ok()?);
    }
    sock.write_all(&out).await.ok()?;
    // Wait for NetStream.Publish.Start in a type-20 message.
    let found = Rc::new(std::cell::Cell::new(false));
    let parser = {
        let found = Rc::clone(&found);
        ChunkParser::new(ChunkParserOptions {
            max_message_bytes: 1 << 24,
            initial_limit: None,
            on_message: Box::new(move |m| {
                let code = b"NetStream.Publish.Start";
                if m.type_id == 20 && m.payload.windows(code.len()).any(|w| w == code) {
                    found.set(true);
                }
            }),
        })
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut buf = vec![0u8; 4096];
    while !found.get() {
        let left = deadline.checked_duration_since(tokio::time::Instant::now())?;
        let n = tokio::time::timeout(left, sock.read(&mut buf))
            .await
            .ok()?
            .ok()?;
        if n == 0 || parser.push(Bytes::copy_from_slice(&buf[..n])).is_err() {
            return None;
        }
    }
    Some(sock)
}
