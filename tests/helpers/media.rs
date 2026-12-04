//! Port of the media helpers of `test/helpers/media.ts` that the T5a tests need: `readFlv`, `ffmpegFlv`.

use std::path::Path;
use std::process::Command;

use bytes::Bytes;

/// `FlvTag`: `type` is the FLV tag type (8 audio, 9 video, 18 script data).
#[derive(Clone, Debug)]
pub struct FlvTag {
    pub kind: u8,
    pub ts: u32,
    pub body: Bytes,
}

/// Reads an FLV file into its tags (header and PreviousTagSize fields skipped).
pub fn read_flv(path: &Path) -> Vec<FlvTag> {
    let buf = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(&buf[0..3], b"FLV", "not an FLV file");
    let mut pos = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]) as usize + 4;
    let mut tags = Vec::new();
    while pos + 11 <= buf.len() {
        let kind = buf[pos];
        let size = (usize::from(buf[pos + 1]) << 16)
            | (usize::from(buf[pos + 2]) << 8)
            | usize::from(buf[pos + 3]);
        let ts = (u32::from(buf[pos + 4]) << 16)
            | (u32::from(buf[pos + 5]) << 8)
            | u32::from(buf[pos + 6])
            | (u32::from(buf[pos + 7]) << 24);
        let end = (pos + 11 + size).min(buf.len());
        let body = Bytes::copy_from_slice(&buf[pos + 11..end]);
        tags.push(FlvTag { kind, ts, body });
        pos += 11 + size + 4;
    }
    tags
}

/// `ffmpegFlv(out, { size, fps, rate, seconds, gop, channels })`: a test-pattern H.264 + sine AAC FLV.
pub fn ffmpeg_flv(
    out: &Path,
    size: &str,
    fps: &str,
    rate: u32,
    seconds: u32,
    gop: u32,
    channels: Option<u32>,
) {
    let mut args: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.push(format!("testsrc=size={size}:rate={fps}"));
    args.extend(["-f", "lavfi", "-i"].map(String::from));
    args.push(format!("sine=frequency=440:sample_rate={rate}"));
    args.extend(["-t".to_string(), seconds.to_string()]);
    args.extend(
        [
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-g",
        ]
        .map(String::from),
    );
    args.push(gop.to_string());
    args.extend(["-sc_threshold", "0", "-c:a", "aac"].map(String::from));
    if let Some(c) = channels {
        args.extend(["-ac".to_string(), c.to_string()]);
    }
    args.extend([
        "-f".to_string(),
        "flv".to_string(),
        out.to_str().unwrap().to_string(),
    ]);
    let r = Command::new("ffmpeg").args(&args).output().expect("ffmpeg");
    assert!(
        r.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&r.stderr)
    );
}
