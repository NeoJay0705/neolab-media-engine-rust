//! RT: `node:test/transcode-mkv.test.ts` (P9c T8a: the Matroska writer (D15) and the FLV output reader). 7 cases, same names
//! and expected values; the cases that run FFmpeg / ffprobe do so here too.

mod helpers;

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::process::{Command, Stdio};
use std::rc::Rc;

use bytes::Bytes;
use helpers::transcode_media::{ClipOptions, encoded_clip};
use neolab_media_engine::media::avc::VideoCodec;
use neolab_media_engine::transcode::flvreader::{
    FlvFormatError, FlvReader, FlvReaderHandlers, FlvReaderKind, OutputVideoFrame,
};
use neolab_media_engine::transcode::mkv::{
    MkvAudioCodec, MkvAudioTrack, MkvTrack, MkvVideoTrack, MkvWriter, id, size_buf,
};

/// `El`: an element of the walk (`size` `None` = "unknown").
#[derive(Clone, Copy, Debug)]
struct El {
    id: u32,
    size: Option<u64>,
    start: usize,
    end: usize,
}

fn read_id(b: &[u8], p: usize) -> (u32, usize) {
    let len = if b[p] >= 0x80 {
        1
    } else if b[p] >= 0x40 {
        2
    } else if b[p] >= 0x20 {
        3
    } else {
        4
    };
    let mut v = 0u32;
    for i in 0..len {
        v = (v << 8) | u32::from(b[p + i]);
    }
    (v, len)
}

/// Reads the elements at one level; `unknown` size elements extend to the end of the buffer (the only master with unknown size is Segment / Cluster).
fn walk(b: &[u8], start: usize, end: usize) -> Vec<El> {
    let mut out = Vec::new();
    let mut p = start;
    while p < end {
        let (id, len) = read_id(b, p);
        p += len;
        let first = b[p];
        let n = if first >= 0x80 {
            1
        } else if first >= 0x40 {
            2
        } else if first >= 0x20 {
            3
        } else if first >= 0x10 {
            4
        } else if first >= 0x08 {
            5
        } else if first >= 0x04 {
            6
        } else if first >= 0x02 {
            7
        } else {
            8
        };
        let mut v = u64::from(first & (0xffu32 >> n) as u8);
        for i in 1..n {
            v = v * 256 + u64::from(b[p + i]);
        }
        let all_ones = v == (1u64 << (7 * n)) - 1;
        let size = if all_ones { None } else { Some(v) };
        p += n;
        let e = match size {
            None => end,
            Some(s) => p + s as usize,
        };
        out.push(El {
            id,
            size,
            start: p,
            end: e,
        });
        p = e;
    }
    out
}

fn walk_all(b: &[u8]) -> Vec<El> {
    walk(b, 0, b.len())
}

fn uint_of(b: &[u8], e: &El) -> u64 {
    b[e.start..e.end]
        .iter()
        .fold(0u64, |v, x| (v << 8) | u64::from(*x))
}

fn find(els: &[El], id: u32) -> El {
    *els.iter().find(|e| e.id == id).unwrap()
}

struct Run {
    stdout: Vec<u8>,
    stderr: String,
    status: Option<i32>,
}

/// `spawnSync(cmd, args, { input })`.
fn spawn_sync(cmd: &str, args: &[&str], input: &[u8]) -> Run {
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect(cmd);
    let mut stdin = child.stdin.take().unwrap();
    let data = input.to_vec();
    let writer = std::thread::spawn(move || {
        // The child may stop reading before the end (EPIPE is ignored, as spawnSync does).
        let _ = stdin.write_all(&data);
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    Run {
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        status: out.status.code(),
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn clip_320() -> helpers::transcode_media::EncodedClip {
    encoded_clip(&ClipOptions {
        size: Some("320x240"),
        fps: Some(30),
        seconds: Some(2),
        gop: Some(30),
        ..Default::default()
    })
}

fn video_track(raw: &Bytes) -> MkvVideoTrack {
    MkvVideoTrack {
        number: 1,
        codec: VideoCodec::Avc1,
        codec_private: raw.clone(),
        width: 320,
        height: 240,
        default_duration_ns: 33_333_333.0,
    }
}

/// `mkvOf(frames)`: the header and the whole stream.
fn mkv_of(raw: &Bytes, frames: &[OutputVideoFrame]) -> (Vec<u8>, Vec<u8>) {
    let mut w = MkvWriter::new(vec![MkvTrack::Video(video_track(raw))]).unwrap();
    let header = w.header();
    let base = frames[0].dts + frames[0].cts;
    let mut bytes = header.clone();
    for f in frames {
        let pts = ((f.dts + f.cts - base) / 90.0).round() as i64;
        bytes.extend(w.block(1, pts, f.keyframe, &f.data, f.keyframe).unwrap());
    }
    (header, bytes)
}

// ---- describe("mkv writer (D15)") ----

/// transcode-mkv.test.ts:56
#[test]
fn the_header_has_the_ebml_header_a_segment_of_unknown_size_1_byte_0xff_and_the_tracks_before_any_cluster_the_track_carries_codecprivate_size_and_defaultduration()
 {
    let clip = clip_320();
    let (header, _) = mkv_of(&clip.config.raw, &clip.frames);
    let top = walk_all(&header);
    assert_eq!(
        top.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![id::EBML, id::SEGMENT]
    );
    assert_eq!(top[1].size, None);
    assert_eq!(header[top[1].start - 1], 0xff);
    let ebml = walk(&header, top[0].start, top[0].end);
    assert!(ebml.iter().any(|e| e.id == id::DOC_TYPE));
    let doc = find(&ebml, id::DOC_TYPE);
    assert_eq!(&header[doc.start..doc.end], b"matroska");
    let seg = walk(&header, top[1].start, top[1].end);
    assert_eq!(
        seg.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![id::INFO, id::TRACKS]
    );
    let info = walk(&header, seg[0].start, seg[0].end);
    assert_eq!(
        uint_of(&header, &find(&info, id::TIMECODE_SCALE)),
        1_000_000
    );
    let entry = walk(&header, seg[1].start, seg[1].end);
    assert_eq!(
        entry.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![id::TRACK_ENTRY]
    );
    let f = walk(&header, entry[0].start, entry[0].end);
    let field = |i: u32| find(&f, i);
    assert_eq!(uint_of(&header, &field(id::TRACK_NUMBER)), 1);
    assert_eq!(uint_of(&header, &field(id::TRACK_TYPE)), 1);
    let codec_id = field(id::CODEC_ID);
    assert_eq!(
        &header[codec_id.start..codec_id.end],
        b"V_MPEG4/ISO/AVC".as_slice()
    );
    let private = field(id::CODEC_PRIVATE);
    assert_eq!(&header[private.start..private.end], &clip.config.raw[..]);
    assert_eq!(uint_of(&header, &field(id::DEFAULT_DURATION)), 33_333_333);
    let video = field(id::VIDEO);
    let dims = walk(&header, video.start, video.end);
    assert_eq!(uint_of(&header, &find(&dims, id::PIXEL_WIDTH)), 320);
    assert_eq!(uint_of(&header, &find(&dims, id::PIXEL_HEIGHT)), 240);
}

/// transcode-mkv.test.ts:83
#[test]
fn clusters_have_unknown_size_and_a_timecode_a_simpleblock_is_track_vint_int16_relative_time_flags_data_a_new_cluster_starts_at_each_keyframe()
 {
    let clip = clip_320();
    let mut w = MkvWriter::new(vec![MkvTrack::Video(video_track(&clip.config.raw))]).unwrap();
    let k = w.block(1, 1000, true, &[1, 2, 3], true).unwrap();
    let p = w.block(1, 1033, false, &[4, 5], false).unwrap();
    let k2 = w.block(1, 2000, true, &[6], true).unwrap();
    for b in [&k, &k2] {
        assert_eq!(b[0..4], [0x1f, 0x43, 0xb6, 0x75]); // "1f43b675"
        assert_eq!(b[4], 0xff); // unknown size
        assert_eq!(u32::from(b[5]), id::TIMECODE);
    }
    assert_eq!(
        uint_of(
            &k,
            &El {
                id: 0,
                size: Some(2),
                start: 7,
                end: 9
            }
        ),
        1000
    );
    // the first block: A3 <size> 81 (track 1) 00 00 (relative 0) 80 (keyframe) data
    let at = k.iter().position(|b| *b == 0xa3).unwrap();
    assert_eq!(k[at..], [0xa3, 0x87, 0x81, 0x00, 0x00, 0x80, 1, 2, 3]);
    // the second block: no Cluster header, relative 33 ms, no keyframe flag
    assert_eq!(p, [0xa3, 0x86, 0x81, 0x00, 33, 0x00, 4, 5]);
    assert_eq!(size_buf(127).len(), 2); // 0xFF (all ones) is reserved for "unknown"
}

/// transcode-mkv.test.ts:102
#[test]
fn an_audio_track_t8b_input_is_written_with_its_codec_id_codecprivate_rate_channels_and_the_opus_delay_audio_blocks_do_not_start_clusters()
 {
    let clip = clip_320();
    let mut w = MkvWriter::new(vec![
        MkvTrack::Video(video_track(&clip.config.raw)),
        MkvTrack::Audio(MkvAudioTrack {
            number: 2,
            codec: MkvAudioCodec::Opus,
            codec_private: Some(Bytes::from_static(b"OpusHead")),
            sample_rate: 48000,
            channels: 2,
            pre_skip: Some(312),
        }),
    ])
    .unwrap();
    let h = w.header();
    assert!(contains(&h, b"A_OPUS"));
    assert!(contains(&h, b"OpusHead"));
    let first = w.block(1, 0, true, &[1], true).unwrap();
    let a = w.block(2, 5, true, &[9], false).unwrap();
    assert!(!first.is_empty());
    assert_eq!(a, [0xa3, 0x85, 0x82, 0x00, 0x05, 0x80, 9]);
    assert!(w.block(1, -1, true, &[0], false).is_err());
}

/// transcode-mkv.test.ts:114
#[test]
fn ffmpeg_reads_the_stream_from_a_pipe_ffprobe_sees_h_264_320x240_and_decoding_yields_every_frame_without_errors()
 {
    let clip = clip_320();
    let (_, bytes) = mkv_of(&clip.config.raw, &clip.frames);
    let probe = spawn_sync(
        "ffprobe",
        &[
            "-v",
            "error",
            "-f",
            "matroska",
            "-i",
            "pipe:0",
            "-show_streams",
            "-of",
            "json",
        ],
        &bytes,
    );
    assert_eq!(probe.stderr, "");
    let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
    let s = &json["streams"][0];
    assert_eq!(s["codec_name"], "h264");
    assert_eq!(s["width"], 320);
    assert_eq!(s["height"], 240);
    let dec = spawn_sync(
        "ffmpeg",
        &[
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "matroska",
            "-i",
            "pipe:0",
            "-f",
            "null",
            "-",
        ],
        &bytes,
    );
    assert_eq!(dec.stderr, "");
    assert_eq!(dec.status, Some(0));
    let count = spawn_sync(
        "ffprobe",
        &[
            "-v",
            "error",
            "-f",
            "matroska",
            "-i",
            "pipe:0",
            "-count_packets",
            "-show_entries",
            "stream=nb_read_packets",
            "-of",
            "csv=p=0",
        ],
        &bytes,
    );
    let n: usize = String::from_utf8(count.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(n, clip.frames.len());
}

// ---- describe("FLV output reader (D15, D16)") ----

/// transcode-mkv.test.ts:131
#[test]
fn parses_an_ffmpeg_flv_a_configuration_then_frames_with_dts_tag_time_the_session_base_in_ticks_keyframes_every_second()
 {
    let clip = clip_320();
    let base = 5000.0;
    let frames: Rc<RefCell<Vec<OutputVideoFrame>>> = Rc::default();
    let configs = Rc::new(Cell::new(0));
    let (fr, cf) = (Rc::clone(&frames), Rc::clone(&configs));
    FlvReader::new(
        FlvReaderKind::Video,
        base,
        FlvReaderHandlers {
            config: Some(Box::new(move |_| cf.set(cf.get() + 1))),
            video: Some(Box::new(move |f| fr.borrow_mut().push(f))),
            ..Default::default()
        },
    )
    .push(clip.flv.clone())
    .unwrap();
    let frames = frames.borrow();
    assert_eq!(configs.get(), 1);
    assert_eq!(frames.len(), clip.frames.len());
    assert_eq!(frames[0].dts, base * 90.0);
    assert!(frames[1].dts > frames[0].dts);
    let keys: Vec<f64> = frames
        .iter()
        .filter(|f| f.keyframe)
        .map(|f| (f.dts - base * 90.0) / 90.0)
        .collect();
    assert_eq!(keys, vec![0.0, 1000.0]);
    assert!(frames.iter().all(|f| f.cts == 0.0));
}

/// transcode-mkv.test.ts:144
#[test]
fn is_incremental_arbitrary_chunk_boundaries_give_the_same_frames_and_a_truncated_tail_stays_pending()
 {
    let clip = clip_320();
    let a: Rc<RefCell<Vec<OutputVideoFrame>>> = Rc::default();
    let ac = Rc::clone(&a);
    let mut r = FlvReader::new(
        FlvReaderKind::Video,
        0.0,
        FlvReaderHandlers {
            video: Some(Box::new(move |f| ac.borrow_mut().push(f))),
            ..Default::default()
        },
    );
    let mut i = 0;
    while i < clip.flv.len() {
        r.push(clip.flv.slice(i..clip.flv.len().min(i + 37)))
            .unwrap();
        i += 37;
    }
    let got: Vec<(f64, bool, usize)> = a
        .borrow()
        .iter()
        .map(|f| (f.dts, f.keyframe, f.data.len()))
        .collect();
    let want: Vec<(f64, bool, usize)> = clip
        .frames
        .iter()
        .map(|f| (f.dts, f.keyframe, f.data.len()))
        .collect();
    assert_eq!(got, want);
    assert_eq!(r.pending(), 0);
    let mut t = FlvReader::new(FlvReaderKind::Video, 0.0, FlvReaderHandlers::default());
    t.push(clip.flv.slice(0..clip.flv.len() - 5)).unwrap();
    assert!(t.pending() > 0);
}

/// transcode-mkv.test.ts:155
#[test]
fn a_bad_header_an_audio_tag_on_a_video_output_and_a_malformed_video_tag_are_flvformaterrors() {
    let reader = |k| FlvReader::new(k, 0.0, FlvReaderHandlers::default());
    let _: FlvFormatError = reader(FlvReaderKind::Video)
        .push(Bytes::from_static(b"this is not an flv file, no way"))
        .unwrap_err();
    let hdr: Vec<u8> = vec![
        0x46, 0x4c, 0x56, 0x01, 0x01, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x00, 0x00,
    ];
    let tag = |kind: u8, body: &[u8]| -> Vec<u8> {
        let mut h = vec![0u8; 11];
        h[0] = kind;
        h[1] = (body.len() >> 16) as u8;
        h[2] = (body.len() >> 8) as u8;
        h[3] = body.len() as u8;
        let mut out = h;
        out.extend_from_slice(body);
        out.extend_from_slice(&((11 + body.len()) as u32).to_be_bytes());
        out
    };
    let cat = |a: &[u8], b: Vec<u8>| Bytes::from([a, &b[..]].concat());
    let e = reader(FlvReaderKind::Video)
        .push(cat(&hdr, tag(8, &[0xaf, 1, 0x21])))
        .unwrap_err();
    assert!(
        e.message.contains("unexpected FLV tag type 8"),
        "{}",
        e.message
    );
    reader(FlvReaderKind::Video)
        .push(cat(&hdr, tag(9, &[0x17, 1, 0, 0, 0])))
        .unwrap_err();
    let e = reader(FlvReaderKind::Audio)
        .push(cat(&hdr, tag(9, &[0x17, 0, 0, 0, 0])))
        .unwrap_err();
    assert!(
        e.message.contains("unexpected FLV tag type 9"),
        "{}",
        e.message
    );
}
