//! Port of `test/helpers/audio-source.ts` (P9c T8b): sources with Opus / FLAC / AC-3 audio. FFmpeg 6.1 cannot write them into
//! FLV, so the packets are built into mp4 and read back (ffprobe's packet table for position / size / time, the boxes for the
//! configuration) and sent as E-RTMP enhanced audio next to legacy H.264 video tags.
#![allow(dead_code)]

use std::cell::Cell;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

use bytes::Bytes;
use serde_json::Value;

use super::codec_vectors::{ex_audio, si24};
use super::media::scratch_dir;
use super::rtmp_client::RawRtmpClient;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceAudio {
    Opus,
    Flac,
    Ac3,
}

impl SourceAudio {
    fn name(self) -> &'static str {
        match self {
            SourceAudio::Opus => "opus",
            SourceAudio::Flac => "flac",
            SourceAudio::Ac3 => "ac3",
        }
    }
    fn encoder(self) -> &'static [&'static str] {
        match self {
            SourceAudio::Opus => &["-c:a", "libopus", "-b:a", "96k"],
            SourceAudio::Flac => &["-c:a", "flac"],
            SourceAudio::Ac3 => &["-c:a", "ac3", "-b:a", "192k"],
        }
    }
    fn cc(self) -> &'static str {
        match self {
            SourceAudio::Opus => "Opus",
            SourceAudio::Flac => "fLaC",
            SourceAudio::Ac3 => "ac-3",
        }
    }
}

#[derive(Clone, Debug)]
pub struct VideoPacket {
    pub ts: i64,
    pub cts: i64,
    pub key: bool,
    pub nals: Bytes,
}

#[derive(Clone, Debug)]
pub struct AudioPacket {
    pub ts: i64,
    pub data: Bytes,
}

#[derive(Clone, Debug)]
pub struct AudioSourceData {
    pub codec: SourceAudio,
    pub avc_c: Bytes,
    /// The enhanced SequenceStart payload (OpusHead / `fLaC` + STREAMINFO); none for AC-3.
    pub audio_config: Option<Bytes>,
    pub video: Vec<VideoPacket>,
    pub audio: Vec<AudioPacket>,
    pub seconds: u32,
    pub path: PathBuf,
}

#[derive(Default, Clone, Copy)]
pub struct AudioSourceOpts {
    pub seconds: Option<u32>,
    pub size: Option<&'static str>,
    pub fps: Option<u32>,
    /// Keyframe interval in frames.
    pub gop: Option<u32>,
    pub channels: Option<u32>,
    pub rate: Option<u32>,
    pub freq: Option<u32>,
}

/// `box(buf, type)`: the payload of the first box of that type found in the file.
fn mp4_box<'a>(buf: &'a [u8], ty: &str) -> &'a [u8] {
    let i = buf
        .windows(ty.len())
        .position(|w| w == ty.as_bytes())
        .filter(|i| *i >= 4)
        .unwrap_or_else(|| panic!("no {ty} box"));
    let size = u32::from_be_bytes([buf[i - 4], buf[i - 3], buf[i - 2], buf[i - 1]]) as usize;
    &buf[i + 4..i - 4 + size]
}

/// OpusHead (RFC 7845 §5.1), mapping family 0 (1 or 2 channels).
pub fn opus_head(channels: u8, pre_skip: u16) -> Vec<u8> {
    let mut h = vec![0u8; 19];
    h[..8].copy_from_slice(b"OpusHead");
    h[8] = 1;
    h[9] = channels;
    h[10..12].copy_from_slice(&pre_skip.to_le_bytes());
    h[12..16].copy_from_slice(&48000u32.to_le_bytes());
    h
}

static DIRS: AtomicU32 = AtomicU32::new(0);

pub fn build_audio_source(codec: SourceAudio, o: AudioSourceOpts) -> AudioSourceData {
    let dir = scratch_dir(&format!(
        "audio-src-{}-{}",
        std::process::id(),
        DIRS.fetch_add(1, Ordering::SeqCst)
    ));
    let path = dir.join(format!("src_{}.mp4", codec.name()));
    let seconds = o.seconds.unwrap_or(30);
    let fps = o.fps.unwrap_or(25);
    let channels = o.channels.unwrap_or(2);
    let gop = o.gop.unwrap_or(fps);
    let mut args: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
    ]
    .map(String::from)
    .to_vec();
    args.push(format!(
        "testsrc2=size={}:rate={fps}",
        o.size.unwrap_or("1280x720")
    ));
    args.extend(["-f", "lavfi", "-i"].map(String::from));
    args.push(format!(
        "sine=frequency={}:sample_rate={}",
        o.freq.unwrap_or(440),
        o.rate.unwrap_or(48000)
    ));
    args.extend(["-t".to_string(), seconds.to_string()]);
    args.extend(
        [
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-bf",
            "0",
            "-g",
        ]
        .map(String::from),
    );
    args.push(gop.to_string());
    args.extend(["-keyint_min".to_string(), gop.to_string()]);
    args.extend(["-sc_threshold", "0"].map(String::from));
    args.extend(codec.encoder().iter().map(|s| s.to_string()));
    args.extend(["-ac".to_string(), channels.to_string()]);
    if let Some(r) = o.rate {
        args.extend(["-ar".to_string(), r.to_string()]);
    }
    args.push(path.to_str().unwrap().to_string());
    let r = Command::new("ffmpeg").args(&args).output().expect("ffmpeg");
    if !r.status.success() {
        panic!("ffmpeg failed: {}", String::from_utf8_lossy(&r.stderr));
    }
    let buf = std::fs::read(&path).unwrap();
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_packets",
            "-show_entries",
            "stream=index,codec_type,time_base:packet=stream_index,pts,dts,pos,size,flags",
            "-of",
            "json",
        ])
        .arg(&path)
        .output()
        .expect("ffprobe");
    let probe: Value = serde_json::from_slice(&out.stdout).unwrap();
    let streams = probe["streams"].as_array().unwrap();
    let stream = |i: u64| {
        streams
            .iter()
            .find(|s| s["index"].as_u64() == Some(i))
            .unwrap()
    };
    let tb = |i: u64| -> f64 {
        let t = stream(i)["time_base"].as_str().unwrap();
        let (a, b) = t.split_once('/').unwrap();
        a.parse::<f64>().unwrap() / b.parse::<f64>().unwrap()
    };
    // `Number(v)`: this ffprobe prints pts / dts as JSON numbers and pos / size as strings.
    let num = |v: &Value| -> f64 {
        v.as_f64()
            .unwrap_or_else(|| v.as_str().unwrap().parse::<f64>().unwrap())
    };
    // `Math.round`
    let ms = |v: &Value, i: u64| -> i64 { (num(v) * tb(i) * 1000.0 + 0.5).floor() as i64 };
    let mut video: Vec<VideoPacket> = Vec::new();
    let mut audio: Vec<AudioPacket> = Vec::new();
    for p in probe["packets"].as_array().unwrap() {
        let si = p["stream_index"].as_u64().unwrap();
        let pos = num(&p["pos"]) as usize;
        let size = num(&p["size"]) as usize;
        let data = Bytes::copy_from_slice(&buf[pos..pos + size]);
        if stream(si)["codec_type"] == "video" {
            let dts = ms(&p["dts"], si);
            video.push(VideoPacket {
                ts: dts,
                cts: ms(&p["pts"], si) - dts,
                key: p["flags"].as_str().unwrap().starts_with('K'),
                nals: data,
            });
        } else {
            audio.push(AudioPacket {
                ts: ms(&p["pts"], si),
                data,
            });
        }
    }
    let shift = video[0].ts;
    for v in &mut video {
        v.ts -= shift;
    }
    let kept: Vec<AudioPacket> = audio
        .into_iter()
        .map(|a| AudioPacket {
            ts: a.ts - shift,
            data: a.data,
        })
        .filter(|a| a.ts >= 0)
        .collect();
    let audio_config = match codec {
        SourceAudio::Opus => Some(Bytes::from(opus_head(channels as u8, 312))),
        SourceAudio::Flac => {
            let mut v = b"fLaC".to_vec();
            v.extend_from_slice(&mp4_box(&buf, "dfLa")[4..]);
            Some(Bytes::from(v))
        }
        SourceAudio::Ac3 => None,
    };
    AudioSourceData {
        codec,
        avc_c: Bytes::copy_from_slice(mp4_box(&buf, "avcC")),
        audio_config,
        video,
        audio: kept,
        seconds,
        path,
    }
}

#[derive(Clone, Debug)]
pub struct Msg {
    /// 8 audio, 9 video.
    pub kind: u8,
    pub ts: u32,
    pub body: Bytes,
}

#[derive(Default, Clone, Copy)]
pub struct MessageOpts {
    /// Opus: an empty SequenceStart (the header is synthesized from MultichannelConfig / stereo).
    pub empty_opus_head: bool,
    /// Opus: send a MultichannelConfig packet with this channel count before the SequenceStart.
    pub multichannel: Option<u8>,
}

/// The message sequence of the source: configurations, then video and audio frames interleaved by timestamp.
pub fn audio_source_messages(s: &AudioSourceData, o: MessageOpts) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    let cc = s.codec.cc();
    if let Some(n) = o.multichannel {
        let mut p = vec![2u8, n];
        p.extend(0..n);
        out.push(Msg {
            kind: 8,
            ts: 0,
            body: ex_audio(4, cc, &p),
        });
    }
    if let Some(cfg) = &s.audio_config {
        out.push(Msg {
            kind: 8,
            ts: 0,
            body: ex_audio(0, cc, if o.empty_opus_head { &[] } else { cfg }),
        });
    }
    let mut cfg = vec![0x17u8, 0, 0, 0, 0];
    cfg.extend_from_slice(&s.avc_c);
    out.push(Msg {
        kind: 9,
        ts: 0,
        body: Bytes::from(cfg),
    });
    struct Timed {
        ts: i64,
        order: u8,
        msg: Msg,
    }
    let mut timed: Vec<Timed> = Vec::new();
    for v in &s.video {
        let mut b = vec![if v.key { 0x17u8 } else { 0x27 }, 1];
        b.extend_from_slice(&si24(v.cts as i32));
        b.extend_from_slice(&v.nals);
        timed.push(Timed {
            ts: v.ts,
            order: 0,
            msg: Msg {
                kind: 9,
                ts: v.ts as u32,
                body: Bytes::from(b),
            },
        });
    }
    for a in &s.audio {
        timed.push(Timed {
            ts: a.ts,
            order: 1,
            msg: Msg {
                kind: 8,
                ts: a.ts as u32,
                body: ex_audio(1, cc, &a.data),
            },
        });
    }
    timed.sort_by(|a, b| a.ts.cmp(&b.ts).then(a.order.cmp(&b.order)));
    out.extend(timed.into_iter().map(|t| t.msg));
    out
}

pub struct AudioPublisher {
    pub client: Rc<RawRtmpClient>,
    stop: Rc<Cell<bool>>,
    finished: Rc<Cell<bool>>,
}

impl AudioPublisher {
    pub fn stop(&self) {
        self.stop.set(true);
        self.client.destroy();
    }
    /// True once every message was sent.
    pub fn done(&self) -> bool {
        self.finished.get()
    }
}

/// Publishes the messages at real time over RTMP (on the current `LocalSet`).
pub async fn publish_messages(port: u16, key: &str, msgs: Vec<Msg>) -> AudioPublisher {
    let c = Rc::new(RawRtmpClient::connect(port).await.unwrap());
    c.handshake().await;
    c.start_publish(key, "live");
    c.until(|| c.on_status().is_some(), "publish status", 10000)
        .await
        .unwrap();
    let stop = Rc::new(Cell::new(false));
    let finished = Rc::new(Cell::new(false));
    let t0 = std::time::Instant::now();
    {
        let (c, stop, finished) = (Rc::clone(&c), Rc::clone(&stop), Rc::clone(&finished));
        tokio::task::spawn_local(async move {
            for m in msgs {
                let due = std::time::Duration::from_millis(u64::from(m.ts));
                if let Some(wait) = due.checked_sub(t0.elapsed()) {
                    tokio::time::sleep(wait).await;
                }
                if stop.get() || c.closed() {
                    return;
                }
                c.send_message(
                    if m.kind == 8 { 6 } else { 7 },
                    m.kind,
                    1,
                    i64::from(m.ts),
                    &m.body,
                );
            }
            finished.set(true);
        });
    }
    AudioPublisher {
        client: c,
        stop,
        finished,
    }
}

// ---- synthetic configurations (parser vectors, V9) ----

/// `fLaC` + the STREAMINFO block (type 0, last-block flag set, length 34) of the given rate / channels / bit depth.
pub fn flac_header(rate: u32, channels: u32, bits: u32) -> Vec<u8> {
    let mut info = vec![0u8; 34];
    info[0..2].copy_from_slice(&4096u16.to_be_bytes()); // min / max block size
    info[2..4].copy_from_slice(&4096u16.to_be_bytes());
    // 20 bits rate, 3 bits channels - 1, 5 bits bits per sample - 1, 36 bits total samples
    let packed: u64 =
        (u64::from(rate) << 44) | (u64::from(channels - 1) << 41) | (u64::from(bits - 1) << 36);
    info[10..18].copy_from_slice(&packed.to_be_bytes());
    let mut out = b"fLaC".to_vec();
    out.extend_from_slice(&[0x80, 0, 0, 34]);
    out.extend_from_slice(&info);
    out
}

const AC3_ACMOD_CHANNELS: [u32; 8] = [2, 1, 2, 3, 3, 4, 4, 5];

pub fn ac3_layout(acmod: u32, lfeon: u32) -> u32 {
    AC3_ACMOD_CHANNELS[acmod as usize] + lfeon
}

#[derive(Clone, Copy)]
pub struct Ac3Opts {
    pub fscod: u8,
    pub acmod: u8,
    pub lfeon: u8,
    pub frmsizecod: Option<u8>,
    pub bsid: Option<u8>,
}

impl Ac3Opts {
    pub fn new(fscod: u8, acmod: u8, lfeon: u8) -> Ac3Opts {
        Ac3Opts {
            fscod,
            acmod,
            lfeon,
            frmsizecod: None,
            bsid: None,
        }
    }
}

/// An AC-3 frame header (syncinfo + the BSI up to `lfeon`) followed by filler bytes; only the header is meaningful.
pub fn ac3_frame(o: Ac3Opts) -> Vec<u8> {
    let mut bits: Vec<u8> = Vec::new();
    let mut put = |n: u32, v: u32| {
        for i in 0..n {
            bits.push(((v >> (n - 1 - i)) & 1) as u8);
        }
    };
    put(3, u32::from(o.acmod));
    if (o.acmod & 1) != 0 && o.acmod != 1 {
        put(2, 1); // cmixlev
    }
    if (o.acmod & 4) != 0 {
        put(2, 1); // surmixlev
    }
    if o.acmod == 2 {
        put(2, 0); // dsurmod
    }
    put(1, u32::from(o.lfeon));
    while bits.len() % 8 != 0 || bits.len() < 24 {
        bits.push(0);
    }
    let mut bsi = vec![0u8; bits.len() / 8];
    for (i, b) in bits.iter().enumerate() {
        bsi[i >> 3] |= b << (7 - (i & 7));
    }
    let mut out = vec![
        0x0b,
        0x77,
        0,
        0,
        (o.fscod << 6) | o.frmsizecod.unwrap_or(20),
        o.bsid.unwrap_or(8) << 3,
    ];
    out.extend_from_slice(&bsi);
    out.extend_from_slice(&[0u8; 64]);
    out
}
