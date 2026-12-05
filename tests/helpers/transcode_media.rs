//! Port of `node:test/helpers/transcode-media.ts`: `encodedClip`, an H.264 FLV (libx264, no audio) from FFmpeg, read with the
//! engine's `FlvReader`: its configuration and frames.

use std::cell::RefCell;
use std::process::Command;
use std::rc::Rc;

use bytes::Bytes;
use neolab_media_engine::media::avc::VideoConfig;
use neolab_media_engine::transcode::flvreader::{
    FlvReader, FlvReaderHandlers, FlvReaderKind, OutputVideoFrame,
};

/// The options of `encodedClip` (`None` = the Node default).
#[derive(Default, Clone)]
pub struct ClipOptions {
    pub size: Option<&'static str>,
    pub fps: Option<u32>,
    pub seconds: Option<u32>,
    pub gop: Option<u32>,
    pub base_ms: Option<f64>,
    pub bframes: Option<u32>,
}

pub struct EncodedClip {
    pub config: VideoConfig,
    pub frames: Vec<OutputVideoFrame>,
    pub flv: Bytes,
}

pub fn encoded_clip(o: &ClipOptions) -> EncodedClip {
    let args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!(
            "testsrc2=size={}:rate={}",
            o.size.unwrap_or("320x240"),
            o.fps.unwrap_or(30)
        ),
        "-t".into(),
        o.seconds.unwrap_or(2).to_string(),
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        "ultrafast".into(),
        "-bf".into(),
        o.bframes.unwrap_or(0).to_string(),
        "-g".into(),
        o.gop.unwrap_or(30).to_string(),
        "-sc_threshold".into(),
        "0".into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-an".into(),
        "-flvflags".into(),
        "no_duration_filesize".into(),
        "-f".into(),
        "flv".into(),
        "pipe:1".into(),
    ];
    let r = Command::new("ffmpeg").args(&args).output().expect("ffmpeg");
    assert!(
        r.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&r.stderr)
    );
    let flv = Bytes::from(r.stdout);
    let frames: Rc<RefCell<Vec<OutputVideoFrame>>> = Rc::default();
    let config: Rc<RefCell<Option<VideoConfig>>> = Rc::default();
    let (cfg, fr) = (Rc::clone(&config), Rc::clone(&frames));
    let mut reader = FlvReader::new(
        FlvReaderKind::Video,
        o.base_ms.unwrap_or(0.0),
        FlvReaderHandlers {
            config: Some(Box::new(move |c| *cfg.borrow_mut() = Some(c.clone()))),
            video: Some(Box::new(move |f| fr.borrow_mut().push(f))),
            ..Default::default()
        },
    );
    reader.push(flv.clone()).expect("read the clip");
    drop(reader);
    let config = config
        .borrow_mut()
        .take()
        .expect("no configuration in the clip");
    let frames = frames.take();
    EncodedClip {
        config,
        frames,
        flv,
    }
}
