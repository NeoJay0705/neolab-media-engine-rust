//! Node `node:net` address behavior the engine's outputs depend on (rule P2). No Node source file.
//!
//! - [`is_ipv4`] / [`is_ipv6`]: `net.isIPv4` / `net.isIPv6` (Node 22 `internal/net.js`: regular expressions, so no leading
//!   zeros in IPv4, an IPv6 zone id `%[0-9a-zA-Z-.:]+` is accepted).
//! - [`socket_address_ipv6`]: the `address` of `new net.SocketAddress({ address, family: "ipv6" })`: the libuv `inet_ntop`
//!   text (longest zero run compressed, `::a.b.c.d` and `::ffff:a.b.c.d` with an embedded IPv4), the zone id dropped.
//!   Rust's `Ipv6Addr` Display differs (`::1.2.3.4` is `::102:304`).
//! - [`peer_address`]: `socket.remoteAddress` of an accepted socket (IPv4 dotted; IPv6 in the libuv form, followed by
//!   `%<interface name>` when the scope id is not zero).

use std::net::SocketAddr;

/// One IPv4 octet of the `net.isIPv4` regular expression: `25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d` (no leading zeros).
fn is_octet(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 3 || !b.iter().all(u8::is_ascii_digit) {
        return false;
    }
    if b.len() > 1 && b[0] == b'0' {
        return false;
    }
    s.parse::<u16>().is_ok_and(|n| n <= 255)
}

/// `net.isIPv4(s)`.
pub fn is_ipv4(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 4 && parts.iter().all(|p| is_octet(p))
}

/// A group of one to four hex digits.
fn parse_group(s: &str) -> Option<u16> {
    if s.is_empty() || s.len() > 4 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(s, 16).ok()
}

/// The groups of one side of the address (`a:b:c`, the last one may be a dotted IPv4); empty text is no group.
fn parse_side(s: &str) -> Option<Vec<u16>> {
    if s.is_empty() {
        return Some(Vec::new());
    }
    let pieces: Vec<&str> = s.split(':').collect();
    let mut out = Vec::new();
    for (i, p) in pieces.iter().enumerate() {
        if i + 1 == pieces.len() && p.contains('.') {
            if !is_ipv4(p) {
                return None;
            }
            let o: Vec<u16> = p.split('.').map(|x| x.parse::<u16>().unwrap()).collect();
            out.push(o[0] << 8 | o[1]);
            out.push(o[2] << 8 | o[3]);
        } else {
            out.push(parse_group(p)?);
        }
    }
    Some(out)
}

/// The 16 bytes of a text accepted by `net.isIPv6` (zone id accepted and ignored), `None` when `net.isIPv6` is false.
pub fn parse_ipv6(s: &str) -> Option<[u8; 16]> {
    let (addr, zone) = match s.find('%') {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    if let Some(z) = zone
        && (z.is_empty()
            || !z
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b':')))
    {
        return None;
    }
    parse_ipv6_addr(addr)
}

/// The 16 bytes of an IPv6 text without zone id.
fn parse_ipv6_addr(addr: &str) -> Option<[u8; 16]> {
    let groups: Vec<u16> = match addr.find("::") {
        None => {
            let g = parse_side(addr)?;
            if g.len() != 8 {
                return None;
            }
            g
        }
        Some(i) => {
            let (head, tail) = (&addr[..i], &addr[i + 2..]);
            // an IPv4 tail only at the very end: the head may not hold a dotted group
            if head.contains('.') || tail.contains("::") {
                return None;
            }
            let h = parse_side(head)?;
            let t = parse_side(tail)?;
            if h.len() + t.len() > 7 {
                return None;
            }
            let mut g = h.clone();
            g.extend(std::iter::repeat_n(0, 8 - h.len() - t.len()));
            g.extend(t);
            g
        }
    };
    let mut out = [0u8; 16];
    for (i, g) in groups.iter().enumerate() {
        out[i * 2] = (g >> 8) as u8;
        out[i * 2 + 1] = *g as u8;
    }
    Some(out)
}

/// `net.isIPv6(s)`.
pub fn is_ipv6(s: &str) -> bool {
    parse_ipv6(s).is_some()
}

/// libuv `inet_ntop6` (the BIND implementation): the first longest run of at least two zero groups becomes `::`; the last
/// 32 bits are written as dotted IPv4 after `::` (run of 6) or `::ffff:` (run of 5 and group 5 = `ffff`).
pub fn ipv6_text(src: &[u8; 16]) -> String {
    let mut words = [0u32; 8];
    for (i, b) in src.iter().enumerate() {
        words[i / 2] |= u32::from(*b) << ((1 - (i % 2)) << 3);
    }
    let (mut best_base, mut best_len) = (-1i32, 0i32);
    let (mut cur_base, mut cur_len) = (-1i32, 0i32);
    for (i, w) in words.iter().enumerate() {
        if *w == 0 {
            if cur_base == -1 {
                cur_base = i as i32;
                cur_len = 1;
            } else {
                cur_len += 1;
            }
        } else if cur_base != -1 {
            if best_base == -1 || cur_len > best_len {
                best_base = cur_base;
                best_len = cur_len;
            }
            cur_base = -1;
        }
    }
    if cur_base != -1 && (best_base == -1 || cur_len > best_len) {
        best_base = cur_base;
        best_len = cur_len;
    }
    if best_base != -1 && best_len < 2 {
        best_base = -1;
    }
    let mut out = String::new();
    for (i, w) in words.iter().enumerate() {
        let i = i as i32;
        if best_base != -1 && i >= best_base && i < best_base + best_len {
            if i == best_base {
                out.push(':');
            }
            continue;
        }
        if i != 0 {
            out.push(':');
        }
        if i == 6 && best_base == 0 && (best_len == 6 || (best_len == 5 && words[5] == 0xffff)) {
            out.push_str(&format!("{}.{}.{}.{}", src[12], src[13], src[14], src[15]));
            break;
        }
        out.push_str(&format!("{w:x}"));
    }
    if best_base != -1 && best_base + best_len == 8 {
        out.push(':');
    }
    out
}

/// `new net.SocketAddress({ address, family: "ipv6" }).address`; `None` when Node throws `ERR_INVALID_ADDRESS`
/// ("Invalid socket address"). libuv (`uv_ip6_addr`) cuts the text at the first `%` and ignores the zone (so, unlike
/// `net.isIPv6`, an empty or arbitrary zone id is accepted); when there is a `%`, the part before it is first copied into a
/// 40-byte buffer, i.e. cut to 39 bytes (a long address with a zone id, e.g. `0000:...:ffff:255.255.255.255%lo`, is
/// invalid; without a zone id there is no such limit).
pub fn socket_address_ipv6(address: &str) -> Option<String> {
    let addr = match address.split_once('%') {
        None => std::borrow::Cow::Borrowed(address),
        Some((a, _)) => {
            let b = a.as_bytes();
            String::from_utf8_lossy(&b[..b.len().min(39)])
        }
    };
    parse_ipv6_addr(&addr).map(|b| ipv6_text(&b))
}

/// The interface name of a scope id (`if_indextoname`), the number when the index has no interface.
fn interface_name(index: u32) -> String {
    let mut buf = [0 as libc::c_char; libc::IF_NAMESIZE];
    // SAFETY: `buf` holds IF_NAMESIZE bytes as `if_indextoname` requires; on success it is a NUL-terminated string.
    let p = unsafe { libc::if_indextoname(index, buf.as_mut_ptr()) };
    if p.is_null() {
        return index.to_string();
    }
    // SAFETY: `p` points to the NUL-terminated string written into `buf`.
    unsafe { std::ffi::CStr::from_ptr(p) }
        .to_string_lossy()
        .into_owned()
}

/// `socket.remoteAddress` of a connection accepted from `addr`.
pub fn peer_address(addr: &SocketAddr) -> String {
    match addr {
        SocketAddr::V4(a) => a.ip().to_string(),
        SocketAddr::V6(a) => {
            let text = ipv6_text(&a.ip().octets());
            match a.scope_id() {
                0 => text,
                id => format!("{text}%{}", interface_name(id)),
            }
        }
    }
}
