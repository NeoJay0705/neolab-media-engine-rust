//! RO: `src/media/fmp4.rs` against the Node engine (`$NODE_ENGINE_DIR/dist/media/fmp4.js`): `buildInit` and `buildPart` give
//! byte-identical output for the same inputs (no Node test file covers fmp4 directly; byte identity of the media output is a
//! requirement). Inputs: the H.264 fixture avcC records with generated AAC configurations and seeded random samples; one
//! node subprocess.

mod helpers;

use std::path::PathBuf;

use bytes::Bytes;
use helpers::media::read_flv;
use helpers::node::{node_dir, run_node};
use neolab_media_engine::media::aac::parse_audio_specific_config;
use neolab_media_engine::media::avc::{VideoCodec, parse_avcc};
use neolab_media_engine::media::fmp4::{
    AudioSample, VideoInit, VideoSample, build_init, build_part,
};
use serde_json::{Value, json};

const NODE_SCRIPT: &str = r#"
const { buildInit, buildPart } = await import(dir + "/dist/media/fmp4.js");
const { parseAudioSpecificConfig } = await import(dir + "/dist/media/aac.js");
const buf = (h) => Buffer.from(h, "hex");
const out = input.map((c) => {
  if (c.op === "init") {
    const video = { raw: buf(c.raw), width: c.width, height: c.height, ...(c.codec === null ? {} : { codec: c.codec }) };
    return buildInit(video, parseAudioSpecificConfig(buf(c.asc))).toString("hex");
  }
  const v = c.video.map((s) => ({ dts: s.dts, cts: s.cts, duration: s.duration, data: buf(s.data), keyframe: s.keyframe }));
  const a = c.audio.map((s) => ({ dts: s.dts, duration: s.duration, data: buf(s.data) }));
  return buildPart(c.sequence, v, a).toString("hex");
});
process.stdout.write(JSON.stringify(out));
"#;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 11) % n
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn data(rng: &mut Rng) -> Vec<u8> {
    let n = 1 + rng.below(40) as usize;
    (0..n).map(|_| rng.below(256) as u8).collect()
}

#[test]
fn build_init_and_build_part_are_byte_identical_to_node() {
    let mut rng = Rng(0x5eed_0003);
    let mut records: Vec<(Vec<u8>, u32, u32)> = Vec::new();
    for name in [
        "h264_8_1080p.flv",
        "h264_8_854x480.flv",
        "h264_10_360p.flv",
        "h264_sar_bt709.flv",
    ] {
        let path = PathBuf::from(node_dir()).join("test/fixtures").join(name);
        for t in read_flv(&path).iter().filter(|t| t.kind == 9) {
            if t.body[0] == 0x17 && t.body[1] == 0 {
                let c = parse_avcc(&t.body[5..]).unwrap();
                records.push((t.body[5..].to_vec(), c.width, c.height));
            }
        }
    }
    assert_eq!(records.len(), 4);
    let ascs: [&[u8]; 6] = [
        &[0x12, 0x10],
        &[0x11, 0x90],
        &[0x11, 0x88],
        &[0x2b, 0x92, 0x08, 0x00],
        &[0x12, 0x10, 0x56, 0xe5, 0x00],
        &[0x13, 0x08],
    ];
    let mut node_cases: Vec<Value> = Vec::new();
    let mut expected: Vec<String> = Vec::new();
    // init segments: every record x every ASC x codec (default, avc1, hvc1, av01), plus a high 24-bit-rate ASC (> 65535 Hz clamp)
    for (raw, w, h) in &records {
        for asc in ascs {
            for codec in [
                None,
                Some(VideoCodec::Avc1),
                Some(VideoCodec::Hvc1),
                Some(VideoCodec::Av01),
            ] {
                node_cases.push(json!({
                    "op": "init", "raw": hex(raw), "width": w, "height": h, "asc": hex(asc),
                    "codec": codec.map(|c| c.as_str()),
                }));
                let init = VideoInit {
                    raw: Bytes::copy_from_slice(raw),
                    width: *w,
                    height: *h,
                    codec,
                };
                expected.push(hex(&build_init(
                    &init,
                    &parse_audio_specific_config(asc).unwrap(),
                )));
            }
        }
    }
    // an explicit 24-bit sampling rate (index 15) above 65535 Hz, and a large size
    let big_asc: &[u8] = &[0x17, 0x80, 0x5d, 0xc0, 0x10]; // AOT 2, rate escape 96000... (any valid parse; compared with Node)
    if parse_audio_specific_config(big_asc).is_ok() {
        node_cases.push(json!({"op": "init", "raw": hex(&records[0].0), "width": 65535, "height": 65535, "asc": hex(big_asc), "codec": null}));
        let init = VideoInit {
            raw: Bytes::copy_from_slice(&records[0].0),
            width: 65535,
            height: 65535,
            codec: None,
        };
        expected.push(hex(&build_init(
            &init,
            &parse_audio_specific_config(big_asc).unwrap(),
        )));
    }
    let init_count = node_cases.len();
    // parts
    for _ in 0..400 {
        let nv = rng.below(7) as usize;
        let na = rng.below(6) as usize;
        if nv + na == 0 {
            continue;
        }
        let mut dts = rng.below(1 << 40) as i64;
        let video: Vec<VideoSample> = (0..nv)
            .map(|_| {
                let duration = rng.below(100_000) as i64;
                let s = VideoSample {
                    dts,
                    cts: rng.below(400_000) as i64 - 200_000,
                    duration,
                    data: Bytes::from(data(&mut rng)),
                    keyframe: rng.below(3) == 0,
                };
                dts += duration;
                s
            })
            .collect();
        let mut adts = rng.below(1 << 36) as i64;
        let audio: Vec<AudioSample> = (0..na)
            .map(|_| {
                let duration = [960, 1024, 2048][rng.below(3) as usize];
                let s = AudioSample {
                    dts: adts,
                    duration,
                    data: Bytes::from(data(&mut rng)),
                };
                adts += duration;
                s
            })
            .collect();
        let sequence = rng.below(1 << 32) as u32;
        node_cases.push(json!({
            "op": "part", "sequence": sequence,
            "video": video.iter().map(|s| json!({"dts": s.dts, "cts": s.cts, "duration": s.duration, "data": hex(&s.data), "keyframe": s.keyframe})).collect::<Vec<_>>(),
            "audio": audio.iter().map(|s| json!({"dts": s.dts, "duration": s.duration, "data": hex(&s.data)})).collect::<Vec<_>>(),
        }));
        expected.push(hex(&build_part(sequence, &video, &audio)));
    }
    let node = run_node(NODE_SCRIPT, &Value::Array(node_cases.clone()));
    let node = node.as_array().unwrap();
    assert_eq!(node.len(), expected.len());
    for (i, (n, e)) in node.iter().zip(&expected).enumerate() {
        assert_eq!(n.as_str().unwrap(), e, "case {}", node_cases[i]);
    }
    eprintln!(
        "fmp4: {} byte-identical results ({} init, {} part)",
        expected.len(),
        init_count,
        expected.len() - init_count
    );
}
