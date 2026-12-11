# Metadata Subscription Protocol

Protocol version: **2** (P9: renditions). Version 1 had one rendition per connection with the playlist fields directly in `stream` and no `rendition` field.

The media engine owns this protocol; subscribers (for example a playlist server) follow it. The Rust engine implements version 2 unchanged; `node:` paths refer to the Node engine repository (`github.com/NeoJay0705/neolab-media-engine`) at commit `f0183df`. The metadata is enough to build LL-HLS playlists for the engine's output without reading media.

## 1. Request

```http
POST /v1/metadata/subscribe
Authorization: Bearer <metadata secret>
Content-Type: application/json
```

The endpoint is on the engine's control listener; its absolute URL is announced as `endpoints.metadata` in the engine's `node_up` event. The body (at most 64 KiB) is exactly one of:

| Body | Meaning |
|---|---|
| `{ "streamIds": ["<id>", …] }` | 1–1000 non-empty strings; duplicates are ignored |
| `{ "shard": { "k": <int>, "n": <int> } }` | 1 ≤ n ≤ 65536, 0 ≤ k < n. A stream matches when `fnv1a32(streamId) mod n = k` (FNV-1a, 32 bit, over the UTF-8 bytes of `streamId`, unsigned) |

To change the filter, open a new subscription. Use one subscription per subscriber instance and engine; it carries all matching streams.

| Status | Body | Meaning |
|---|---|---|
| 200 | NDJSON stream (§2) | Subscribed |
| 400 | `{"error":"invalid_body"}` | Body is not one of the forms above |
| 401 | `{"error":"unauthorized"}` | Missing or wrong credential |
| 405 | `{"error":"method_not_allowed"}` | Not `POST` |
| 413 | `{"error":"payload_too_large"}` | Body over 64 KiB |
| 503 | `{"error":"shutting_down"}` | The engine is exiting |

Subscriptions are accepted while the engine is draining.

## 2. Framing

The 200 response has `Content-Type: application/x-ndjson`. Each line is one JSON **array** of messages; apply them in order. A line can hold any number of messages.

## 3. Sequence

1. The first line starts with `hello`, followed by one `stream` per matching connection that has output (live, or ended and still retained), each followed by `closed` if it has ended, and finally `snapshot_end`. This snapshot may span several lines.
2. After that the engine sends incremental messages, more `stream` messages (a connection seen for the first time, or after coalescing, §6), `closed` messages and `heartbeat`s.

The subscription ends when the subscriber closes it, when the engine disconnects a subscriber that makes no progress (§6), or when the engine exits. After an end, subscribe again; the new snapshot replaces all state of the old subscription.

## 4. Messages

All URIs are relative. A connection has one or more renditions (`"0"` is the source and always exists). The connection's `base` is its directory relative to the media origin root; each rendition's `base` is its own directory (`"0"`: the connection's `base`; others: `<connection base>r<id>/`); the URIs of a rendition's messages are relative to that rendition's `base`, as in the engine's own playlists. `programDateTime` is epoch milliseconds. Durations are seconds.

```text
hello:         { type, protocolVersion, nodeId, bootId, heartbeatIntervalMs }
snapshot_end:  { type }
heartbeat:     { type }
stream:        { type, ver, connectionId, streamId, base, targetDuration, partTarget, ended,
                 renditions: [ { rendition, base, role, track?, targetBitrate?, ended, removed?,
                   mediaSequence, discontinuitySequence,
                   inits:    [ { version, uri, codecs, width, height, channels, sampleRate } ],
                   segments: [ { msn, initVersion, discontinuity, programDateTime, complete, durationSec,
                                 bitrate?, frameRate?, uri?,        // complete segments only
                                 parts: [ { index, durationSec, independent, bytes, gap?, uri } ] } ],
                   hint: { msn, index, uri } | null } ] }
rendition_added:   { type, ver, connectionId, rendition, base, role, track?, targetBitrate?, discontinuitySequence }
rendition_removed: { type, ver, connectionId, rendition }
init:          { type, ver, connectionId, rendition, version, uri, codecs, width, height, channels, sampleRate }
segment_start: { type, ver, connectionId, rendition, msn, initVersion, discontinuity, programDateTime }
part:          { type, ver, connectionId, rendition, msn, index, durationSec, independent, bytes, gap?, uri }
hint:          { type, ver, connectionId, rendition, msn, index, uri }
segment_end:   { type, ver, connectionId, rendition, msn, durationSec, bitrate, frameRate, gap?, uri,
                 mediaSequence, discontinuitySequence }
closed:        { type, ver, connectionId }
recording_init:    { type, connectionId, streamId, rseq, rendition, version, key }
recording_segment: { type, connectionId, streamId, rseq, rendition, msn, status, key?, initVersion, discontinuity,
                     programDateTime, durationSec }
```

| Field | Meaning |
|---|---|
| `protocolVersion` | This document's version. It changes only for incompatible changes |
| `nodeId`, `bootId` | The engine instance; they apply to every message of the subscription. A new `bootId` means the engine restarted |
| `connectionId` | One ingest connection. Every reconnect is a new `connectionId`; states of different connections are independent, also when they share a `streamId` |
| `streamId` | The backend's stream identity, from the admission hook |
| `targetDuration`, `partTarget` | `EXT-X-TARGETDURATION` and `EXT-X-PART-INF:PART-TARGET`; the same for every rendition |
| `rendition` | Rendition id within the connection: `"0"` = source, then `"1"`, `"2"`, … in creation order. Ids are not reused |
| `role` | `source` (rendition `"0"`), `track` (an encoder multitrack video track; `track` is its track id), `transcode` (a server-transcoded rendition from the hook list), `compat` (the server-added H.264 rendition at the source resolution) |
| `targetBitrate` | Configured video bitrate (bit/s) of a transcoded rendition; absent for `source` and `track` |
| `removed` / `rendition_removed` | The rendition ended (its playlist gets `EXT-X-ENDLIST`) and is no longer offered in the multivariant playlist; its media stays readable until the connection's retention ends. `"0"` is never removed |
| `gap` | The part or segment has no media (`GAP=YES` on the part; `EXT-X-GAP` before the segment's `EXTINF` if any part is a gap). Its URI is not fetchable; `bytes` is 0 |
| `mediaSequence` | The oldest available segment (sliding window); older segments are gone |
| `discontinuitySequence` | `EXT-X-DISCONTINUITY-SEQUENCE` |
| `codecs` | RFC 6381 codecs string (`CODECS`) |
| `width`, `height` | Video resolution (`RESOLUTION`) |
| `channels`, `sampleRate` | Audio channel count and sample rate |
| `bitrate` | Bits per second of the complete segment (for `BANDWIDTH` / `AVERAGE-BANDWIDTH`) |
| `frameRate` | Measured video frame rate of the complete segment, 3 decimals. **`0` means unknown** (too short to measure). For `FRAME-RATE`, use the maximum of the non-zero values seen |
| `independent` | The part starts with a keyframe (`INDEPENDENT=YES`) |
| `discontinuity` | The segment follows a codec or parameter change or a source timestamp jump (`EXT-X-DISCONTINUITY`). `initVersion` is new only when the codec configuration changed; after a timestamp jump alone it stays the same. After a timestamp jump `programDateTime` is re-anchored to wall-clock time. Write `EXT-X-MAP` at every discontinuity |
| `hint` | The next part (`EXT-X-PRELOAD-HINT`); `null` when none. A `part` equal to the hint, and `closed`, clear it |
| `ended` / `closed` | The connection ended; every rendition's playlist gets `EXT-X-ENDLIST` |
| `recording_*` | Recording notifications (§10). They have no `ver` |

Multivariant playlist (as the engine's `master.m3u8`): one `EXT-X-STREAM-INF` per rendition that has output and is not removed, with `BANDWIDTH` = the highest `bitrate` of its complete segments, else `targetBitrate`, else the bitrate of its emitted parts; `CODECS` and `RESOLUTION` from its latest init; `FRAME-RATE` as above; URI `<rendition base relative to the connection base>llhls.m3u8`. The reference implementation (§9) renders it.

## 5. Ordering rules (`ver`)

`ver` is a per-connection version that grows by 1 with every change.

- `stream` replaces the connection's state and sets `lastVer = ver`.
- Another message of that connection with `ver ≤ lastVer` is already contained; ignore it for state (a `closed` still marks the connection ended).
- `ver = lastVer + 1`: apply it.
- `ver > lastVer + 1` happens only for `closed` (the connection's state was removed while the engine was coalescing): mark the connection ended. Any other gap is an error; re-subscribe.
- A message for a connection that has no state yet (no `stream` received) never happens, except the `recording_*` messages (§10), which are outside the `ver` sequence.
- One `ver` sequence covers all renditions of a connection. Nothing of a rendition is sent before its first segment; a rendition other than `"0"` then appears with `rendition_added`, `init` and `segment_start` with consecutive `ver`s. Rendition `"0"` comes with the `stream` message and has no `rendition_added`.

Applying the messages to an empty state reproduces the engine's playlist state.

## 6. Slow subscribers

If a subscriber reads too slowly (about 1 MiB buffered), the engine stops sending individual messages and later sends the latest `stream` of each changed connection instead; `closed` notifications are never lost. A subscriber that makes no progress for the engine's configured no-progress time is disconnected.

## 7. Heartbeat and dead subscriptions

When the engine has written nothing for `heartbeatIntervalMs` (from `hello`), it sends `heartbeat`. If a subscriber receives nothing (no line at all) for **3 × `heartbeatIntervalMs`**, it treats the subscription as dead, closes it and subscribes again.

## 8. Compatibility

- Ignore unknown message types and unknown fields. New messages and fields may be added without a version change.
- An incompatible change increases `protocolVersion`. A subscriber that does not support the received version should close the subscription and report an error.

## 9. Reference implementation

`node:examples/playlist-builder/state.mjs` applies the messages and renders the LL-HLS media playlists of every rendition and the multivariant playlist; `node:examples/playlist-builder/server.mjs` serves them.

## 10. Recording

A connection whose admission hook response had `"record": true` is uploaded to object storage. Its `recording_*` messages report each upload as it settles. They are for timely updates only. Like other messages they are dropped while the engine coalesces (§6), they are not part of a snapshot, and they continue after `closed` and after the connection's state is removed, until every segment is settled. The **index objects** in storage are the complete record.

| Field | Meaning |
|---|---|
| `rseq` | Per connection, consecutive from 1 over its `recording_*` messages. A gap means messages were missed: read the index objects |
| `key` | Full object key (storage prefix included). Media keys are `<prefix>` + the connection-scoped relative path of the live output (`live/<cid>/[r<id>/]init-<v>.mp4`, `…/seg-<msn>.m4s`) |
| `recording_init` | An init segment was uploaded |
| `status` | `uploaded` (object at `key`), `dropped` (the upload failed, the memory limit was hit, its init failed, or the engine exited; no object), `gap` (a gap segment, Node requirements R5.15; no object) |
| `initVersion`, `discontinuity`, `programDateTime`, `durationSec` | As in `segment_start` / `segment_end` |

Index objects `<prefix>live/<connectionId>/index-<seq>.json` (`seq` from 0) each list the entries settled since the previous index object:

```text
{ version: 1, nodeId, bootId, connectionId, streamId, seq, complete, total?,
  inits:    [ { rendition, version, key } ],
  segments: [ { rendition, msn, status, key?, initVersion, discontinuity, programDateTime, durationSec } ] }
```

- Read every `index-*.json` of the connection and take the union, deduplicated by `(rendition, msn)` for segments and `(rendition, version)` for inits. The `seq` numbers can have holes, because an index write that failed is not retried under the same number and its entries go into the next one.
- The recording is complete when an index with `complete: true` exists and the union has `total` segment entries. Without it (engine crash, or the final index could not be written) the recording is incomplete.
- To build a VOD or DVR playlist of a rendition, order its segments by `msn`. Write `EXT-X-MAP` with the init of `initVersion` at the first segment and at every `discontinuity` or init change, `EXT-X-DISCONTINUITY` where flagged, `EXT-X-PROGRAM-DATE-TIME` from `programDateTime` (epoch ms), `EXTINF` from `durationSec`, and `EXT-X-GAP` for `dropped` and `gap` entries. Codec, resolution and rendition roles come from the `stream` and `init` messages of the live connection, or from the init objects.
