//! Port of `test/helpers/moof.ts`: a minimal moof reader.

/// One traf: tfhd track id, tfdt v1 base time, trun v1 samples.
#[derive(Clone, Debug)]
pub struct TrafInfo {
    pub track_id: u32,
    pub base_dts: i64,
    pub samples: Vec<TrafSample>,
}

#[derive(Clone, Debug)]
pub struct TrafSample {
    pub duration: u32,
    pub size: u32,
    pub flags: u32,
    pub cts: Option<i32>,
}

struct BoxRef {
    kind: [u8; 4],
    start: usize,
    end: usize,
}

fn u32_at(b: &[u8], p: usize) -> u32 {
    u32::from_be_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]])
}

fn children(b: &[u8], start: usize, end: usize) -> Vec<BoxRef> {
    let mut out = Vec::new();
    let mut p = start;
    while p + 8 <= end {
        let size = u32_at(b, p) as usize;
        out.push(BoxRef {
            kind: [b[p + 4], b[p + 5], b[p + 6], b[p + 7]],
            start: p + 8,
            end: p + size,
        });
        p += size;
    }
    out
}

/// `parseMoof(buf)`: one entry per traf (tfhd track id, tfdt v1 base time, trun v1 samples).
pub fn parse_moof(buf: &[u8]) -> Vec<TrafInfo> {
    let moof = children(buf, 0, buf.len())
        .into_iter()
        .find(|x| &x.kind == b"moof")
        .expect("moof");
    children(buf, moof.start, moof.end)
        .into_iter()
        .filter(|x| &x.kind == b"traf")
        .map(|traf| {
            let kids = children(buf, traf.start, traf.end);
            let find = |k: &[u8; 4]| kids.iter().find(|x| &x.kind == k).expect("box");
            let (tfhd, tfdt, trun) = (find(b"tfhd"), find(b"tfdt"), find(b"trun"));
            assert_eq!(buf[tfdt.start], 1);
            assert_eq!(buf[trun.start], 1);
            let flags = (u32::from(buf[trun.start + 1]) << 16)
                | (u32::from(buf[trun.start + 2]) << 8)
                | u32::from(buf[trun.start + 3]);
            let count = u32_at(buf, trun.start + 4);
            let mut p = trun.start + 12;
            let mut samples = Vec::new();
            for _ in 0..count {
                let mut s = TrafSample {
                    duration: u32_at(buf, p),
                    size: u32_at(buf, p + 4),
                    flags: u32_at(buf, p + 8),
                    cts: None,
                };
                p += 12;
                if flags & 0x800 != 0 {
                    s.cts = Some(u32_at(buf, p) as i32);
                    p += 4;
                }
                samples.push(s);
            }
            let base = u64::from_be_bytes(buf[tfdt.start + 4..tfdt.start + 12].try_into().unwrap());
            TrafInfo {
                track_id: u32_at(buf, tfhd.start + 4),
                base_dts: base as i64,
                samples,
            }
        })
        .collect()
}

/// `sampleDts(t)`: DTS (track ticks) of every sample of a traf.
pub fn sample_dts(t: &TrafInfo) -> Vec<i64> {
    let mut d = t.base_dts;
    t.samples
        .iter()
        .map(|s| {
            let v = d;
            d += i64::from(s.duration);
            v
        })
        .collect()
}
