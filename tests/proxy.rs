//! RT: translation of `test/proxy.test.ts` (Node engine v0.1.0). Case names follow the Node titles.

mod helpers;

use helpers::proxy::{v1, v2_inet_default, v2_inet6, v2_local, v2_raw, v2_unspec};
use neolab_media_engine::rtmp::errors::ProtocolError;
use neolab_media_engine::rtmp::proxy::{ProxyParser, ProxyResult};

const REST: &[u8] = b"RTMP-after-header";

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

/// `parse(...chunks)`: pushes every chunk; the result of the last push (an error ends it at once).
fn parse(chunks: &[&[u8]]) -> Result<ProxyResult, ProtocolError> {
    let mut p = ProxyParser::new();
    let mut r = ProxyResult::NotDone;
    for c in chunks {
        r = p.push(c)?;
    }
    Ok(r)
}

/// `done(r)`: `{ address, rest }` of a finished result (rest as text).
fn done(r: Result<ProxyResult, ProtocolError>) -> (Option<String>, String) {
    match r.expect("not an error") {
        ProxyResult::NotDone => panic!("not done"),
        ProxyResult::Done { address, rest } => (address, String::from_utf8(rest).unwrap()),
    }
}

fn is_done(r: &ProxyResult) -> bool {
    matches!(r, ProxyResult::Done { .. })
}

fn some(a: &str, rest: &str) -> (Option<String>, String) {
    (Some(a.to_string()), rest.to_string())
}

fn none(rest: &str) -> (Option<String>, String) {
    (None, rest.to_string())
}

/// `bad(...chunks)`: `toThrow(ProtocolError)`.
fn bad(chunks: &[&[u8]]) {
    assert!(
        parse(chunks).is_err(),
        "expected a ProtocolError for {chunks:?}"
    );
}

// ---- V7 PROXY parser: v1 ----

/// Node `test/proxy.test.ts:23`: "TCP4 returns the source address; bytes after the line are rest"
#[test]
fn v1_tcp4_returns_the_source_address_bytes_after_the_line_are_rest() {
    let input = cat(&[&v1("PROXY TCP4 203.0.113.7 10.0.0.1 56324 1935"), REST]);
    assert_eq!(
        done(parse(&[&input])),
        some("203.0.113.7", "RTMP-after-header")
    );
}

/// Node `test/proxy.test.ts:27`: "TCP6 returns the source address in Node's form"
#[test]
fn v1_tcp6_returns_the_source_address_in_nodes_form() {
    assert_eq!(
        done(parse(&[&v1("PROXY TCP6 2001:0DB8:0:0:0:0:0:1 ::1 5 6")])),
        some("2001:db8::1", "")
    );
    assert_eq!(
        done(parse(&[&v1("PROXY TCP6 ::ffff:1.2.3.4 ::1 5 6")])).0,
        Some("::ffff:1.2.3.4".to_string())
    );
}

/// Node `test/proxy.test.ts:32`: "UNKNOWN (bare, with text) -> null"
#[test]
fn v1_unknown_bare_with_text_null() {
    let input = cat(&[&v1("PROXY UNKNOWN"), REST]);
    assert_eq!(done(parse(&[&input])), none("RTMP-after-header"));
    assert_eq!(
        done(parse(&[&v1("PROXY UNKNOWN 1.2.3.4 5.6.7.8 1 2 anything")])),
        none("")
    );
}

/// Node `test/proxy.test.ts:37`: "split across chunks, byte by byte"
#[test]
fn v1_split_across_chunks_byte_by_byte() {
    let all = cat(&[&v1("PROXY TCP4 1.2.3.4 5.6.7.8 1 2"), REST]);
    let mut p = ProxyParser::new();
    let mut r = ProxyResult::NotDone;
    let mut i = 0;
    while i < all.len() && !is_done(&r) {
        r = p.push(&all[i..i + 1]).unwrap();
        i += 1;
    }
    match r {
        ProxyResult::Done { address, rest } => {
            assert_eq!(address, Some("1.2.3.4".to_string()));
            assert_eq!(rest.len(), 0); // done is reached at the LF: nothing was fed beyond it
        }
        ProxyResult::NotDone => panic!("expected done"),
    }
}

/// Node `test/proxy.test.ts:47`: "a line of exactly 107 bytes including CRLF is accepted, 108 is not"
#[test]
fn v1_a_line_of_exactly_107_bytes_including_crlf_is_accepted_108_is_not() {
    let base = "PROXY UNKNOWN ";
    let line107 = format!("{base}{}", "x".repeat(107 - 2 - base.len()));
    assert_eq!(done(parse(&[&v1(&line107)])).0, None);
    bad(&[&v1(&format!("{line107}x"))]);
    // no LF within 107 bytes
    bad(&[format!("{base}{}", "x".repeat(200)).as_bytes()]);
}

/// Node `test/proxy.test.ts:56`: "invalid: bare LF, wrong family, bad address, bad port, wrong field count, garbage signature"
#[test]
fn v1_invalid_bare_lf_wrong_family_bad_address_bad_port_wrong_field_count_garbage_signature() {
    bad(&[b"PROXY TCP4 1.2.3.4 5.6.7.8 1 2\n"]);
    bad(&[&v1("PROXY UDP4 1.2.3.4 5.6.7.8 1 2")]);
    bad(&[&v1("PROXY TCP4 1.2.3 5.6.7.8 1 2")]);
    bad(&[&v1("PROXY TCP4 ::1 5.6.7.8 1 2")]);
    bad(&[&v1("PROXY TCP6 1.2.3.4 ::1 1 2")]);
    bad(&[&v1("PROXY TCP4 1.2.3.4 5.6.7.8 65536 2")]);
    bad(&[&v1("PROXY TCP4 1.2.3.4 5.6.7.8 x 2")]);
    bad(&[&v1("PROXY TCP4 1.2.3.4 5.6.7.8 1")]);
    bad(&[&v1("PROXY TCP4 1.2.3.4 5.6.7.8 1 2 3")]);
    bad(&[b"GET / HTTP/1.1\r\n"]);
    bad(&[b"PROXX "]);
    bad(&[&[0x03]]); // an RTMP C0
}

// ---- V7 PROXY parser: v2 ----

/// Node `test/proxy.test.ts:73`: "INET with a TLV -> source address; rest after the TLV"
#[test]
fn v2_inet_with_a_tlv_source_address_rest_after_the_tlv() {
    let input = cat(&[&v2_inet_default("198.51.100.9"), REST]);
    assert_eq!(
        done(parse(&[&input])),
        some("198.51.100.9", "RTMP-after-header")
    );
}

/// Node `test/proxy.test.ts:77`: "INET6 with a TLV -> Node's textual form"
#[test]
fn v2_inet6_with_a_tlv_nodes_textual_form() {
    let input = cat(&[&v2_inet6([0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x42]), REST]);
    assert_eq!(
        done(parse(&[&input])),
        some("2001:db8::42", "RTMP-after-header")
    );
    assert_eq!(
        done(parse(&[&v2_inet6([0, 0, 0, 0, 0, 0xffff, 0x0102, 0x0304])])).0,
        Some("::ffff:1.2.3.4".to_string())
    );
}

/// Node `test/proxy.test.ts:82`: "LOCAL (with TLV) and UNSPEC (with TLV) -> null"
#[test]
fn v2_local_with_tlv_and_unspec_with_tlv_null() {
    let local = cat(&[&v2_local(true), REST]);
    assert_eq!(done(parse(&[&local])), none("RTMP-after-header"));
    let unspec = cat(&[&v2_unspec(), REST]);
    assert_eq!(done(parse(&[&unspec])), none("RTMP-after-header"));
    assert_eq!(done(parse(&[&v2_local(false)])).0, None);
}

/// Node `test/proxy.test.ts:88`: "UNIX family (216 bytes) -> null"
#[test]
fn v2_unix_family_216_bytes_null() {
    let input = cat(&[&v2_raw(0x21, 0x31, &[0u8; 216], None), REST]);
    assert_eq!(done(parse(&[&input])), none("RTMP-after-header"));
}

/// Node `test/proxy.test.ts:92`: "split across chunks at every position"
#[test]
fn v2_split_across_chunks_at_every_position() {
    let all = cat(&[&v2_inet_default("198.51.100.9"), REST]);
    for cut in 1..all.len() {
        let r = parse(&[&all[..cut], &all[cut..]]);
        assert_eq!(done(r), some("198.51.100.9", "RTMP-after-header"));
    }
}

/// Node `test/proxy.test.ts:100`: "incomplete input is not done"
#[test]
fn v2_incomplete_input_is_not_done() {
    let h = v2_inet_default("198.51.100.9");
    assert!(!is_done(&parse(&[&h[..10]]).unwrap()));
    assert!(!is_done(&parse(&[&h[..20]]).unwrap()));
    assert!(!is_done(&parse(&[&h[..h.len() - 1]]).unwrap()));
}

/// Node `test/proxy.test.ts:107`: "invalid: version, command, family, protocol, too-short blocks, oversized length"
#[test]
fn v2_invalid_version_command_family_protocol_too_short_blocks_oversized_length() {
    bad(&[&v2_raw(0x11, 0x11, &[0u8; 12], None)]); // version 1
    bad(&[&v2_raw(0x22, 0x11, &[0u8; 12], None)]); // command 2
    bad(&[&v2_raw(0x21, 0x41, &[0u8; 12], None)]); // family 4
    bad(&[&v2_raw(0x21, 0x13, &[0u8; 12], None)]); // protocol 3
    bad(&[&v2_raw(0x21, 0x11, &[0u8; 11], None)]); // INET < 12
    bad(&[&v2_raw(0x21, 0x21, &[0u8; 35], None)]); // INET6 < 36
    bad(&[&v2_raw(0x21, 0x31, &[0u8; 215], None)]); // UNIX < 216
    bad(&[&v2_raw(0x21, 0x11, &[], Some(4097))]); // length > 4096, rejected before the body arrives
}

/// Node `test/proxy.test.ts:118`: "a length of 4096 is accepted once the body is complete"
#[test]
fn v2_a_length_of_4096_is_accepted_once_the_body_is_complete() {
    let body = vec![0u8; 4096];
    assert!(is_done(
        &parse(&[&v2_raw(0x21, 0x11, &body, None)]).unwrap()
    ));
    assert!(!is_done(
        &parse(&[&v2_raw(0x21, 0x11, &body[..4000], Some(4096))]).unwrap()
    ));
}

/// Node `test/proxy.test.ts:124`: "a truncated signature that diverges is invalid"
#[test]
fn v2_a_truncated_signature_that_diverges_is_invalid() {
    bad(&[&[0x0d, 0x0a, 0x0d, 0x0b]]);
}
