//! Port of `node:src/rtmp/proxy.ts`: PROXY protocol v1/v2 header parser (P5 design §3.3). Pure and incremental.

use super::errors::ProtocolError;
use crate::nodenet;

/// `ProxyResult`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProxyResult {
    NotDone,
    /// `address` is `None` when the header carries no client address: the socket peer address applies.
    Done {
        address: Option<String>,
        rest: Vec<u8>,
    },
}

const V1_PREFIX: &[u8] = b"PROXY ";
const V2_SIGNATURE: [u8; 12] = [
    0x0d, 0x0a, 0x0d, 0x0a, 0x00, 0x0d, 0x0a, 0x51, 0x55, 0x49, 0x54, 0x0a,
];
const V1_MAX: usize = 107;
const V2_MAX_LEN: usize = 4096;
/// Minimum address block length per family: INET, INET6, UNIX.
const V2_MIN_LEN: [usize; 4] = [0, 12, 36, 216];

/// `/^\d{1,5}$/.test(s) && Number(s) <= 65535`
fn is_port(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 5
        && s.bytes().all(|b| b.is_ascii_digit())
        && s.parse::<u32>().is_ok_and(|n| n <= 65535)
}

/// Node's textual form of an IPv6 address (the same inet_ntop form as `socket.remoteAddress`). `new net.SocketAddress`
/// throws `Error [ERR_INVALID_ADDRESS]: Invalid socket address` for a long address with a zone id (see
/// `nodenet::socket_address_ipv6`); the Node parser lets that error out of `push` like a ProtocolError (the server only
/// reads the message), so it is returned as a ProtocolError with the same message.
fn canonical_v6(addr: &str) -> Result<String, ProtocolError> {
    nodenet::socket_address_ipv6(addr).ok_or_else(|| ProtocolError::new("Invalid socket address"))
}

/// `buf.toString("latin1", ...)`
fn latin1(b: &[u8]) -> String {
    b.iter().map(|&c| char::from(c)).collect()
}

#[derive(Default)]
pub struct ProxyParser {
    buf: Vec<u8>,
}

impl ProxyParser {
    pub fn new() -> ProxyParser {
        ProxyParser::default()
    }

    /// Feeds bytes. Returns a ProtocolError on an invalid header.
    pub fn push(&mut self, chunk: &[u8]) -> Result<ProxyResult, ProtocolError> {
        self.buf.extend_from_slice(chunk);
        let buf = &self.buf;
        let n = buf.len();
        if n == 0 {
            return Ok(ProxyResult::NotDone);
        }
        let is_v1 = buf[..n.min(V1_PREFIX.len())] == V1_PREFIX[..n.min(V1_PREFIX.len())];
        let is_v2 = buf[..n.min(V2_SIGNATURE.len())] == V2_SIGNATURE[..n.min(V2_SIGNATURE.len())];
        if is_v1 {
            return v1(buf);
        }
        if is_v2 {
            return v2(buf);
        }
        Err(ProtocolError::new("invalid PROXY header signature"))
    }
}

fn v1(buf: &[u8]) -> Result<ProxyResult, ProtocolError> {
    let Some(lf) = buf.iter().position(|&b| b == 0x0a) else {
        if buf.len() >= V1_MAX {
            return Err(ProtocolError::new("PROXY v1 header too long"));
        }
        return Ok(ProxyResult::NotDone);
    };
    if lf + 1 > V1_MAX {
        return Err(ProtocolError::new("PROXY v1 header too long"));
    }
    if lf < 1 || buf[lf - 1] != 0x0d {
        return Err(ProtocolError::new("PROXY v1 header line must end in CRLF"));
    }
    let line = latin1(&buf[..lf - 1]);
    let rest = buf[lf + 1..].to_vec();
    if line == "PROXY UNKNOWN" || line.starts_with("PROXY UNKNOWN ") {
        return Ok(ProxyResult::Done {
            address: None,
            rest,
        });
    }
    let parts: Vec<&str> = line.split(' ').collect();
    if parts.len() != 6 {
        return Err(ProtocolError::new("malformed PROXY v1 header"));
    }
    let (family, src, dst, src_port, dst_port) = (parts[1], parts[2], parts[3], parts[4], parts[5]);
    if !is_port(src_port) || !is_port(dst_port) {
        return Err(ProtocolError::new("invalid PROXY v1 port"));
    }
    if family == "TCP4" {
        if !nodenet::is_ipv4(src) || !nodenet::is_ipv4(dst) {
            return Err(ProtocolError::new("invalid PROXY v1 address"));
        }
        return Ok(ProxyResult::Done {
            address: Some(src.to_string()),
            rest,
        });
    }
    if family == "TCP6" {
        if !nodenet::is_ipv6(src) || !nodenet::is_ipv6(dst) {
            return Err(ProtocolError::new("invalid PROXY v1 address"));
        }
        return Ok(ProxyResult::Done {
            address: Some(canonical_v6(src)?),
            rest,
        });
    }
    Err(ProtocolError::new("invalid PROXY v1 protocol"))
}

fn v2(buf: &[u8]) -> Result<ProxyResult, ProtocolError> {
    let n = buf.len();
    if n < 13 {
        return Ok(ProxyResult::NotDone);
    }
    if buf[12] >> 4 != 2 {
        return Err(ProtocolError::new("invalid PROXY v2 version"));
    }
    let command = buf[12] & 0x0f;
    if command > 1 {
        return Err(ProtocolError::new("invalid PROXY v2 command"));
    }
    if n < 14 {
        return Ok(ProxyResult::NotDone);
    }
    let family = (buf[13] >> 4) as usize;
    let protocol = buf[13] & 0x0f;
    if family > 3 {
        return Err(ProtocolError::new("invalid PROXY v2 address family"));
    }
    if protocol > 2 {
        return Err(ProtocolError::new("invalid PROXY v2 protocol"));
    }
    if n < 16 {
        return Ok(ProxyResult::NotDone);
    }
    let len = usize::from(u16::from_be_bytes([buf[14], buf[15]]));
    if len > V2_MAX_LEN {
        return Err(ProtocolError::new("PROXY v2 header too long"));
    }
    if len < V2_MIN_LEN[family] {
        return Err(ProtocolError::new("PROXY v2 address block too short"));
    }
    let total = 16 + len;
    if n < total {
        return Ok(ProxyResult::NotDone);
    }
    let rest = buf[total..].to_vec();
    let mut address = None;
    if command == 1 {
        if family == 1 {
            address = Some(format!("{}.{}.{}.{}", buf[16], buf[17], buf[18], buf[19]));
        } else if family == 2 {
            let groups: Vec<String> = (0..8)
                .map(|i| {
                    format!(
                        "{:x}",
                        u16::from_be_bytes([buf[16 + i * 2], buf[17 + i * 2]])
                    )
                })
                .collect();
            address = Some(canonical_v6(&groups.join(":"))?);
        }
    }
    Ok(ProxyResult::Done { address, rest })
}
