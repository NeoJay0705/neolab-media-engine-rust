//! Port of `node:src/hls/playlist.ts`: media playlist and multivariant playlist rendering.
//!
//! Spec notes of the Node file apply unchanged (draft-pantos-hls-rfc8216bis-22): EXT-X-VERSION 6; EXT-X-INDEPENDENT-SEGMENTS;
//! EXT-X-PART-INF / PART-HOLD-BACK = 3 x PART-TARGET; parts are listed for a segment while the media after it, up to the
//! end of the playlist, is at most 3 x TARGETDURATION; no PRELOAD-HINT with ENDLIST; gap parts are `GAP=YES` and a segment
//! with any gap part has `#EXT-X-GAP` immediately before its EXTINF.
//!
//! P2: numbers go through `jsfmt::to_fixed` (`Number.prototype.toFixed`), the date through `log::iso_string`
//! (`new Date(ms).toISOString()`).

use super::store::{MasterEntry, PlaylistView, SegmentRec, segment_has_gap};
use crate::jsfmt::to_fixed;
use crate::log::iso_string;

pub const EXT_X_VERSION: u32 = 6;

fn num(n: f64) -> String {
    to_fixed(n, 5)
}

pub fn init_uri(version: u32) -> String {
    format!("init-{version}.mp4")
}
pub fn segment_uri(msn: u64) -> String {
    format!("seg-{msn}.m4s")
}
pub fn part_uri(msn: u64, index: u32) -> String {
    format!("part-{msn}.{index}.m4s")
}

pub(crate) fn segment_duration(s: &SegmentRec) -> f64 {
    if s.complete {
        s.duration_sec
    } else {
        // `reduce((n, p) => n + p.durationSec, 0)`: left fold from 0
        s.parts.iter().fold(0.0, |n, p| n + p.duration_sec)
    }
}

pub fn render_playlist(v: &PlaylistView) -> String {
    let mut out: Vec<String> = vec![
        "#EXTM3U".to_string(),
        format!("#EXT-X-VERSION:{EXT_X_VERSION}"),
        "#EXT-X-INDEPENDENT-SEGMENTS".to_string(),
        format!("#EXT-X-TARGETDURATION:{}", v.target_duration),
        format!(
            "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK={}",
            num(3.0 * v.part_target_sec)
        ),
        format!("#EXT-X-PART-INF:PART-TARGET={}", num(v.part_target_sec)),
        format!("#EXT-X-MEDIA-SEQUENCE:{}", v.media_sequence),
        format!("#EXT-X-DISCONTINUITY-SEQUENCE:{}", v.discontinuity_sequence),
    ];

    // Parts are listed for a segment while the playlist after it is at most 3 x TARGETDURATION long.
    let segs = &v.segments;
    let mut list_parts = vec![false; segs.len()];
    let mut following = 0.0_f64;
    for i in (0..segs.len()).rev() {
        list_parts[i] = following <= 3.0 * v.target_duration as f64;
        following += segment_duration(&segs[i]);
    }

    for (i, s) in segs.iter().enumerate() {
        let prev = if i == 0 { None } else { segs.get(i - 1) };
        if s.discontinuity {
            out.push("#EXT-X-DISCONTINUITY".to_string());
        }
        if prev.is_none()
            || s.discontinuity
            || prev.is_some_and(|p| p.init_version != s.init_version)
        {
            out.push(format!("#EXT-X-MAP:URI=\"{}\"", init_uri(s.init_version)));
        }
        if prev.is_none() || s.discontinuity {
            out.push(format!(
                "#EXT-X-PROGRAM-DATE-TIME:{}",
                iso_string(s.program_date_time)
            ));
        }
        if list_parts[i] {
            for p in &s.parts {
                out.push(format!(
                    "#EXT-X-PART:DURATION={},URI=\"{}\"{}{}",
                    num(p.duration_sec),
                    part_uri(s.msn, p.index),
                    if p.independent {
                        ",INDEPENDENT=YES"
                    } else {
                        ""
                    },
                    if p.gap { ",GAP=YES" } else { "" }
                ));
            }
        }
        if s.complete {
            if segment_has_gap(s) {
                out.push("#EXT-X-GAP".to_string());
            }
            out.push(format!("#EXTINF:{},", num(s.duration_sec)));
            out.push(segment_uri(s.msn));
        }
    }

    if v.ended {
        out.push("#EXT-X-ENDLIST".to_string());
    } else if let Some(h) = v.hint {
        out.push(format!(
            "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"{}\"",
            part_uri(h.msn, h.index)
        ));
    }
    out.join("\n") + "\n"
}

/// The multivariant playlist of a connection (P9 D12): one variant per entry, URIs `uri_prefix` + the rendition's
/// directory + `llhls.m3u8` (relative to the master playlist when the prefix is empty).
pub fn render_master(entries: &[MasterEntry], uri_prefix: &str) -> String {
    let mut out: Vec<String> = vec![
        "#EXTM3U".to_string(),
        format!("#EXT-X-VERSION:{EXT_X_VERSION}"),
        "#EXT-X-INDEPENDENT-SEGMENTS".to_string(),
    ];
    for e in entries {
        out.push(format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={},CODECS=\"{}\",RESOLUTION={}x{}{}",
            e.bandwidth,
            e.codecs,
            e.width,
            e.height,
            if e.frame_rate > 0.0 {
                format!(",FRAME-RATE={}", to_fixed(e.frame_rate, 3))
            } else {
                String::new()
            }
        ));
        out.push(format!("{uri_prefix}{}llhls.m3u8", e.dir));
    }
    out.join("\n") + "\n"
}
