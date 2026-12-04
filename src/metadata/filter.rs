//! Port of `node:src/metadata/filter.ts`: subscription filters of the metadata stream (design P3 §4.1, D2).

use std::collections::HashSet;

use serde_json::Value;

use crate::jsfmt::number_to_f64;

/// FNV-1a, 32 bit, over the UTF-8 bytes of `s`; unsigned (design P3 D2).
pub fn fnv1a32(s: &str) -> u32 {
    let mut h: u32 = 2_166_136_261;
    for b in s.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(16_777_619);
    }
    h
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubscribeFilter {
    StreamIds(HashSet<String>),
    Shard { k: u32, n: u32 },
}

impl SubscribeFilter {
    /// The `kind` of the Node filter object.
    pub fn kind(&self) -> &'static str {
        match self {
            SubscribeFilter::StreamIds(_) => "streamIds",
            SubscribeFilter::Shard { .. } => "shard",
        }
    }
}

/// A stream matches a streamIds filter when it is in the set, a shard filter when fnv1a32(streamId) mod n = k.
pub fn matches_filter(filter: &SubscribeFilter, stream_id: &str) -> bool {
    match filter {
        SubscribeFilter::StreamIds(ids) => ids.contains(stream_id),
        SubscribeFilter::Shard { k, n } => fnv1a32(stream_id) % n == *k,
    }
}

/// `Number.isInteger` of a JSON number.
fn integer(v: &Value) -> Option<f64> {
    let Value::Number(n) = v else {
        return None;
    };
    let f = number_to_f64(n);
    (f.is_finite() && f.fract() == 0.0).then_some(f)
}

/// Validates a subscribe request body (design P3 §4.1); `None` when invalid.
pub fn parse_subscribe_body(text: &str) -> Option<SubscribeFilter> {
    let value: Value = serde_json::from_str(text).ok()?;
    let obj = value.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    let (key, v) = obj.iter().next()?;
    match key.as_str() {
        "streamIds" => {
            let ids = v.as_array()?;
            if ids.is_empty() || ids.len() > 1000 {
                return None;
            }
            let mut set = HashSet::new();
            for x in ids {
                match x {
                    Value::String(s) if !s.is_empty() => {
                        set.insert(s.clone());
                    }
                    _ => return None,
                }
            }
            Some(SubscribeFilter::StreamIds(set))
        }
        "shard" => {
            let sh = v.as_object()?;
            if sh.len() != 2 {
                return None;
            }
            let k = integer(sh.get("k")?)?;
            let n = integer(sh.get("n")?)?;
            if n < 1.0 || n > 65536.0 || k < 0.0 || k >= n {
                return None;
            }
            Some(SubscribeFilter::Shard {
                k: k as u32,
                n: n as u32,
            })
        }
        _ => None,
    }
}
