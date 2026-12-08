//! RT: translation of `test/chunk.test.ts` (Node engine v0.1.0). Case names follow the Node titles.

use std::cell::RefCell;
use std::rc::Rc;

use bytes::Bytes;
use neolab_media_engine::rtmp::chunk::{ChunkParser, ChunkParserOptions, ChunkWriter, RtmpMessage};
use neolab_media_engine::rtmp::errors::ProtocolError;
use neolab_media_engine::rtmp::handshake::ServerHandshake;

fn u24(n: u32) -> Vec<u8> {
    n.to_be_bytes()[1..].to_vec()
}
fn u32be(n: u32) -> Vec<u8> {
    n.to_be_bytes().to_vec()
}
fn fill(n: usize, v: u8) -> Vec<u8> {
    vec![v; n]
}
fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}
/// `Buffer.from(Array.from({ length: n }, f))`
fn seq(n: usize, f: impl Fn(usize) -> u8) -> Vec<u8> {
    (0..n).map(f).collect()
}

/// Chunk builders. basic header for csid < 64.
fn fmt0(
    csid: u8,
    ts: u32,
    len: u32,
    ty: u8,
    sid: u32,
    payload: &[u8],
    ext: Option<u32>,
) -> Vec<u8> {
    cat(&[
        &[csid],
        &u24(if ext.is_none() { ts } else { 0xffffff }),
        &u24(len),
        &[ty],
        &sid.to_le_bytes(),
        &ext.map_or(Vec::new(), u32be),
        payload,
    ])
}
fn fmt1(csid: u8, delta: u32, len: u32, ty: u8, payload: &[u8]) -> Vec<u8> {
    cat(&[&[0x40 | csid], &u24(delta), &u24(len), &[ty], payload])
}
fn fmt2(csid: u8, delta: u32, payload: &[u8]) -> Vec<u8> {
    cat(&[&[0x80 | csid], &u24(delta), payload])
}
fn fmt3(csid: u8, payload: &[u8], ext: Option<u32>) -> Vec<u8> {
    cat(&[&[0xc0 | csid], &ext.map_or(Vec::new(), u32be), payload])
}

type Msgs = Rc<RefCell<Vec<RtmpMessage>>>;

struct Collected {
    parser: Rc<ChunkParser>,
    msgs: Msgs,
}

impl Collected {
    fn push(&self, data: Vec<u8>) -> Result<(), ProtocolError> {
        self.parser.push(Bytes::from(data))
    }
    fn len(&self) -> usize {
        self.msgs.borrow().len()
    }
    fn msg(&self, i: usize) -> RtmpMessage {
        self.msgs.borrow()[i].clone()
    }
    fn timestamps(&self) -> Vec<u32> {
        self.msgs.borrow().iter().map(|m| m.timestamp).collect()
    }
    fn first_bytes(&self) -> Vec<u8> {
        self.msgs.borrow().iter().map(|m| m.payload[0]).collect()
    }
    fn lens(&self) -> Vec<usize> {
        self.msgs.borrow().iter().map(|m| m.payload.len()).collect()
    }
}

fn collect(max: usize) -> Collected {
    let msgs: Msgs = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&msgs);
    let parser = Rc::new(ChunkParser::new(ChunkParserOptions {
        max_message_bytes: max,
        initial_limit: None,
        on_message: Box::new(move |m| sink.borrow_mut().push(m)),
    }));
    Collected { parser, msgs }
}

fn collect_default() -> Collected {
    collect(1 << 20)
}

// ---------------------------------------------------------------- chunk parser

/// Node: "reassembles a message split across chunks, also when fed byte by byte" (test/chunk.test.ts:34)
#[test]
fn reassembles_a_message_split_across_chunks_also_when_fed_byte_by_byte() {
    let payload = seq(300, |i| (i & 0xff) as u8);
    let bytes = cat(&[
        &fmt0(4, 500, 300, 9, 1, &payload[..128], None),
        &fmt3(4, &payload[128..256], None),
        &fmt3(4, &payload[256..], None),
    ]);
    let a = collect_default();
    a.push(bytes.clone()).unwrap();
    assert_eq!(a.len(), 1);
    let m = a.msg(0);
    assert_eq!(
        (m.csid, m.timestamp, m.type_id, m.stream_id),
        (4, 500, 9, 1)
    );
    assert_eq!(m.payload.as_ref(), payload.as_slice());

    let b = collect_default();
    for byte in &bytes {
        b.push(vec![*byte]).unwrap();
    }
    assert_eq!(b.len(), 1);
    assert_eq!(b.msg(0).payload.as_ref(), payload.as_slice());
}

/// Node: "handles an extended timestamp on fmt 0 and on the fmt 3 continuation" (test/chunk.test.ts:53)
#[test]
fn handles_an_extended_timestamp_on_fmt_0_and_on_the_fmt_3_continuation() {
    let ts = 0x01234567;
    let payload = fill(200, 5);
    let c = collect_default();
    c.push(cat(&[
        &fmt0(4, 0, 200, 9, 1, &payload[..128], Some(ts)),
        &fmt3(4, &payload[128..], Some(ts)), // continuation carries the extended timestamp again
    ]))
    .unwrap();
    assert_eq!(c.len(), 1);
    assert_eq!(c.msg(0).timestamp, ts);
    assert_eq!(c.msg(0).payload.as_ref(), payload.as_slice());
    // New message on the same chunk stream via fmt 3 after a fmt 0 header: delta 0, so the timestamp repeats.
    // The extended field is still present (4 bytes) and is consumed.
    // (length is 200, so this starts a new 200-byte message of two chunks)
    c.push(fmt3(4, &fill(128, 1), Some(ts))).unwrap();
    c.push(fmt3(4, &fill(72, 1), Some(ts))).unwrap();
    assert_eq!(c.len(), 2);
    assert_eq!(c.msg(1).timestamp, ts);
}

/// Node: "new fmt 3 message after an extended fmt 0 repeats the absolute timestamp" (test/chunk.test.ts:75)
#[test]
fn new_fmt_3_message_after_an_extended_fmt_0_repeats_the_absolute_timestamp() {
    let c = collect_default();
    c.push(cat(&[
        &fmt0(4, 0, 2, 9, 1, &fill(2, 1), Some(0x01000000)),
        &fmt3(4, &fill(2, 2), Some(0x01000000)),
        &fmt3(4, &fill(2, 3), Some(0x01000000)),
    ]))
    .unwrap();
    assert_eq!(c.timestamps(), vec![0x01000000, 0x01000000, 0x01000000]);
    assert_eq!(c.first_bytes(), vec![1, 2, 3]);
}

/// Node: "new fmt 3 message after an extended fmt 1 / fmt 2 adds the last delta" (test/chunk.test.ts:82)
#[test]
fn new_fmt_3_message_after_an_extended_fmt_1_fmt_2_adds_the_last_delta() {
    let ext_fmt1 = |csid: u8, delta: u32, len: u32, payload: &[u8]| {
        cat(&[
            &[0x40 | csid],
            &u24(0xffffff),
            &u24(len),
            &[9],
            &u32be(delta),
            payload,
        ])
    };
    let ext_fmt2 = |csid: u8, delta: u32, payload: &[u8]| {
        cat(&[&[0x80 | csid], &u24(0xffffff), &u32be(delta), payload])
    };
    const D: u32 = 0x01000000;

    let a = collect_default();
    a.push(cat(&[
        &fmt0(4, 1000, 2, 9, 1, &fill(2, 1), None),
        &ext_fmt1(4, D, 2, &fill(2, 2)),
        &fmt3(4, &fill(2, 3), Some(D)),
        &fmt3(4, &fill(2, 4), Some(D)),
    ]))
    .unwrap();
    assert_eq!(
        a.timestamps(),
        vec![1000, 1000 + D, 1000 + 2 * D, 1000 + 3 * D]
    );

    let b = collect_default();
    b.push(cat(&[
        &fmt0(4, 1000, 2, 9, 1, &fill(2, 1), None),
        &ext_fmt2(4, D, &fill(2, 2)),
        &fmt3(4, &fill(2, 3), Some(D)),
    ]))
    .unwrap();
    assert_eq!(b.timestamps(), vec![1000, 1000 + D, 1000 + 2 * D]);
    assert_eq!(b.lens(), vec![2, 2, 2]);
}

/// Node: "a non-extended fmt 1 / fmt 2 header clears the extended flag" (test/chunk.test.ts:98)
#[test]
fn a_non_extended_fmt_1_fmt_2_header_clears_the_extended_flag() {
    let a = collect_default();
    a.push(cat(&[
        &fmt0(4, 0, 2, 9, 1, &fill(2, 1), Some(0x01000000)),
        &fmt1(4, 5, 2, 9, &fill(2, 2)),
        &fmt3(4, &fill(2, 3), None),
    ]))
    .unwrap();
    assert_eq!(a.timestamps(), vec![0x01000000, 0x01000005, 0x0100000a]);
    assert_eq!(a.first_bytes(), vec![1, 2, 3]);

    let b = collect_default();
    b.push(cat(&[
        &fmt0(4, 0, 2, 9, 1, &fill(2, 1), Some(0x01000000)),
        &fmt2(4, 7, &fill(2, 2)),
        &fmt3(4, &fill(2, 3), None),
    ]))
    .unwrap();
    assert_eq!(b.timestamps(), vec![0x01000000, 0x01000007, 0x0100000e]);
}

/// Node: "an extended-timestamp fmt 3 continuation is mis-framed without the 4 extra bytes" (test/chunk.test.ts:109)
#[test]
fn an_extended_timestamp_fmt_3_continuation_is_mis_framed_without_the_4_extra_bytes() {
    // Guard: the extended field must be consumed; otherwise payload bytes would shift.
    let payload = seq(150, |i| i as u8);
    let c = collect_default();
    c.push(cat(&[
        &fmt0(5, 0, 150, 8, 1, &payload[..128], Some(0xfffffff0)),
        &fmt3(5, &payload[128..], Some(0xfffffff0)),
    ]))
    .unwrap();
    assert_eq!(c.msg(0).payload.as_ref(), payload.as_slice());
    assert_eq!(c.msg(0).timestamp, 0xfffffff0);
}

/// Node: "accumulates fmt 1/2 deltas and reuses the delta for fmt 3 new messages" (test/chunk.test.ts:118)
#[test]
fn accumulates_fmt_1_2_deltas_and_reuses_the_delta_for_fmt_3_new_messages() {
    let c = collect_default();
    c.push(cat(&[
        &fmt0(6, 1000, 2, 9, 1, &fill(2, 1), None),
        &fmt1(6, 33, 3, 9, &fill(3, 2)),
        &fmt2(6, 34, &fill(3, 3)),
        &fmt3(6, &fill(3, 4), None), // new message, delta 34 again
    ]))
    .unwrap();
    assert_eq!(c.timestamps(), vec![1000, 1033, 1067, 1101]);
    assert_eq!(c.lens(), vec![2, 3, 3, 3]);
    assert!(
        c.msgs
            .borrow()
            .iter()
            .all(|m| m.type_id == 9 && m.stream_id == 1)
    );
}

/// Node: "supports 2- and 3-byte basic headers and interleaved chunk streams" (test/chunk.test.ts:133)
#[test]
fn supports_2_and_3_byte_basic_headers_and_interleaved_chunk_streams() {
    let c = collect_default();
    let big = cat(&[
        &[0x00, 200 - 64],
        &u24(7),
        &u24(2),
        &[8, 1, 0, 0, 0],
        &fill(2, 9),
    ]);
    let bigger = cat(&[
        &[0x01, ((1000 - 64) & 0xff) as u8, ((1000 - 64) >> 8) as u8],
        &u24(8),
        &u24(1),
        &[9, 1, 0, 0, 0],
        &fill(1, 9),
    ]);
    c.push(cat(&[&big, &bigger])).unwrap();
    let got: Vec<(u32, u32, u8)> = c
        .msgs
        .borrow()
        .iter()
        .map(|m| (m.csid, m.timestamp, m.type_id))
        .collect();
    assert_eq!(got, vec![(200, 7, 8), (1000, 8, 9)]);
}

/// Node: "interleaves chunks of two multi-chunk messages on two chunk streams" (test/chunk.test.ts:141)
#[test]
fn interleaves_chunks_of_two_multi_chunk_messages_on_two_chunk_streams() {
    let pa = seq(300, |i| (i & 0xff) as u8);
    let pb = seq(300, |i| ((255 - i as i64) & 0xff) as u8);
    let c = collect_default();
    c.push(cat(&[
        &fmt0(4, 10, 300, 9, 1, &pa[..128], None),
        &fmt0(5, 20, 300, 8, 1, &pb[..128], None),
        &fmt3(4, &pa[128..256], None),
        &fmt3(5, &pb[128..256], None),
        &fmt3(4, &pa[256..], None),
        &fmt3(5, &pb[256..], None),
    ]))
    .unwrap();
    let got: Vec<(u32, u32, u8)> = c
        .msgs
        .borrow()
        .iter()
        .map(|m| (m.csid, m.timestamp, m.type_id))
        .collect();
    assert_eq!(got, vec![(4, 10, 9), (5, 20, 8)]);
    assert_eq!(c.msg(0).payload.as_ref(), pa.as_slice());
    assert_eq!(c.msg(1).payload.as_ref(), pb.as_slice());
}

/// Node: "caps the number of chunk streams (64)" (test/chunk.test.ts:160)
#[test]
fn caps_the_number_of_chunk_streams_64() {
    let w = ChunkWriter::new();
    let write = |csid: u32| w.write(csid, 9, 1, 0, &fill(1, 1)).unwrap().to_vec();
    let c = collect_default();
    for csid in 10..10 + 64 {
        c.push(write(csid)).unwrap();
    }
    assert_eq!(c.len(), 64);
    assert!(c.push(write(200)).is_err());
    // Existing chunk streams keep working.
    let again = collect_default();
    for csid in 10..10 + 64 {
        again.push(write(csid)).unwrap();
    }
    assert!(again.push(fmt3(10, &fill(1, 2), None)).is_ok());
}

/// Node: "caps total buffered incomplete-message bytes at 2 x maxMessageBytes" (test/chunk.test.ts:172)
#[test]
fn caps_total_buffered_incomplete_message_bytes_at_2_x_max_message_bytes() {
    let max = 1000; // cap 2000
    let start = |csid: u8| fmt0(csid, 0, max as u32, 9, 1, &fill(128, 1), None);
    let c = collect(max);
    c.push(cat(&[&start(4), &start(5)])).unwrap(); // 256 buffered
    for _ in 0..6 {
        c.push(cat(&[
            &fmt3(4, &fill(128, 1), None),
            &fmt3(5, &fill(128, 1), None),
        ]))
        .unwrap(); // 1792
    }
    assert_eq!(c.len(), 0);
    c.push(start(6)).unwrap(); // 1920 <= 2000
    assert!(c.push(fmt3(6, &fill(128, 1), None)).is_err()); // 2048 > 2000
}

/// Node: "completed and aborted messages release their buffered bytes" (test/chunk.test.ts:183)
#[test]
fn completed_and_aborted_messages_release_their_buffered_bytes() {
    let max = 1000usize;
    let c = collect(max);
    let full = |csid: u8| {
        let mut chunks = vec![fmt0(csid, 0, max as u32, 9, 1, &fill(128, 1), None)];
        let mut off = 128;
        while off < max {
            chunks.push(fmt3(csid, &fill(128.min(max - off), 1), None));
            off += 128;
        }
        chunks.concat()
    };
    for _ in 0..10 {
        c.push(full(4)).unwrap();
    }
    assert_eq!(c.len(), 10);
    // 1 partial (aborted) message must not leave bytes accounted.
    for _ in 0..10 {
        c.push(fmt0(5, 0, max as u32, 9, 1, &fill(128, 1), None))
            .unwrap();
        c.push(fmt0(2, 0, 4, 2, 0, &u32be(5), None)).unwrap();
    }
    c.push(cat(&[&full(6), &full(7)])).unwrap(); // 2000 would only fit if nothing is leaked
    assert_eq!(c.len(), 12);
}

/// Node: "Abort Message discards the partial message" (test/chunk.test.ts:202)
#[test]
fn abort_message_discards_the_partial_message() {
    let c = collect_default();
    c.push(fmt0(4, 10, 200, 9, 1, &fill(128, 1), None)).unwrap(); // partial
    c.push(fmt0(2, 0, 4, 2, 0, &u32be(4), None)).unwrap(); // abort csid 4
    c.push(fmt0(4, 20, 3, 9, 1, &fill(3, 2), None)).unwrap();
    assert_eq!(c.len(), 1);
    assert_eq!(c.msg(0).timestamp, 20);
    assert_eq!(c.msg(0).payload.len(), 3);
}

/// Node: "applies peer Set Chunk Size in stream order" (test/chunk.test.ts:212)
#[test]
fn applies_peer_set_chunk_size_in_stream_order() {
    let c = collect_default();
    c.push(cat(&[
        &fmt0(2, 0, 4, 1, 0, &u32be(1000), None),
        &fmt0(4, 0, 600, 9, 1, &fill(600, 3), None),
    ]))
    .unwrap();
    assert_eq!(c.parser.peer_chunk_size(), 1000);
    assert_eq!(c.len(), 1);
    assert_eq!(c.msg(0).payload.len(), 600);
}

/// Node: "stops delivering buffered messages after pause() and continues on resume()" (test/chunk.test.ts:220)
#[test]
fn stops_delivering_buffered_messages_after_pause_and_continues_on_resume() {
    let msgs: Msgs = Rc::new(RefCell::new(Vec::new()));
    let parser_slot: Rc<RefCell<Option<Rc<ChunkParser>>>> = Rc::new(RefCell::new(None));
    let (sink, slot) = (Rc::clone(&msgs), Rc::clone(&parser_slot));
    let parser = Rc::new(ChunkParser::new(ChunkParserOptions {
        max_message_bytes: 1000,
        initial_limit: None,
        on_message: Box::new(move |m| {
            sink.borrow_mut().push(m);
            if sink.borrow().len() == 1 {
                slot.borrow().as_ref().unwrap().pause();
            }
        }),
    }));
    *parser_slot.borrow_mut() = Some(Rc::clone(&parser));
    parser
        .push(Bytes::from(cat(&[
            &fmt0(4, 1, 1, 9, 1, &fill(1, 1), None),
            &fmt0(4, 2, 1, 9, 1, &fill(1, 2), None),
            &fmt0(4, 3, 1, 9, 1, &fill(1, 3), None),
        ])))
        .unwrap();
    assert_eq!(msgs.borrow().len(), 1);
    parser.push(Bytes::new()).unwrap();
    assert_eq!(msgs.borrow().len(), 1);
    parser.resume().unwrap();
    let ts: Vec<u32> = msgs.borrow().iter().map(|m| m.timestamp).collect();
    assert_eq!(ts, vec![1, 2, 3]);
    *parser_slot.borrow_mut() = None; // break the Rc cycle
}

/// Node: "rejects bad chunk sizes, oversize messages and orphan headers" (test/chunk.test.ts:238)
#[test]
fn rejects_bad_chunk_sizes_oversize_messages_and_orphan_headers() {
    for size in [0u32, 65537] {
        let c = collect_default();
        assert!(c.push(fmt0(2, 0, 4, 1, 0, &u32be(size), None)).is_err());
    }
    let ok = collect_default();
    ok.push(fmt0(2, 0, 4, 1, 0, &u32be(65536), None)).unwrap();
    assert_eq!(ok.parser.peer_chunk_size(), 65536);
    assert!(
        collect(100)
            .push(fmt0(4, 0, 101, 9, 1, &fill(101, 0), None))
            .is_err()
    );
    assert!(collect_default().push(fmt3(4, &fill(1, 0), None)).is_err());
    assert!(
        collect_default()
            .push(fmt1(4, 1, 1, 9, &fill(1, 0)))
            .is_err()
    );
}

// ---------------------------------------------------------------- chunk writer

/// Node: "round-trips when the parser is told the writer's chunk size" (test/chunk.test.ts:253)
#[test]
fn round_trips_when_the_parser_is_told_the_writers_chunk_size() {
    let mut w = ChunkWriter::new();
    w.chunk_size = 100;
    let c = collect_default();
    let payload = seq(450, |i| (i & 0xff) as u8);
    // Set Chunk Size (written with the writer's current size)
    c.push(w.write(2, 1, 0, 0, &u32be(100)).unwrap().to_vec())
        .unwrap();
    c.push(cat(&[
        &w.write(3, 20, 0, 0x02000000, &payload).unwrap(),
        &w.write(70, 18, 1, 5, &[]).unwrap(),
        &w.write(400, 9, 1, 0xfffffe, &fill(250, 1)).unwrap(),
    ]))
    .unwrap();
    let got: Vec<(u32, u32, u8, usize)> = c
        .msgs
        .borrow()
        .iter()
        .map(|m| (m.csid, m.timestamp, m.type_id, m.payload.len()))
        .collect();
    assert_eq!(
        got,
        vec![
            (3, 0x02000000, 20, 450),
            (70, 5, 18, 0),
            (400, 0xfffffe, 9, 250)
        ]
    );
    assert_eq!(c.msg(0).payload.as_ref(), payload.as_slice());
}

// ---------------------------------------------------------------- handshake

/// Node: "replies S0+S1+S2 with S2 echoing C1 and consumes C2" (test/chunk.test.ts:270)
#[test]
fn replies_s0_s1_s2_with_s2_echoing_c1_and_consumes_c2() {
    let mut hs = ServerHandshake::new();
    let c1 = fill(1536, 9);
    let r1 = hs.push(Bytes::from(cat(&[&[3], &c1[..100]]))).unwrap();
    assert!(r1.reply.is_none());
    let r2 = hs.push(Bytes::from(c1[100..].to_vec())).unwrap();
    let reply = r2.reply.clone().unwrap();
    assert_eq!(reply.len(), 1 + 1536 + 1536);
    assert_eq!(reply[0], 3);
    assert_eq!(&reply[5..9], &[0u8; 4]);
    assert_eq!(&reply[1 + 1536..], c1.as_slice());
    assert!(!r2.done);
    let r3 = hs
        .push(Bytes::from(cat(&[&fill(1536, 0), &[1, 2]])))
        .unwrap();
    assert!(r3.done);
    assert_eq!(r3.rest.to_vec(), vec![1, 2]);
}

/// Node: "rejects a C0 version other than 3" (test/chunk.test.ts:286)
#[test]
fn rejects_a_c0_version_other_than_3() {
    assert!(
        ServerHandshake::new()
            .push(Bytes::from_static(&[6]))
            .is_err()
    );
}

// ---------------------------------------------------------------- initial limit (review-closeout D1)

fn collect_with_initial(max: usize, initial: Option<usize>) -> Collected {
    let msgs: Msgs = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&msgs);
    let parser = Rc::new(ChunkParser::new(ChunkParserOptions {
        max_message_bytes: max,
        initial_limit: initial,
        on_message: Box::new(move |m| sink.borrow_mut().push(m)),
    }));
    Collected { parser, msgs }
}

/// First chunk (`chunk` bytes) of a `len`-byte message; the message stays incomplete.
fn first_chunk(csid: u8, len: u32, chunk: usize) -> Vec<u8> {
    fmt0(csid, 0, len, 9, 1, &fill(chunk, 1), None)
}

#[test]
fn initial_limit_caps_the_message_length_until_lifted() {
    let c = collect_with_initial(1000, Some(300));
    let e = c.push(fmt0(4, 0, 301, 9, 1, &[], None)).unwrap_err();
    assert_eq!(e.message, "message length 301 exceeds limit 300");

    let c = collect_with_initial(1000, Some(300));
    c.push(fmt0(4, 0, 300, 9, 1, &fill(128, 1), None)).unwrap();
    c.parser.lift_limit();
    c.push(cat(&[
        &fmt3(4, &fill(128, 1), None),
        &fmt3(4, &fill(44, 1), None),
    ]))
    .unwrap();
    assert_eq!(c.lens(), [300]);
    // after the lift the full limit applies
    c.push(fmt0(5, 0, 1000, 9, 1, &fill(128, 1), None)).unwrap();
    let e = c.push(fmt0(6, 0, 1001, 9, 1, &[], None)).unwrap_err();
    assert_eq!(e.message, "message length 1001 exceeds limit 1000");
}

#[test]
fn initial_limit_above_max_message_bytes_is_min() {
    let c = collect_with_initial(200, Some(65536));
    let e = c.push(fmt0(4, 0, 201, 9, 1, &[], None)).unwrap_err();
    assert_eq!(e.message, "message length 201 exceeds limit 200");
}

#[test]
fn initial_limit_caps_the_incomplete_bytes_and_lift_limit_restores_two_times_max() {
    // limit 300: two incomplete messages of 256 committed bytes each exceed it
    let c = collect_with_initial(1000, Some(300));
    c.push(first_chunk(4, 300, 128)).unwrap();
    c.push(first_chunk(5, 300, 128)).unwrap();
    assert_eq!(c.parser.buffered_bytes(), 256);
    let e = c.push(first_chunk(6, 300, 128)).unwrap_err();
    assert_eq!(e.message, "buffered incomplete messages exceed 300 bytes");

    // after lift_limit up to 2 x max (2000) are accepted
    let c = collect_with_initial(1000, Some(300));
    c.push(first_chunk(4, 300, 128)).unwrap();
    c.push(first_chunk(5, 300, 128)).unwrap();
    c.parser.lift_limit();
    for csid in 6..=18 {
        c.push(first_chunk(csid, 1000, 128)).unwrap();
    }
    assert_eq!(c.parser.buffered_bytes(), 15 * 128);
    let e = c.push(first_chunk(19, 1000, 128)).unwrap_err();
    assert_eq!(e.message, "buffered incomplete messages exceed 2000 bytes");
}

#[test]
fn none_keeps_the_limits_max_and_two_times_max() {
    let c = collect_with_initial(1000, None);
    for csid in 4..=18 {
        c.push(first_chunk(csid, 1000, 128)).unwrap();
    }
    assert_eq!(c.parser.buffered_bytes(), 15 * 128);
    let e = c.push(first_chunk(19, 1000, 128)).unwrap_err();
    assert_eq!(e.message, "buffered incomplete messages exceed 2000 bytes");
}

#[test]
fn buffered_bytes_counts_incomplete_messages_and_drops_on_completion_and_abort() {
    let c = collect_default();
    assert_eq!(c.parser.buffered_bytes(), 0);
    c.push(first_chunk(4, 200, 128)).unwrap();
    assert_eq!(c.parser.buffered_bytes(), 128);
    c.push(first_chunk(5, 200, 128)).unwrap();
    assert_eq!(c.parser.buffered_bytes(), 256);
    c.push(fmt3(4, &fill(72, 1), None)).unwrap();
    assert_eq!(c.len(), 1);
    assert_eq!(c.parser.buffered_bytes(), 128);
    // Abort Message for chunk stream 5
    c.push(fmt0(2, 0, 4, 2, 0, &u32be(5), None)).unwrap();
    assert_eq!(c.parser.buffered_bytes(), 0);
}
