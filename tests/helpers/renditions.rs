//! Port of `test/helpers/renditions.ts` (the rig of the P9b scheduler / rendition tests) and `test/helpers/replay.ts`
//! (`infoOf`, `replay`). One scheduler, a primary and delayed followers on recording outputs. `canStart` and the audio mode
//! options of the Node rig are not ported (the T6 tests use the defaults: source audio, always `canStart`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use bytes::Bytes;
use neolab_media_engine::log::{Logger, create_logger};
use neolab_media_engine::media::aac::{AacConfig, parse_audio_specific_config};
use neolab_media_engine::media::avc::{VideoConfig, parse_avcc};
use neolab_media_engine::media::cutter::{CutterConfig, Hint};
use neolab_media_engine::media::fmp4::{AudioSample, VideoSample};
use neolab_media_engine::media::pipeline::codec_string;
use neolab_media_engine::media::rendition::{
    AudioFormat, AudioMode, InitInfo, Misalignment, PipelineOutput, PipelinePart,
    PipelineSegmentEnd, PipelineSegmentStart, RenditionOptions, RenditionPipeline, SharedAudio,
};
use neolab_media_engine::media::scheduler::{
    DiscontinuityKind, Scheduler, SchedulerCommand, SchedulerConfig, SchedulerFrame,
};

use super::media::{ffmpeg_flv, read_flv, scratch_dir};

pub const NOW: i64 = 1_700_000_000_000;
pub const PART: i64 = 500 * 90;
pub const SEG: i64 = 2000 * 90;
pub const MAX: i64 = 12 * 90000;
pub const FRAME_MS: i64 = 40; // 25 fps: exact in ms and in 90 kHz ticks
pub const AUDIO_RATE: u32 = 48000;
pub const AUDIO_FRAME: u32 = 1920; // 40 ms at 48 kHz

fn cfg() -> CutterConfig {
    CutterConfig {
        part_target_ticks: PART,
        segment_target_ticks: SEG,
        max_segment_ticks: MAX,
    }
}

/// A recorded `PipelineOutput` event (the recorder drops `init`'s `InitInfo`, like the Node rig's).
#[derive(Clone, Debug)]
pub enum Ev {
    Init { version: u32, bytes: Bytes },
    SegmentStart(PipelineSegmentStart),
    Part(PipelinePart),
    Hint(Hint),
    SegmentEnd(PipelineSegmentEnd),
    End,
}

impl Ev {
    pub fn is_end(&self) -> bool {
        matches!(self, Ev::End)
    }
    pub fn is_hint(&self) -> bool {
        matches!(self, Ev::Hint(_))
    }
    pub fn is_gap_part(&self) -> bool {
        matches!(self, Ev::Part(p) if p.gap)
    }
}

pub type MisalignedCb = Box<dyn Fn(&Misalignment)>;

#[derive(Default)]
pub struct Rec {
    pub events: Rc<RefCell<Vec<Ev>>>,
}

struct RecOut(Rc<RefCell<Vec<Ev>>>);

impl PipelineOutput for RecOut {
    fn init(&self, version: u32, bytes: Bytes, _info: InitInfo) {
        self.0.borrow_mut().push(Ev::Init { version, bytes });
    }
    fn segment_start(&self, s: PipelineSegmentStart) {
        self.0.borrow_mut().push(Ev::SegmentStart(s));
    }
    fn part(&self, p: PipelinePart) {
        self.0.borrow_mut().push(Ev::Part(p));
    }
    fn hint(&self, h: Hint) {
        self.0.borrow_mut().push(Ev::Hint(h));
    }
    fn segment_end(&self, s: PipelineSegmentEnd) {
        self.0.borrow_mut().push(Ev::SegmentEnd(s));
    }
    fn end(&self) {
        self.0.borrow_mut().push(Ev::End);
    }
}

impl Rec {
    pub fn events(&self) -> Vec<Ev> {
        self.events.borrow().clone()
    }
    fn out(&self) -> Rc<dyn PipelineOutput> {
        Rc::new(RecOut(Rc::clone(&self.events)))
    }
}

#[derive(Clone)]
pub struct Configs {
    pub video: VideoConfig,
    pub aac: AacConfig,
}

/// H.264 / AAC configurations from a one-second FFmpeg FLV.
pub fn make_configs() -> Configs {
    let dir = scratch_dir("rendition-rig");
    let f = dir.join("c.flv");
    ffmpeg_flv(&f, "320x240", "30", AUDIO_RATE, 1, 30, None);
    let tags = read_flv(&f);
    let _ = std::fs::remove_file(&f);
    let vc = tags
        .iter()
        .find(|t| t.kind == 9 && t.body[1] == 0)
        .unwrap()
        .body
        .clone();
    let ac = tags
        .iter()
        .find(|t| t.kind == 8 && t.body[1] == 0)
        .unwrap()
        .body
        .clone();
    Configs {
        video: parse_avcc(&vc[5..]).unwrap(),
        aac: parse_audio_specific_config(&ac[2..]).unwrap(),
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Frame {
    /// Output timeline ms (DTS == PTS: no B-frames).
    pub t: i64,
    pub key: bool,
    /// Wall clock ms at which the primary receives it.
    pub wall: i64,
    pub index: usize,
}

/// `count` frames at 25 fps, a keyframe every `key_every` frames (25) and at the first frame after each jump (`by` ms added
/// to all later times).
pub fn make_frames(count: usize, jumps: &[(usize, i64)]) -> Vec<Frame> {
    let mut out = Vec::new();
    let mut shift = 0;
    for i in 0..count {
        let jump = jumps.iter().find(|j| j.0 == i);
        if let Some(j) = jump {
            shift += j.1;
        }
        out.push(Frame {
            t: i as i64 * FRAME_MS + shift,
            key: i % 25 == 0 || jump.is_some(),
            wall: i as i64 * FRAME_MS,
            index: i,
        });
    }
    out
}

pub fn video(f: &Frame) -> VideoSample {
    VideoSample {
        dts: f.t * 90,
        cts: 0,
        duration: 0,
        data: Bytes::from(vec![0, 0, 0, 1, if f.key { 0x65 } else { 0x41 }]),
        keyframe: f.key,
    }
}

pub fn audio_at(t_ms: i64) -> AudioSample {
    AudioSample {
        dts: (t_ms as f64 * f64::from(AUDIO_RATE) / 1000.0).round() as i64,
        duration: i64::from(AUDIO_FRAME),
        data: Bytes::from_static(&[0x21, 0x00]),
    }
}

#[derive(Clone)]
pub struct Node {
    pub r: RenditionPipeline,
    pub rec: Rc<Rec>,
    pub delay: i64,
    pub misaligned: Rc<RefCell<Vec<Misalignment>>>,
}

struct Item {
    wall: i64,
    order: u8,
    seq: usize,
    f: Box<dyn FnOnce()>,
}

pub struct Rig {
    pub scheduler: Rc<Scheduler>,
    pub audio: Rc<SharedAudio>,
    pub primary: Node,
    pub followers: RefCell<Vec<Node>>,
    pub commands: Rc<RefCell<Vec<SchedulerCommand>>>,
    pub logs: Rc<RefCell<Vec<String>>>,
    logger: Logger,
    configs: Configs,
    items: RefCell<Vec<Item>>,
    seq: Cell<usize>,
}

impl Rig {
    pub fn new(configs: Configs) -> Rig {
        let audio = Rc::new(SharedAudio::new(AudioMode::Source));
        audio.format.set(AudioFormat {
            rate: AUDIO_RATE,
            frame_samples: AUDIO_FRAME,
        });
        let scheduler = Rc::new(Scheduler::new(SchedulerConfig {
            part_target_ticks: PART,
            segment_target_ticks: SEG,
            max_segment_ticks: MAX,
            now: Box::new(|| NOW),
            can_start: Box::new(|| true),
        }));
        let commands: Rc<RefCell<Vec<SchedulerCommand>>> = Rc::default();
        let c2 = Rc::clone(&commands);
        let _ = scheduler.subscribe(
            Rc::new(move |c: &SchedulerCommand| c2.borrow_mut().push(c.clone())),
            false,
        );
        let logs: Rc<RefCell<Vec<String>>> = Rc::default();
        let l2 = Rc::clone(&logs);
        let logger = create_logger(
            Some(Rc::new(move |l: &str| l2.borrow_mut().push(l.to_string()))),
            None,
            None,
        );
        let primary = Self::node(&scheduler, &audio, &logger, &configs, false, 0, false, None);
        let p = primary.r.clone();
        let _ = scheduler.subscribe(
            Rc::new(move |c: &SchedulerCommand| p.command(c.clone()).unwrap()),
            false,
        );
        Rig {
            scheduler,
            audio,
            primary,
            followers: RefCell::new(Vec::new()),
            commands,
            logs,
            logger,
            configs,
            items: RefCell::new(Vec::new()),
            seq: Cell::new(0),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn node(
        scheduler: &Rc<Scheduler>,
        audio: &Rc<SharedAudio>,
        logger: &Logger,
        configs: &Configs,
        delayed: bool,
        delay: i64,
        report_disc_before: bool,
        on_misaligned: Option<MisalignedCb>,
    ) -> Node {
        let rec = Rc::new(Rec::default());
        let misaligned: Rc<RefCell<Vec<Misalignment>>> = Rc::default();
        let m2 = Rc::clone(&misaligned);
        let sch = Rc::clone(scheduler);
        let rp = RenditionPipeline::new(RenditionOptions {
            cfg: cfg(),
            logger: logger.clone(),
            output: rec.out(),
            audio: Rc::clone(audio),
            delayed,
            report_disc_before,
            on_misaligned: Some(Box::new(move |m: &Misalignment| {
                m2.borrow_mut().push(*m);
                if let Some(f) = &on_misaligned {
                    f(m);
                }
            })),
            on_published: if delayed {
                None
            } else {
                Some(Box::new(move || sch.mark_published()))
            },
            on_segment_start: None,
        });
        rp.set_configs(Some(configs.video.clone()), Some(configs.aac.clone()));
        Node {
            r: rp,
            rec,
            delay,
            misaligned,
        }
    }

    /// A delayed follower: subscribed to the scheduler now (it follows from the next `start`).
    pub fn add_follower(&self, delay: i64) -> Node {
        let n = Self::node(
            &self.scheduler,
            &self.audio,
            &self.logger,
            &self.configs,
            true,
            delay,
            true,
            None,
        );
        let r = n.r.clone();
        let _ = self.scheduler.subscribe(
            Rc::new(move |c: &SchedulerCommand| r.command(c.clone()).unwrap()),
            false,
        );
        self.followers.borrow_mut().push(n.clone());
        n
    }

    fn push(&self, wall: i64, order: u8, f: Box<dyn FnOnce()>) {
        let seq = self.seq.get();
        self.seq.set(seq + 1);
        self.items.borrow_mut().push(Item {
            wall,
            order,
            seq,
            f,
        });
    }

    /// Runs `f` at wall time `wall` (before the frames of that time).
    pub fn at(&self, wall: i64, f: impl FnOnce() + 'static) {
        self.push(wall, 0, Box::new(f));
    }

    /// `rig.at(wall, () => rig.scheduler.sourceDiscontinuity("jump"))`.
    pub fn at_jump(&self, wall: i64) {
        let s = Rc::clone(&self.scheduler);
        self.at(wall, move || {
            s.source_discontinuity(DiscontinuityKind::Jump)
        });
    }

    /// The primary receives frame `f` (source audio: one 40 ms AAC sample first).
    fn primary_frame(
        scheduler: &Scheduler,
        audio: &SharedAudio,
        primary: &RenditionPipeline,
        f: &Frame,
    ) {
        if audio.mode.get() == AudioMode::Source {
            audio.push(audio_at(f.t)).unwrap();
        }
        let v = video(f);
        if let Some(r) = scheduler.frame(SchedulerFrame {
            dts: v.dts,
            pts: v.dts + v.cts,
            keyframe: v.keyframe,
        }) {
            panic!("{r}");
        }
        if scheduler.open() {
            primary.push_video(v).unwrap();
        }
    }

    /// The primary's frames at their wall time.
    pub fn feed_primary(&self, frames: &[Frame]) {
        for f in frames {
            let (s, a, p, f) = (
                Rc::clone(&self.scheduler),
                Rc::clone(&self.audio),
                self.primary.r.clone(),
                *f,
            );
            self.push(
                f.wall,
                1,
                Box::new(move || Self::primary_frame(&s, &a, &p, &f)),
            );
        }
    }

    /// `node`'s own input: every frame, `node.delay` ms after the primary receives it.
    pub fn feed(&self, node: &Node, frames: &[Frame]) {
        for f in frames {
            let (r, f) = (node.r.clone(), *f);
            self.push(
                f.wall + node.delay,
                2,
                Box::new(move || r.push_video(video(&f)).unwrap()),
            );
        }
    }

    /// Executes everything queued, in wall-clock order (actions, then the primary, then followers at the same wall time).
    pub fn run(&self) {
        let mut items: Vec<Item> = std::mem::take(&mut *self.items.borrow_mut());
        items.sort_by_key(|i| (i.wall, i.order, i.seq));
        for it in items {
            (it.f)();
        }
    }

    /// Connection close: the scheduler closes, then every rendition.
    pub fn close(&self) {
        self.scheduler.close();
        self.primary.r.close().unwrap();
        for n in self.followers.borrow().iter() {
            n.r.close().unwrap();
        }
    }
}

// ---- replay.ts ----

/// The `InitInfo` the pipeline gives its output for the rig's configurations.
pub fn info_of(c: &Configs) -> InitInfo {
    InitInfo {
        codecs: codec_string(Some(&c.video.codec_string), &c.video.raw, &c.aac),
        width: c.video.width,
        height: c.video.height,
        channels: c.aac.channels,
        sample_rate: c.aac.output_sample_rate,
    }
}

/// Applies one recorded event to an output.
pub fn apply_ev(out: &dyn PipelineOutput, e: &Ev, info: &InitInfo) {
    match e {
        Ev::Init { version, bytes } => out.init(*version, bytes.clone(), info.clone()),
        Ev::SegmentStart(s) => out.segment_start(s.clone()),
        Ev::Part(p) => out.part(p.clone()),
        Ev::Hint(h) => out.hint(*h),
        Ev::SegmentEnd(s) => out.segment_end(s.clone()),
        Ev::End => out.end(),
    }
}

/// Applies `events[from, to)`.
pub fn replay(out: &dyn PipelineOutput, events: &[Ev], info: &InitInfo, from: usize, to: usize) {
    for e in &events[from..to] {
        apply_ev(out, e, info);
    }
}
