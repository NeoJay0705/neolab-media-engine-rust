//! Media parsing and cutting (design §5; M3: `hevc`, `av1`, `srcaudio` and the E-RTMP parts of `flv`).

pub mod aac;
pub mod av1;
pub mod avc;
pub mod bits;
pub mod cutter;
pub mod errors;
pub mod flv;
pub mod fmp4;
pub mod hevc;
pub mod pipeline;
pub mod rendition;
pub mod scheduler;
pub mod srcaudio;
pub mod timeline;

/// `Math.round(x)`: the nearest integer, ties toward +Infinity (Rust's `f64::round` rounds ties away from zero).
pub fn js_round(x: f64) -> f64 {
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}
