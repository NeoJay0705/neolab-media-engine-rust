//! Port of the part of `test/helpers/codec-vectors.ts` that the M1 cases of `test/codec-config.test.ts` use: `fixture`.
//! (`BitWriter`, `escapeRbsp`, the HEVC / AV1 builders and the E-RTMP packet builders serve the HEVC / AV1 / enhanced
//! cases, which are M3.)

use std::path::PathBuf;

use super::media::{FlvTag, read_flv};
use super::node::node_dir;

/// `Fixture`: FLV tag bodies in file order (video: the SequenceStart first, then the frames).
pub struct Fixture {
    pub video: Vec<FlvTag>,
    pub audio: Vec<FlvTag>,
}

/// `fixture(name)`: `$NODE_ENGINE_DIR/test/fixtures/<name>.flv`.
pub fn fixture(name: &str) -> Fixture {
    let tags = read_flv(&fixture_path(name));
    Fixture {
        video: tags.iter().filter(|t| t.kind == 9).cloned().collect(),
        audio: tags.iter().filter(|t| t.kind == 8).cloned().collect(),
    }
}

pub fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(node_dir())
        .join("test/fixtures")
        .join(format!("{name}.flv"))
}
