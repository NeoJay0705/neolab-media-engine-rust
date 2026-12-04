//! Port of `test/helpers/proxy.ts`: PROXY protocol header builders for tests.

/// `v1(line)`: the line, CRLF, as Latin-1 bytes.
pub fn v1(line: &str) -> Vec<u8> {
    let mut b: Vec<u8> = line.chars().map(|c| c as u32 as u8).collect();
    b.extend_from_slice(b"\r\n");
    b
}

const SIG: [u8; 12] = [
    0x0d, 0x0a, 0x0d, 0x0a, 0x00, 0x0d, 0x0a, 0x51, 0x55, 0x49, 0x54, 0x0a,
];

/// A v2 header: `ver_cmd` byte 13, `fam_proto` byte 14, then the length (`len`, default the body length) and `body`.
pub fn v2_raw(ver_cmd: u8, fam_proto: u8, body: &[u8], len: Option<u16>) -> Vec<u8> {
    let mut h = vec![0u8; 16];
    h[..12].copy_from_slice(&SIG);
    h[12] = ver_cmd;
    h[13] = fam_proto;
    h[14..16].copy_from_slice(&len.unwrap_or(body.len() as u16).to_be_bytes());
    h.extend_from_slice(body);
    h
}

/// An unknown TLV of 3 bytes.
fn tlv() -> Vec<u8> {
    vec![0x04, 0x00, 0x03, 0xaa, 0xbb, 0xcc]
}

/// PROXY command, TCP over IPv4, plus one TLV (`with_tlv`).
pub fn v2_inet(src: &str, dst: &str, src_port: u16, dst_port: u16, with_tlv: bool) -> Vec<u8> {
    let mut b = vec![0u8; 12];
    for (i, p) in src.split('.').enumerate() {
        b[i] = p.parse().unwrap();
    }
    for (i, p) in dst.split('.').enumerate() {
        b[4 + i] = p.parse().unwrap();
    }
    b[8..10].copy_from_slice(&src_port.to_be_bytes());
    b[10..12].copy_from_slice(&dst_port.to_be_bytes());
    if with_tlv {
        b.extend(tlv());
    }
    v2_raw(0x21, 0x11, &b, None)
}

/// `v2Inet(src)` with the Node defaults.
pub fn v2_inet_default(src: &str) -> Vec<u8> {
    v2_inet(src, "10.0.0.1", 4000, 1935, true)
}

/// PROXY command, TCP over IPv6 (source as 8 groups, destination `::1`, ports 4000 / 1935), plus one TLV.
pub fn v2_inet6(src: [u16; 8]) -> Vec<u8> {
    let dst = [0u16, 0, 0, 0, 0, 0, 0, 1];
    let mut b = vec![0u8; 36];
    for (i, g) in src.iter().enumerate() {
        b[i * 2..i * 2 + 2].copy_from_slice(&g.to_be_bytes());
    }
    for (i, g) in dst.iter().enumerate() {
        b[16 + i * 2..16 + i * 2 + 2].copy_from_slice(&g.to_be_bytes());
    }
    b[32..34].copy_from_slice(&4000u16.to_be_bytes());
    b[34..36].copy_from_slice(&1935u16.to_be_bytes());
    b.extend(tlv());
    v2_raw(0x21, 0x21, &b, None)
}

pub fn v2_local(with_tlv: bool) -> Vec<u8> {
    v2_raw(0x20, 0x00, &if with_tlv { tlv() } else { Vec::new() }, None)
}

pub fn v2_unspec() -> Vec<u8> {
    v2_raw(0x21, 0x00, &tlv(), None)
}
