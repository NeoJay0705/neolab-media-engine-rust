//! Port of `node:src/transcode/flvreader.ts`: the incremental FLV reader for one FFmpeg output fd.
//!
//! Ownership (design P1): Node's optional handler callbacks are optional boxed closures; `push` takes the chunk as `Bytes` so
//! that a chunk that completes no buffered data is kept without a copy and the tag bodies are `Bytes` slices (as `subarray`).
//! Timestamps stay JS numbers (`f64`): the session base in ms is `baseTicks / 90`, which need not be an integer.

use std::fmt;

use bytes::{Bytes, BytesMut};

use crate::media::aac::AacConfig;
use crate::media::avc::VideoConfig;
use crate::media::errors::MediaError;
use crate::media::flv::{AudioTag, VideoContext, VideoTag, parse_audio_tag, parse_video_tag};
use crate::media::fmp4::VIDEO_TIMESCALE;

/// One video frame of an output, on the source timeline (90 kHz ticks, the session base added back): `OutputVideoFrame`.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputVideoFrame {
    pub dts: f64,
    pub cts: f64,
    pub keyframe: bool,
    pub data: Bytes,
}

/// `{ ptsMs, data }` of the `audio` handler: `pts_ms` has the session base added back.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputAudioFrame {
    pub pts_ms: f64,
    pub data: Bytes,
}

/// A video configuration handler (`config`).
pub type ConfigHandler = Box<dyn FnMut(&VideoConfig)>;
/// An AAC configuration handler (`audioConfig`).
pub type AudioConfigHandler = Box<dyn FnMut(&AacConfig)>;

/// `FlvReaderHandlers`.
#[derive(Default)]
pub struct FlvReaderHandlers {
    /// A video configuration (the avcC of the output).
    pub config: Option<ConfigHandler>,
    pub video: Option<Box<dyn FnMut(OutputVideoFrame)>>,
    /// T8b: the AAC output of the audio track. `ptsMs` has the session base added back.
    pub audio_config: Option<AudioConfigHandler>,
    pub audio: Option<Box<dyn FnMut(OutputAudioFrame)>>,
}

/// The output is not an FLV the engine understands (a session failure, D16).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlvFormatError {
    pub message: String,
}

impl FlvFormatError {
    pub fn new(message: impl Into<String>) -> FlvFormatError {
        FlvFormatError {
            message: message.into(),
        }
    }
}

impl fmt::Display for FlvFormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FlvFormatError {}

const TAG_AUDIO: u8 = 8;
const TAG_VIDEO: u8 = 9;
const TAG_SCRIPT: u8 = 18;
/// Tags larger than this are not produced by an encoder at these bitrates.
const MAX_TAG_BYTES: usize = 16 * 1024 * 1024;

/// The `kind` constructor argument of `FlvReader`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlvReaderKind {
    Video,
    Audio,
}

impl FlvReaderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FlvReaderKind::Video => "video",
            FlvReaderKind::Audio => "audio",
        }
    }
}

/// Incremental FLV reader for one FFmpeg output fd. It parses with the same parsers as the ingest (`parse_video_tag`,
/// `parse_audio_tag`) and adds the session base back to every timestamp (D15: the Matroska input is rebased, the FLV output
/// is not).
pub struct FlvReader {
    kind: FlvReaderKind,
    base_ms: f64,
    h: FlvReaderHandlers,
    buf: Bytes,
    header_done: bool,
    video_ctx: Option<VideoContext>,
}

impl FlvReader {
    /// `base_ms`: the session base in ms (the first key frame's PTS).
    pub fn new(kind: FlvReaderKind, base_ms: f64, h: FlvReaderHandlers) -> FlvReader {
        FlvReader {
            kind,
            base_ms,
            h,
            buf: Bytes::new(),
            header_done: false,
            video_ctx: None,
        }
    }

    /// Bytes received that do not yet form a complete tag (nonzero at the end of the output = a truncated FLV).
    pub fn pending(&self) -> usize {
        self.buf.len()
    }

    /// `push(chunk)`. A handler that is called for a tag before an error stays called (as in Node).
    pub fn push(&mut self, chunk: Bytes) -> Result<(), FlvFormatError> {
        self.buf = if self.buf.is_empty() {
            chunk
        } else {
            let mut joined = BytesMut::with_capacity(self.buf.len() + chunk.len());
            joined.extend_from_slice(&self.buf);
            joined.extend_from_slice(&chunk);
            joined.freeze()
        };
        let buf = self.buf.clone();
        let mut p = 0usize;
        if !self.header_done {
            if buf.len() < 13 {
                return Ok(());
            }
            if &buf[0..3] != b"FLV" || buf[3] != 1 {
                return Err(FlvFormatError::new("bad FLV header"));
            }
            let data_offset = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]) as usize;
            if !(9..=1024).contains(&data_offset) {
                return Err(FlvFormatError::new("bad FLV header size"));
            }
            if buf.len() < data_offset + 4 {
                return Ok(());
            }
            p = data_offset + 4;
            self.header_done = true;
        }
        loop {
            if buf.len() - p < 11 {
                break;
            }
            let size = (usize::from(buf[p + 1]) << 16)
                | (usize::from(buf[p + 2]) << 8)
                | usize::from(buf[p + 3]);
            if size > MAX_TAG_BYTES {
                return Err(FlvFormatError::new(format!("FLV tag of {size} bytes")));
            }
            if buf.len() - p < 11 + size + 4 {
                break;
            }
            let kind = buf[p] & 0x1f;
            let ts = (u32::from(buf[p + 4]) << 16)
                | (u32::from(buf[p + 5]) << 8)
                | u32::from(buf[p + 6])
                | (u32::from(buf[p + 7]) << 24);
            self.tag(kind, ts, &buf.slice(p + 11..p + 11 + size))?;
            p += 11 + size + 4;
        }
        self.buf = buf.slice(p..);
        Ok(())
    }

    fn tag(&mut self, kind: u8, ts: u32, body: &Bytes) -> Result<(), FlvFormatError> {
        if kind == TAG_SCRIPT {
            return Ok(());
        }
        let media_err = |kind: FlvReaderKind, e: MediaError| {
            FlvFormatError::new(format!("{} tag: {}", kind.as_str(), e.detail))
        };
        if kind == TAG_VIDEO && self.kind == FlvReaderKind::Video {
            match parse_video_tag(body, self.video_ctx.as_ref())
                .map_err(|e| media_err(self.kind, e))?
            {
                VideoTag::Config { config } => {
                    self.video_ctx = Some(VideoContext::from(&config));
                    if let Some(h) = self.h.config.as_mut() {
                        h(&config);
                    }
                }
                VideoTag::Frame {
                    keyframe,
                    cts,
                    data,
                } => {
                    let dts = (f64::from(ts) + self.base_ms) * f64::from(VIDEO_TIMESCALE) / 1000.0;
                    if let Some(h) = self.h.video.as_mut() {
                        h(OutputVideoFrame {
                            dts,
                            cts: (f64::from(cts) * f64::from(VIDEO_TIMESCALE)) / 1000.0,
                            keyframe,
                            data,
                        });
                    }
                }
                _ => {}
            }
        } else if kind == TAG_AUDIO && self.kind == FlvReaderKind::Audio {
            match parse_audio_tag(body, None).map_err(|e| media_err(self.kind, e))? {
                AudioTag::Config { config } => {
                    if let Some(h) = self.h.audio_config.as_mut() {
                        h(&config);
                    }
                }
                AudioTag::Frame { data, .. } => {
                    if let Some(h) = self.h.audio.as_mut() {
                        h(OutputAudioFrame {
                            pts_ms: f64::from(ts) + self.base_ms,
                            data,
                        });
                    }
                }
                _ => {}
            }
        } else {
            return Err(FlvFormatError::new(format!(
                "unexpected FLV tag type {kind} on a {} output",
                self.kind.as_str()
            )));
        }
        Ok(())
    }
}
