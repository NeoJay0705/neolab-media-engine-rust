//! Port of `run()` of `node:src/main.ts`: the construction order, the store observer fan-out, the drain and the shutdown.
//!
//! Everything runs on the engine thread inside a tokio `LocalSet` (design N1). Node's closures that refer to objects created
//! later (`rtmp`, `drain`, `metadata`, `http`, `control`, `metricsServer` in the metrics sources, the drain callback and
//! `checkDrained`) read them through [`Late`], a set of cells filled once during `run`.
//!
//! SIGHUP reloads the configuration (`reload::create_reloader`, `main.ts:139-140`).

use std::cell::{Cell, OnceCell};
use std::io;
use std::net::{IpAddr, ToSocketAddrs};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use serde_json::json;
use tokio::signal::unix::{SignalKind, signal};
use url::Url;

use crate::config::Config;
use crate::control::server::{
    ControlRtmp, ControlServer, ControlServerOptions, DrainMode, DrainState, SubscribeHandler,
    create_control_server,
};
use crate::events::{Endpoints, EventSender, EventSenderOptions};
use crate::evloop::{self, TimerId};
use crate::hls::store::{HlsStore, StoreChange, StoreObserver, StoreOptions};
use crate::http::server::{HttpMetrics, HttpServer, HttpServerOptions, create_http_server};
use crate::identity::new_boot_id;
use crate::log::{self, Logger, create_logger};
use crate::media::pipeline::{PipelineDeps, create_media_pipeline};
use crate::media::rendition::PipelineOutput;
use crate::metadata::hub::{MetadataHub, MetadataHubOptions, MetadataStore};
use crate::metrics::engine::{
    EngineMetricSources, EngineMetrics, RecordingSource, TranscodeSource, create_engine_metrics,
};
use crate::metrics::server::{MetricsServer, MetricsServerOptions, create_metrics_server};
use crate::nodeerr;
use crate::recording::recorder::{Recorder, RecorderOptions, RecorderStore};
use crate::recording::storage::create_object_store;
use crate::reload::credentials::Credentials;
use crate::reload::{ReloadDeps, create_reloader};
use crate::rtmp::lifecycle::{LifecycleObserver, Snapshot};
use crate::rtmp::server::{RtmpServer, RtmpServerOptions, create_rtmp_server};
use crate::rtmp::sink::{CloseReason, IngestInfo, MediaSink, SinkControl, SinkError, SinkFactory};
use crate::tls::load_all_tls;
use crate::transcode::probe::{EncoderProbe, ProbeConfig, check_encoder_at_start};
use crate::transcode::{
    TranscodeHooks, TranscodeRuntime, TranscodeRuntimeOptions, create_transcode_runtime,
    pipeline_transcode,
};

/// Objects that Node's closures reach before they exist; filled once by `run`.
#[derive(Default)]
struct Late {
    rtmp: OnceCell<RtmpServer>,
    drain: OnceCell<Rc<DrainState>>,
    metadata: OnceCell<Rc<MetadataHub>>,
    http: OnceCell<HttpServer>,
    control: OnceCell<ControlServer>,
    metrics_server: OnceCell<MetricsServer>,
    /// The recorder (absent without `recording.storage`); the metrics gauge reads it.
    recorder: OnceCell<Rc<Recorder>>,
}

/// The state of `run`'s closures: `waitTimer`, `waitDone`, `closing`, `finishWait`, `checkDrained`, `onSignal`.
struct Engine {
    config: Rc<Config>,
    logger: Logger,
    events: EventSender,
    store: HlsStore,
    probe: EncoderProbe,
    late: Rc<Late>,
    recorder: Option<Rc<Recorder>>,
    wait_timer: Cell<Option<TimerId>>,
    wait_done: Cell<bool>,
}

/// `e instanceof Error ? e.message : String(e)` for a caught panic payload.
fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic".to_string()
    }
}

/// `guarded(what, fn)` of `run`: each target in its own try/catch; an error in one must not skip the other. An `Err` is a
/// thrown error of Node; a panic is caught as well.
fn guarded(logger: &Logger, what: &str, f: impl FnOnce() -> Result<(), String>) {
    let r = catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|p| Err(panic_message(&*p)));
    if let Err(e) = r {
        logger.error(
            "store observer failed",
            &[("target", json!(what)), ("error", json!(e))],
        );
    }
}

/// The store observer of `run`: one observer that calls the hub, then the recorder (main.ts:75-84).
struct FanOut {
    metadata: Rc<MetadataHub>,
    recorder: Option<Rc<Recorder>>,
    logger: Logger,
}

impl StoreObserver for FanOut {
    fn change(
        &self,
        connection_id: &str,
        stream_id: &str,
        ver: u64,
        change: &StoreChange,
    ) -> Result<(), String> {
        guarded(&self.logger, "metadata", || {
            self.metadata.change(connection_id, stream_id, ver, change)
        });
        if let Some(r) = &self.recorder {
            guarded(&self.logger, "recorder", || {
                r.change(connection_id, stream_id, ver, change);
                Ok(())
            });
        }
        Ok(())
    }

    fn removed(&self, connection_id: &str, stream_id: &str) -> Result<(), String> {
        guarded(&self.logger, "metadata", || {
            self.metadata.removed(connection_id, stream_id)
        });
        if let Some(r) = &self.recorder {
            guarded(&self.logger, "recorder", || {
                r.removed(connection_id, stream_id);
                Ok(())
            });
        }
        Ok(())
    }
}

/// The `observer` of the RTMP server in `run` (main.ts:116-125).
struct EngineObserver {
    engine: Rc<Engine>,
    metrics: Option<Rc<EngineMetrics>>,
}

impl LifecycleObserver for EngineObserver {
    fn ready(&self, s: &Snapshot) {
        self.engine.events.ready(s);
    }
    fn stalled(&self, s: &Snapshot) {
        self.engine.events.stalled(s);
    }
    fn recovered(&self, s: &Snapshot) {
        self.engine.events.recovered(s);
    }
    fn closed(&self, s: &Snapshot, reason: CloseReason) {
        self.engine.events.closed(s, reason);
        if let Some(r) = &self.engine.recorder {
            guarded(&self.engine.logger, "recorder", || {
                r.closed(&s.connection_id);
                Ok(())
            }); // main.ts:120
        }
        if let Some(m) = &self.metrics {
            m.connection_closed(reason);
        }
        self.engine.check_drained();
    }
}

impl Engine {
    fn connection_count(&self) -> usize {
        self.late
            .rtmp
            .get()
            .map_or(0, |r: &RtmpServer| r.connection_count())
    }

    /// `checkDrained` (main.ts:177).
    fn check_drained(self: &Rc<Self>) {
        let signal = self
            .late
            .drain
            .get()
            .is_some_and(|d| d.mode() == DrainMode::Signal);
        if signal && self.connection_count() == 0 {
            self.finish_wait();
        }
    }

    /// `finishWait` (main.ts:169).
    fn finish_wait(self: &Rc<Self>) {
        if self.wait_done.replace(true) {
            return;
        }
        if let Some(t) = self.wait_timer.take() {
            evloop::clear_timeout(t);
        }
        // Step 3: next turn, so in-flight handlers and held playlist releases complete first.
        let me = Rc::clone(self);
        evloop::set_immediate(move || me.closing());
    }

    /// `closing` (main.ts:149). Its first step runs now; the awaits follow on the executor.
    fn closing(self: Rc<Self>) {
        self.logger.info("engine stopping", &[]);
        self.probe.stop(); // main.ts:151
        // R1.9 (design D9): ends the process when an await below never finishes (a peer that stops reading).
        let watchdog = crate::watchdog::start_engine_shutdown_watchdog(self.shutdown_budget());
        crate::task::spawn(async move {
            let result = self.shutdown_steps().await;
            // The steps are done: from here `log::exit` (log flush ≤ 1 s) ends the process; the watchdog must not fire.
            if !watchdog.cancel() {
                // The deadline passed first: the watchdog logs `shutdown deadline exceeded` and exits 1. Neither exit
                // code 0 nor another log line may race with it, so this task just waits for the process to end.
                std::future::pending::<()>().await;
            }
            match result {
                Ok(()) => log::exit(0),
                Err(e) => {
                    self.logger.error("shutdown failed", &[("error", json!(e))]);
                    log::exit(1);
                }
            }
        });
    }

    /// Time the shutdown steps may take (see [`shutdown_budget_ms`]).
    fn shutdown_budget(&self) -> std::time::Duration {
        let sd = &self.config.shutdown;
        std::time::Duration::from_millis(shutdown_budget_ms(
            self.config
                .recording
                .storage
                .is_some()
                .then_some(sd.recording_flush_timeout_ms),
            sd.flush_timeout_ms,
        ))
    }

    /// The `try` block of `closing`. The close calls cannot fail here, so the `Err` arm is the shape of Node's `catch`.
    async fn shutdown_steps(&self) -> Result<(), String> {
        // P10 D11: before the metadata flush, which delivers the drop notifications (main.ts:153).
        if let Some(r) = &self.recorder {
            r.close(self.config.shutdown.recording_flush_timeout_ms)
                .await;
        }
        let (Some(metadata), Some(http), Some(control), Some(rtmp)) = (
            self.late.metadata.get(),
            self.late.http.get(),
            self.late.control.get(),
            self.late.rtmp.get(),
        ) else {
            return Err("engine not fully started".to_string());
        };
        // P3 design §6.2 step 4a: before the listeners close.
        metadata.close(self.config.shutdown.flush_timeout_ms).await;
        tokio::join!(http.close(), control.close(), rtmp.close(), async {
            if let Some(m) = self.late.metrics_server.get() {
                m.close().await;
            }
        });
        self.events
            .flush(self.config.shutdown.flush_timeout_ms)
            .await;
        self.store.close();
        Ok(())
    }

    /// `onSignal` (main.ts:183).
    fn on_signal(self: &Rc<Self>, signal: &str) {
        let (Some(drain), Some(_)) = (self.late.drain.get(), self.late.rtmp.get()) else {
            return;
        };
        if !drain.enter_signal() {
            return; // further signals are ignored once signal draining has started
        }
        self.logger.info(
            "engine draining",
            &[
                ("signal", json!(signal)),
                ("connections", json!(self.connection_count())),
            ],
        );
        if let Some(max) = self.config.shutdown.max_drain_wait_ms {
            let me = Rc::clone(self);
            let t = evloop::set_timeout_oneshot(max as f64, move || {
                me.logger.warn(
                    "drain wait expired",
                    &[("connections", json!(me.connection_count()))],
                );
                if let Some(r) = me.late.rtmp.get() {
                    r.shutdown_connections();
                }
                me.finish_wait();
            });
            self.wait_timer.set(Some(t));
        }
        self.check_drained();
    }
}

/// The text of the `listen` error Node gives for a failed bind of `host:port` (`UVExceptionWithHostPort`: the address is
/// the resolved one) or for a host name that does not resolve (`getaddrinfo ENOTFOUND <host>`).
fn listen_error_text(e: &io::Error, host: &str, port: u16) -> String {
    let Some(errno) = e.raw_os_error() else {
        return format!("getaddrinfo ENOTFOUND {host}");
    };
    let address = if host.parse::<IpAddr>().is_ok() {
        host.to_string()
    } else {
        (host, port)
            .to_socket_addrs()
            .ok()
            .and_then(|mut a| a.next())
            .map_or_else(|| host.to_string(), |a| a.ip().to_string())
    };
    nodeerr::listen_error_message(errno, &address, port)
}

/// `process.on(signal, ...)`: the handler runs as a top-level callback (microtasks drain after it).
fn on_process_signal(kind: SignalKind, handler: impl Fn() + 'static) -> Result<(), String> {
    let mut s = signal(kind).map_err(|e| e.to_string())?;
    crate::task::spawn(async move {
        while s.recv().await.is_some() {
            evloop::run_callback(&handler);
        }
    });
    Ok(())
}

fn make_sink_factory(
    config: Rc<Config>,
    logger: Logger,
    store: HlsStore,
    transcode: Rc<TranscodeRuntime>,
    recorder: Option<Rc<Recorder>>,
) -> SinkFactory {
    Rc::new(
        move |info: IngestInfo, ctl: SinkControl| -> Result<Rc<dyn MediaSink>, SinkError> {
            // main.ts:99: before the pipeline can produce changes.
            if info.record
                && let Some(r) = &recorder
            {
                r.track(&info.connection_id, &info.stream_id);
            }
            let output = store.output(&info.connection_id, &info.stream_id);
            // `pipelineTranscode(transcode, info)` (transcode/index.ts:49).
            let transcode = pipeline_transcode(&transcode, &info);
            let child = logger.child(&[
                ("connectionId", json!(info.connection_id)),
                ("streamId", json!(info.stream_id)),
            ]);
            let pipeline = create_media_pipeline(
                PipelineDeps {
                    hls: config.hls.clone(),
                    logger: child,
                    add_rendition: Some(output.factory()),
                    output: output as Rc<dyn PipelineOutput>,
                    transcode,
                    now: None,
                    timestamp_tolerance_ms: Some(config.rtmp.timestamp_tolerance_ms as i64),
                    timestamp_jump_ms: Some(config.rtmp.timestamp_jump_ms as i64),
                },
                ctl,
            );
            Ok(Rc::new(pipeline) as Rc<dyn MediaSink>)
        },
    )
}

/// `run(config, configPath)`: starts the engine and returns once every listener is bound and the signal handlers are
/// installed; the engine then lives on the `LocalSet` until `closing` exits the process. An `Err` is a thrown error:
/// the caller prints `error: <text>` and exits with code 1.
pub async fn run(config: Config, config_path: &str) -> Result<(), String> {
    let config = Rc::new(config);
    let logger = create_logger(None, None, Some(config.log.level));
    // R1.3: a panic that escapes any engine task ends the process (the task wrapper calls this handler).
    crate::task::set_uncaught_handler({
        let logger = logger.clone();
        move |msg| {
            logger.error("uncaught error", &[("error", json!(msg))]);
            {
                use std::io::Write;
                let mut e = io::stderr().lock();
                let _ = e.write_all(format!("error: uncaught error: {msg}\n").as_bytes());
                let _ = e.flush();
            }
            log::exit(1);
        }
    });
    let boot_id = new_boot_id();
    logger.info(
        "engine starting",
        &[
            ("nodeId", json!(config.node_id)),
            ("bootId", json!(boot_id)),
        ],
    );

    // Design §2, §4.1 step 1: all TLS material is read and parsed before anything starts; failure exits with code 1.
    let tls = load_all_tls(&config).map_err(|e| e.to_string())?;
    let credentials = Rc::new(Credentials::from_config(&config));
    // P9 design D21: an unusable encoder fails the start (exit code 1, via the caller) with a clear log (main.ts:30-35).
    if let Err(e) = check_encoder_at_start(&ProbeConfig::from(&config.transcode), None).await {
        logger.error(
            "transcode encoder check failed",
            &[
                ("encoder", json!(config.transcode.encoder.as_str())),
                ("error", json!(e)),
            ],
        );
        return Err(e);
    }
    // The metrics exist after the runtime (their gauges read it): the hooks look them up when a session fails or restarts
    // (main.ts:36-38).
    let metrics_cell: Rc<OnceCell<Rc<EngineMetrics>>> = Rc::default();
    let transcode = Rc::new(create_transcode_runtime(
        &config.transcode,
        &logger,
        TranscodeRuntimeOptions {
            hooks: Some(TranscodeHooks {
                failure: {
                    let c = Rc::clone(&metrics_cell);
                    Rc::new(move || {
                        if let Some(m) = c.get() {
                            m.transcoder_failure();
                        }
                    })
                },
                restart: {
                    let c = Rc::clone(&metrics_cell);
                    Rc::new(move || {
                        if let Some(m) = c.get() {
                            m.transcoder_restart();
                        }
                    })
                },
            }),
            ..Default::default()
        },
    ));
    if config.http.shield_secret.is_none() {
        logger.warn(
            "http.shieldSecret is not set: the Shield credential check is disabled",
            &[],
        );
    }

    let late = Rc::new(Late::default());
    // P4 design §3, §4: absent when disabled, so the hot paths pay nothing.
    let metrics: Option<Rc<EngineMetrics>> = config.metrics.enabled.then(|| {
        let (l_conn, l_drain, l_sub, l_max) = (
            Rc::clone(&late),
            Rc::clone(&late),
            Rc::clone(&late),
            Rc::clone(&late),
        );
        let (c_in, c_limit) = (
            Rc::clone(&transcode.capacity),
            Rc::clone(&transcode.capacity),
        );
        Rc::new(create_engine_metrics(EngineMetricSources {
            connections: Box::new(move || {
                l_conn
                    .rtmp
                    .get()
                    .map_or(0.0, |r| r.connection_count() as f64)
            }),
            drain_mode: Box::new(move || l_drain.drain.get().map_or(DrainMode::None, |d| d.mode())),
            subscriptions: Box::new(move || {
                l_sub
                    .metadata
                    .get()
                    .map_or_else(Vec::new, |m| m.subscription_metrics())
            }),
            max_streams: Some(Box::new(move || {
                l_max
                    .rtmp
                    .get()
                    .and_then(|r| r.max_streams())
                    .map(|n| n as f64)
            })),
            transcode: Some(TranscodeSource {
                in_use: Box::new(move || c_in.in_use() as f64),
                limit: Box::new(move || c_limit.limit() as f64),
            }),
            // main.ts:42: only when `config.recording.storage` is set.
            recording: config.recording.storage.is_some().then(|| {
                let l = Rc::clone(&late);
                let max = config.recording.max_buffer_bytes as f64;
                RecordingSource {
                    buffer_bytes: Box::new(move || {
                        l.recorder.get().map_or(0.0, |r| r.buffer_bytes() as f64)
                    }),
                    limit_bytes: Box::new(move || max),
                }
            }),
        }))
    });

    if let Some(m) = &metrics {
        let _ = metrics_cell.set(Rc::clone(m));
    }

    // Design §4.1: node_up is queued first (seq 1); the sender starts only after every listener is bound.
    let events = {
        let creds = Rc::clone(&credentials);
        let mut o = EventSenderOptions::new(
            &config.node_id,
            &boot_id,
            move || creds.current().hook_secret.clone(),
            logger.clone(),
        );
        if let Some(m) = &metrics {
            let (d, f) = (Rc::clone(m), Rc::clone(m));
            o.on_dropped = Some(Box::new(move |n| d.events_dropped(n)));
            o.on_delivery_failed = Some(Box::new(move || f.event_delivery_failed()));
        }
        EventSender::new(config.events.clone(), o)
    };
    let metadata_url = Url::parse(&config.advertise.control_url)
        .and_then(|u| u.join("/v1/metadata/subscribe"))
        .map_err(|e| e.to_string())?;
    events.node_up(&Endpoints {
        media: config.advertise.media_url.clone(),
        control: config.advertise.control_url.clone(),
        metadata: metadata_url.to_string(),
    });

    let store = HlsStore::new(StoreOptions {
        hls: config.hls.clone(),
        logger: Some(logger.clone()),
        mono: None,
    });
    // P3 design §6: the hub observes the store before any listener starts.
    let metadata = Rc::new(MetadataHub::new(MetadataHubOptions {
        node_id: config.node_id.clone(),
        boot_id: boot_id.clone(),
        metadata: config.metadata.clone(),
        store: Rc::new(store.clone()) as Rc<dyn MetadataStore>,
        logger: logger.clone(),
        backlog_threshold_bytes: None,
        mono: None,
    })?);
    let _ = late.metadata.set(Rc::clone(&metadata));
    // P10 D1: with storage configured, the recorder observes the same store; ONE observer calls the hub, then the
    // recorder (main.ts:55-68).
    let recorder: Option<Rc<Recorder>> = config.recording.storage.as_ref().map(|storage| {
        let notify_hub = Rc::clone(&metadata);
        let (dropped, failed) = (metrics.clone(), metrics.clone());
        let recorder = Recorder::new(RecorderOptions {
            store: Rc::new(store.clone()) as Rc<dyn RecorderStore>,
            object_store: create_object_store(storage),
            prefix: storage.prefix().to_string(),
            recording: config.recording.clone(),
            node_id: config.node_id.clone(),
            boot_id: boot_id.clone(),
            notify: Rc::new(move |connection_id, stream_id, message| {
                notify_hub.recording(connection_id, stream_id, &message);
            }),
            on_dropped: Some(Rc::new(move || {
                if let Some(m) = &dropped {
                    m.recording_segment_dropped();
                }
            })),
            on_upload_failure: Some(Rc::new(move || {
                if let Some(m) = &failed {
                    m.recording_upload_failure();
                }
            })),
            logger: Some(logger.clone()),
            mono: None,
        });
        let _ = late.recorder.set(Rc::clone(&recorder));
        recorder
    });
    store.set_observer(Rc::new(FanOut {
        metadata: Rc::clone(&metadata),
        recorder: recorder.clone(),
        logger: logger.clone(),
    }))?;

    let http = create_http_server(HttpServerOptions {
        config: Rc::clone(&config),
        logger: logger.clone(),
        store: store.clone(),
        tls: tls.http,
        credentials: Some(Rc::clone(&credentials)),
        metrics: metrics.clone().map(|m| m as Rc<dyn HttpMetrics>),
        h1: None,
    })?;
    let _ = late.http.set(http.clone());
    let drain = {
        let l = Rc::clone(&late);
        Rc::new(DrainState::new(move |mode| {
            if let Some(r) = l.rtmp.get() {
                r.set_draining(mode != DrainMode::None);
            }
        }))
    };
    let _ = late.drain.set(Rc::clone(&drain));

    let engine = Rc::new(Engine {
        config: Rc::clone(&config),
        logger: logger.clone(),
        events: events.clone(),
        store: store.clone(),
        probe: transcode.probe.clone(),
        late: Rc::clone(&late),
        recorder: recorder.clone(),
        wait_timer: Cell::new(None),
        wait_done: Cell::new(false),
    });
    let mut rtmp_opts = RtmpServerOptions::new(
        Rc::clone(&config),
        config.node_id.clone(),
        boot_id.clone(),
        logger.clone(),
        make_sink_factory(
            Rc::clone(&config),
            logger.clone(),
            store.clone(),
            Rc::clone(&transcode),
            recorder.clone(),
        ),
    );
    rtmp_opts.credentials = Some(Rc::clone(&credentials));
    rtmp_opts.tls = tls.rtmps;
    rtmp_opts.transcode_capacity = Some(Rc::clone(&transcode.capacity));
    if let Some(m) = &metrics {
        let (b, t, a) = (Rc::clone(m), Rc::clone(m), Rc::clone(m));
        rtmp_opts.on_ingest_bytes = Some(Rc::new(move |n| b.ingest_bytes(n)));
        rtmp_opts.on_tcp_rejected = Some(Rc::new(move || t.tcp_rejected()));
        rtmp_opts.on_admission = Some(Rc::new(move |r, s| a.admission(r, s)));
    }
    rtmp_opts.observer = Some(Rc::new(EngineObserver {
        engine: Rc::clone(&engine),
        metrics: metrics.clone(),
    }));
    let rtmp = create_rtmp_server(rtmp_opts)?;
    let _ = late.rtmp.set(rtmp.clone());

    let control = create_control_server(ControlServerOptions {
        config: Rc::clone(&config),
        node_id: config.node_id.clone(),
        boot_id: boot_id.clone(),
        logger: logger.clone(),
        rtmp: Rc::new(rtmp.clone()) as Rc<dyn ControlRtmp>,
        drain: Rc::clone(&drain),
        metadata: Rc::clone(&metadata) as Rc<dyn SubscribeHandler>,
        credentials: Some(Rc::clone(&credentials)),
        metrics: metrics.clone(),
        h1: None,
    });
    let _ = late.control.set(control);
    if let Some(m) = &metrics {
        let _ = late
            .metrics_server
            .set(create_metrics_server(MetricsServerOptions {
                config: config.metrics.clone(),
                logger: logger.clone(),
                registry: Rc::clone(&m.registry),
                h1: None,
            }));
    }

    // P7 design D1: installed before the first listener binds (nothing above awaits). The reload runs synchronously
    // (main.ts:139-140).
    {
        let reloader = create_reloader(ReloadDeps {
            config: Rc::clone(&config),
            credentials: Rc::clone(&credentials),
            http: http.clone(),
            rtmp: rtmp.clone(),
            logger: logger.clone(),
            on_result: metrics
                .clone()
                .map(|m| Box::new(move |ok: bool| m.config_reload(ok)) as Box<dyn Fn(bool)>),
        });
        let path = config_path.to_string();
        on_process_signal(SignalKind::hangup(), move || {
            let _ = reloader.reload(&path);
        })?;
    }

    // Design §6.2. Steps 2..6 run once. R1.12 (design D12): registered before the first listener binds, so a signal sent
    // after the first `listening` line always takes this path. `drain`, `rtmp`, `http`, `control` and `metadata` of
    // `late` are all set above, so an early signal drains (no connections) and goes to `closing`.
    for (kind, name) in [
        (SignalKind::interrupt(), "SIGINT"),
        (SignalKind::terminate(), "SIGTERM"),
    ] {
        let e = Rc::clone(&engine);
        on_process_signal(kind, move || e.on_signal(name))?;
    }

    let h = http
        .listen()
        .await
        .map_err(|e| listen_error_text(&e, &config.http.host, config.http.port))?;
    logger.info(
        "http listening",
        &[("host", json!(h.host)), ("port", json!(h.port))],
    );
    let control = late.control.get().expect("control was just set");
    let c = control
        .listen()
        .await
        .map_err(|e| listen_error_text(&e, &config.control.host, config.control.port))?;
    logger.info(
        "control listening",
        &[("host", json!(c.host)), ("port", json!(c.port))],
    );
    if let Some(ms) = late.metrics_server.get() {
        let m = ms
            .listen()
            .await
            .map_err(|e| listen_error_text(&e, &config.metrics.host, config.metrics.port))?;
        logger.info(
            "metrics listening",
            &[("host", json!(m.host)), ("port", json!(m.port))],
        );
    }
    let r = rtmp
        .listen_labeled()
        .await
        .map_err(|(tls, e)| match (tls, &config.rtmps) {
            (true, Some(s)) => listen_error_text(&e, &s.host, s.port),
            _ => listen_error_text(&e, &config.rtmp.host, config.rtmp.port),
        })?;
    logger.info(
        "rtmp listening",
        &[("host", json!(config.rtmp.host)), ("port", json!(r.port))],
    );
    if let (Some(s), Some(tls_port)) = (&config.rtmps, r.tls_port) {
        logger.info(
            "rtmps listening",
            &[("host", json!(s.host)), ("port", json!(tls_port))],
        );
    }

    events.start();
    Ok(())
}

/// Budget of the shutdown steps in ms: the recorder flush (only when recording storage is configured) + 2 × the flush
/// timeout (metadata, events) + 2000 ms (listener close 1 s, margin 1 s). The watchdog's own `log::exit(1)` (log flush up
/// to 1 s) comes on top, so the process ends within the steps' timeouts + 3 s (the budget + 1 s).
fn shutdown_budget_ms(recording_flush_timeout_ms: Option<u64>, flush_timeout_ms: u64) -> u64 {
    recording_flush_timeout_ms
        .unwrap_or(0)
        .saturating_add(flush_timeout_ms.saturating_mul(2))
        .saturating_add(2000)
}

#[cfg(test)]
mod shutdown_budget_tests {
    use super::shutdown_budget_ms;

    #[test]
    fn budget_without_recording_is_two_flush_timeouts_plus_2s() {
        assert_eq!(shutdown_budget_ms(None, 5000), 12_000);
        assert_eq!(shutdown_budget_ms(None, 0), 2000);
    }

    #[test]
    fn budget_with_recording_adds_the_recording_flush_timeout() {
        assert_eq!(shutdown_budget_ms(Some(10_000), 5000), 22_000);
        assert_eq!(shutdown_budget_ms(Some(0), 1000), 4000);
    }

    #[test]
    fn budget_saturates() {
        assert_eq!(shutdown_budget_ms(Some(u64::MAX), u64::MAX), u64::MAX);
    }
}
