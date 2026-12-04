//! Port of `node:src/rtmp/handshake.ts`: server side of the RTMP handshake, simple and digest ("complex").

use bytes::{Bytes, BytesMut};
use hmac::{Hmac, Mac};
use sha2::Sha256;

use super::errors::ProtocolError;
use crate::log::system_clock;

const HS_SIZE: usize = 1536;
const DIGEST_LEN: usize = 32;

// Keys of the digest ("complex") RTMP handshake. They are public constants of the protocol as deployed by Flash Player /
// Flash Media Server and are used, among others, by nginx-rtmp-module (BSD-2-Clause, repository-root
// ngx_rtmp_handshake.c: ngx_rtmp_client_key / ngx_rtmp_server_key), SRS (MIT) and MediaMTX (MIT).
// Only the constants are taken from there; the implementation below is original.
/// Shared 32-byte tail of both keys.
const KEY_TAIL: [u8; 32] = [
    0xF0, 0xEE, 0xC2, 0x4A, 0x80, 0x68, 0xBE, 0xE8, 0x2E, 0x00, 0xD0, 0xD1, 0x02, 0x9E, 0x7E, 0x57,
    0x6E, 0xEC, 0x5D, 0x2D, 0x29, 0x80, 0x6F, 0xAB, 0x93, 0xB8, 0xE6, 0x36, 0xCF, 0xEB, 0x31, 0xAE,
];
/// "Genuine Adobe Flash Player 001" (30 bytes): the HMAC key of the C1 digest is this prefix only.
const CLIENT_KEY_PREFIX: &[u8] = b"Genuine Adobe Flash Player 001";
/// "Genuine Adobe Flash Media Server 001" (36 bytes): the HMAC key of the S1 digest is this prefix only.
const SERVER_KEY_PREFIX: &[u8] = b"Genuine Adobe Flash Media Server 001";
/// Digest block bases: scheme A has the digest block at 772, scheme B at 8 (searched in this order).
const SCHEME_BASES: [usize; 2] = [772, 8];
/// Version field of our S1 (non-zero marks a digest handshake).
const S1_VERSION: u32 = 0x0405_0001;

fn server_key_full() -> Vec<u8> {
    let mut k = SERVER_KEY_PREFIX.to_vec();
    k.extend_from_slice(&KEY_TAIL);
    k
}

fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut h = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    for p in parts {
        h.update(p);
    }
    h.finalize().into_bytes().into()
}

/// `randomBytes(n)` (the OS random source through the rustls ring provider; only its random source is used, so the
/// deprecation note about post-quantum key exchange does not apply).
#[allow(deprecated)]
fn random_bytes(n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut v)
        .expect("system random source");
    v
}

/// `Date.now() >>> 0`.
fn now_u32() -> u32 {
    system_clock()() as u32
}

/// `timingSafeEqual` on equal-length slices.
fn timing_safe_equal(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Offset of the 32 digest bytes in a 1536-byte C1/S1 for the scheme at `base`.
fn digest_offset(b: &[u8], base: usize) -> usize {
    ((usize::from(b[base])
        + usize::from(b[base + 1])
        + usize::from(b[base + 2])
        + usize::from(b[base + 3]))
        % 728)
        + base
        + 4
}

/// HMAC-SHA256 of a 1536-byte block without the 32 digest bytes at `off`.
fn block_digest(key: &[u8], b: &[u8], off: usize) -> [u8; 32] {
    hmac(key, &[&b[..off], &b[off + DIGEST_LEN..]])
}

fn digest_reply(c1: &[u8]) -> Option<Vec<u8>> {
    let mut found_base = None;
    for base in SCHEME_BASES {
        let off = digest_offset(c1, base);
        let found = &c1[off..off + DIGEST_LEN];
        if timing_safe_equal(found, &block_digest(CLIENT_KEY_PREFIX, c1, off)) {
            found_base = Some((base, found.to_vec()));
            break;
        }
    }
    let (base, client_digest) = found_base?;
    let mut s1 = random_bytes(HS_SIZE);
    s1[0..4].copy_from_slice(&now_u32().to_be_bytes());
    s1[4..8].copy_from_slice(&S1_VERSION.to_be_bytes());
    let off = digest_offset(&s1, base);
    let d = block_digest(SERVER_KEY_PREFIX, &s1, off);
    s1[off..off + DIGEST_LEN].copy_from_slice(&d);
    let mut s2 = random_bytes(HS_SIZE);
    let s2_key = hmac(&server_key_full(), &[&client_digest]);
    let d2 = hmac(&s2_key, &[&s2[..HS_SIZE - DIGEST_LEN]]);
    s2[HS_SIZE - DIGEST_LEN..].copy_from_slice(&d2);
    let mut out = Vec::with_capacity(1 + 2 * HS_SIZE);
    out.push(3);
    out.extend_from_slice(&s1);
    out.extend_from_slice(&s2);
    Some(out)
}

pub struct HandshakeResult {
    /// Bytes to send to the peer (S0+S1+S2), set once when C0+C1 are complete.
    pub reply: Option<Bytes>,
    /// True once C2 has been consumed.
    pub done: bool,
    /// Bytes received after C2 (only meaningful when done).
    pub rest: Bytes,
}

/// Server side of the RTMP handshake: digest (complex) when C1 carries a valid digest, simple otherwise.
#[derive(Default)]
pub struct ServerHandshake {
    buf: BytesMut,
    replied: bool,
    finished: bool,
}

impl ServerHandshake {
    pub fn new() -> ServerHandshake {
        ServerHandshake::default()
    }

    pub fn push(&mut self, data: Bytes) -> Result<HandshakeResult, ProtocolError> {
        if self.finished {
            return Ok(HandshakeResult {
                reply: None,
                done: true,
                rest: data,
            });
        }
        self.buf.extend_from_slice(&data);
        if !self.buf.is_empty() && self.buf[0] != 3 {
            return Err(ProtocolError::new(format!(
                "unsupported RTMP version {}",
                self.buf[0]
            )));
        }
        let mut reply: Option<Bytes> = None;
        if !self.replied && self.buf.len() > HS_SIZE {
            let c1 = &self.buf[1..1 + HS_SIZE];
            // C1 bytes 4..7 (version) zero: simple handshake. Otherwise a valid C1 digest selects the digest handshake.
            let version = u32::from_be_bytes([c1[4], c1[5], c1[6], c1[7]]);
            let digest = if version == 0 { None } else { digest_reply(c1) };
            reply = Some(match digest {
                Some(d) => Bytes::from(d),
                None => {
                    let mut s1 = vec![0u8; HS_SIZE];
                    s1[0..4].copy_from_slice(&now_u32().to_be_bytes()); // time; bytes 4..7 stay zero
                    s1[8..].copy_from_slice(&random_bytes(HS_SIZE - 8));
                    let mut out = Vec::with_capacity(1 + 2 * HS_SIZE);
                    out.push(3);
                    out.extend_from_slice(&s1);
                    out.extend_from_slice(c1); // S0 + S1 + S2 (echo of C1)
                    Bytes::from(out)
                }
            });
            self.replied = true;
        }
        if self.replied && self.buf.len() > 2 * HS_SIZE {
            self.finished = true;
            let rest = self.buf.split_off(1 + 2 * HS_SIZE).freeze();
            self.buf = BytesMut::new();
            return Ok(HandshakeResult {
                reply,
                done: true,
                rest,
            });
        }
        Ok(HandshakeResult {
            reply,
            done: false,
            rest: Bytes::new(),
        })
    }
}
