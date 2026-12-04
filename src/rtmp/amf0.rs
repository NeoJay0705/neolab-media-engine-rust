//! Port of `node:src/rtmp/amf0.ts`: AMF0 encode/decode (Adobe AMF0 specification). AMF3 (marker 0x11) is not supported.
//!
//! JS objects become [`Amf0Object`], an insertion-ordered property list that enumerates like a JS object
//! (array-index keys ascending first, then the others in insertion order: `Object.keys`).
//! Decoded objects have no prototype in Node (`Object.create(null)`), so a `__proto__` key is an ordinary property here too.

use std::fmt;

use crate::jsfmt::js_key_order;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Amf0Error {
    pub message: String,
}

impl Amf0Error {
    fn new(message: impl Into<String>) -> Amf0Error {
        Amf0Error {
            message: message.into(),
        }
    }
}

impl fmt::Display for Amf0Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Amf0Error {}

/// A JS object of AMF0 values. Assigning an existing key keeps its position (last value wins), as in JS.
/// Equality ignores the property order (like vitest `toEqual`).
#[derive(Clone, Debug, Default)]
pub struct Amf0Object {
    props: Vec<(String, Amf0Value)>,
}

impl Amf0Object {
    pub fn new() -> Amf0Object {
        Amf0Object::default()
    }

    /// `obj[key] = value`.
    pub fn insert(&mut self, key: impl Into<String>, value: Amf0Value) {
        let key = key.into();
        if let Some(p) = self.props.iter_mut().find(|(k, _)| *k == key) {
            p.1 = value;
        } else {
            self.props.push((key, value));
        }
    }

    pub fn get(&self, key: &str) -> Option<&Amf0Value> {
        self.props.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn len(&self) -> usize {
        self.props.len()
    }

    pub fn is_empty(&self) -> bool {
        self.props.is_empty()
    }

    /// `Object.keys(obj)` order.
    pub fn keys(&self) -> Vec<&str> {
        js_key_order(self.props.iter().map(|(k, _)| k.as_str()))
    }

    /// Entries in `Object.keys` order.
    pub fn entries(&self) -> Vec<(&str, &Amf0Value)> {
        self.keys()
            .into_iter()
            .map(|k| (k, self.get(k).expect("key exists")))
            .collect()
    }
}

impl PartialEq for Amf0Object {
    fn eq(&self, other: &Amf0Object) -> bool {
        self.props.len() == other.props.len()
            && self
                .props
                .iter()
                .all(|(k, v)| other.get(k).is_some_and(|w| w == v))
    }
}

impl<const N: usize> From<[(&str, Amf0Value); N]> for Amf0Object {
    fn from(a: [(&str, Amf0Value); N]) -> Amf0Object {
        let mut o = Amf0Object::new();
        for (k, v) in a {
            o.insert(k, v);
        }
        o
    }
}

/// A decoded or to-be-encoded AMF0 value.
#[derive(Clone, Debug, PartialEq)]
pub enum Amf0Value {
    Number(f64),
    Boolean(bool),
    String(String),
    Null,
    Undefined,
    Array(Vec<Amf0Value>),
    Object(Amf0Object),
    /// `Amf0EcmaArray`
    EcmaArray(Amf0Object),
    /// `Amf0Date`
    Date {
        ms: f64,
        timezone: i16,
    },
    /// `AMF0_OBJECT_END`: the object-end marker (0x09) as a value. Valid only as an object terminator when decoding.
    ObjectEnd,
}

const M_NUMBER: u8 = 0x00;
const M_BOOLEAN: u8 = 0x01;
const M_STRING: u8 = 0x02;
const M_OBJECT: u8 = 0x03;
const M_NULL: u8 = 0x05;
const M_UNDEFINED: u8 = 0x06;
const M_ECMA_ARRAY: u8 = 0x08;
const M_OBJECT_END: u8 = 0x09;
const M_STRICT_ARRAY: u8 = 0x0a;
const M_DATE: u8 = 0x0b;
const M_LONG_STRING: u8 = 0x0c;

const MAX_DEPTH: usize = 32;

// ---------------------------------------------------------------- decode

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn need(&self, n: usize) -> Result<(), Amf0Error> {
        if self.buf.len() - self.pos < n {
            return Err(Amf0Error::new("truncated AMF0 data"));
        }
        Ok(())
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], Amf0Error> {
        self.need(n)?;
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, Amf0Error> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, Amf0Error> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn s16(&mut self) -> Result<i16, Amf0Error> {
        let b = self.take(2)?;
        Ok(i16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, Amf0Error> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn f64(&mut self) -> Result<f64, Amf0Error> {
        let b = self.take(8)?;
        Ok(f64::from_be_bytes(b.try_into().expect("8 bytes")))
    }
    /// `buf.toString("utf8", ...)`: invalid sequences become U+FFFD.
    fn utf8(&mut self, n: usize) -> Result<String, Amf0Error> {
        Ok(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
}

/// Reads a value nested in a container; a bare object-end marker is not a valid element.
fn read_nested(r: &mut Reader, depth: usize) -> Result<Amf0Value, Amf0Error> {
    let v = read_value(r, depth)?;
    if v == Amf0Value::ObjectEnd {
        return Err(Amf0Error::new(
            "unexpected AMF0 object end marker inside a container",
        ));
    }
    Ok(v)
}

fn read_properties(r: &mut Reader, depth: usize) -> Result<Amf0Object, Amf0Error> {
    let mut obj = Amf0Object::new();
    loop {
        let n = r.u16()? as usize;
        let key = r.utf8(n)?;
        if key.is_empty() {
            // An empty key must be followed by the object-end marker.
            if r.u8()? != M_OBJECT_END {
                return Err(Amf0Error::new("missing AMF0 object end marker"));
            }
            return Ok(obj);
        }
        let v = read_nested(r, depth + 1)?;
        obj.insert(key, v);
    }
}

fn read_value(r: &mut Reader, depth: usize) -> Result<Amf0Value, Amf0Error> {
    if depth > MAX_DEPTH {
        return Err(Amf0Error::new("AMF0 nesting too deep"));
    }
    let marker = r.u8()?;
    match marker {
        M_NUMBER => Ok(Amf0Value::Number(r.f64()?)),
        M_BOOLEAN => Ok(Amf0Value::Boolean(r.u8()? != 0)),
        M_STRING => {
            let n = r.u16()? as usize;
            Ok(Amf0Value::String(r.utf8(n)?))
        }
        M_OBJECT => Ok(Amf0Value::Object(read_properties(r, depth)?)),
        M_NULL => Ok(Amf0Value::Null),
        M_UNDEFINED => Ok(Amf0Value::Undefined),
        M_ECMA_ARRAY => {
            r.u32()?; // approximate count; the terminator is authoritative
            Ok(Amf0Value::EcmaArray(read_properties(r, depth)?))
        }
        M_OBJECT_END => Ok(Amf0Value::ObjectEnd),
        M_STRICT_ARRAY => {
            let count = r.u32()? as usize;
            if count > r.buf.len() - r.pos {
                return Err(Amf0Error::new("AMF0 strict array count exceeds data"));
            }
            let mut arr = Vec::with_capacity(count);
            for _ in 0..count {
                arr.push(read_nested(r, depth + 1)?);
            }
            Ok(Amf0Value::Array(arr))
        }
        M_DATE => {
            let ms = r.f64()?;
            Ok(Amf0Value::Date {
                ms,
                timezone: r.s16()?,
            })
        }
        M_LONG_STRING => {
            let n = r.u32()? as usize;
            Ok(Amf0Value::String(r.utf8(n)?))
        }
        _ => Err(Amf0Error::new(format!(
            "unsupported AMF0 marker 0x{marker:x}"
        ))),
    }
}

/// Decodes one value starting at `offset`. A bare object-end marker is returned as [`Amf0Value::ObjectEnd`].
/// Returns the value and the offset after it (`next`). An `offset` past the end is a truncation error.
pub fn decode_one(buf: &[u8], offset: usize) -> Result<(Amf0Value, usize), Amf0Error> {
    if offset > buf.len() {
        return Err(Amf0Error::new("truncated AMF0 data"));
    }
    let mut r = Reader { buf, pos: offset };
    let value = read_value(&mut r, 0)?;
    Ok((value, r.pos))
}

/// Decodes consecutive values until the end of the buffer. A stray object-end marker is an error.
pub fn decode_all(buf: &[u8]) -> Result<Vec<Amf0Value>, Amf0Error> {
    let mut out = Vec::new();
    let mut r = Reader { buf, pos: 0 };
    while r.pos < buf.len() {
        let v = read_value(&mut r, 0)?;
        if v == Amf0Value::ObjectEnd {
            return Err(Amf0Error::new("unexpected AMF0 object end marker"));
        }
        out.push(v);
    }
    Ok(out)
}

// ---------------------------------------------------------------- encode

fn write_key(out: &mut Vec<u8>, key: &str) -> Result<(), Amf0Error> {
    let b = key.as_bytes();
    if b.len() > 0xffff {
        return Err(Amf0Error::new("AMF0 property name too long"));
    }
    out.extend_from_slice(&(b.len() as u16).to_be_bytes());
    out.extend_from_slice(b);
    Ok(())
}

fn write_properties(out: &mut Vec<u8>, obj: &Amf0Object, depth: usize) -> Result<(), Amf0Error> {
    for (key, value) in obj.entries() {
        write_key(out, key)?;
        write_value(out, value, depth + 1)?;
    }
    out.extend_from_slice(&[0, 0, M_OBJECT_END]);
    Ok(())
}

fn write_value(out: &mut Vec<u8>, v: &Amf0Value, depth: usize) -> Result<(), Amf0Error> {
    if depth > MAX_DEPTH {
        return Err(Amf0Error::new("AMF0 nesting too deep"));
    }
    match v {
        Amf0Value::Number(n) => {
            out.push(M_NUMBER);
            out.extend_from_slice(&n.to_be_bytes());
        }
        Amf0Value::Boolean(b) => out.extend_from_slice(&[M_BOOLEAN, u8::from(*b)]),
        Amf0Value::String(s) => {
            let b = s.as_bytes();
            if b.len() <= 0xffff {
                out.push(M_STRING);
                out.extend_from_slice(&(b.len() as u16).to_be_bytes());
            } else {
                out.push(M_LONG_STRING);
                out.extend_from_slice(&(b.len() as u32).to_be_bytes());
            }
            out.extend_from_slice(b);
        }
        Amf0Value::Null => out.push(M_NULL),
        Amf0Value::Undefined => out.push(M_UNDEFINED),
        Amf0Value::ObjectEnd => out.push(M_OBJECT_END),
        Amf0Value::Array(a) => {
            out.push(M_STRICT_ARRAY);
            out.extend_from_slice(&(a.len() as u32).to_be_bytes());
            for e in a {
                write_value(out, e, depth + 1)?;
            }
        }
        Amf0Value::EcmaArray(o) => {
            out.push(M_ECMA_ARRAY);
            out.extend_from_slice(&(o.len() as u32).to_be_bytes());
            write_properties(out, o, depth)?;
        }
        Amf0Value::Date { ms, timezone } => {
            out.push(M_DATE);
            out.extend_from_slice(&ms.to_be_bytes());
            out.extend_from_slice(&timezone.to_be_bytes());
        }
        Amf0Value::Object(o) => {
            out.push(M_OBJECT);
            write_properties(out, o, depth)?;
        }
    }
    Ok(())
}

pub fn encode(values: &[Amf0Value]) -> Result<Vec<u8>, Amf0Error> {
    let mut out = Vec::new();
    for v in values {
        write_value(&mut out, v, 0)?;
    }
    Ok(out)
}
