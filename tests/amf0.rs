//! RT: translation of `test/amf0.test.ts` (Node engine v0.1.0). Case names follow the Node titles.

use neolab_media_engine::rtmp::amf0::{Amf0Object, Amf0Value, decode_all, decode_one, encode};

fn s(v: &str) -> Amf0Value {
    Amf0Value::String(v.to_string())
}

fn n(v: f64) -> Amf0Value {
    Amf0Value::Number(v)
}

/// Node: "round-trips all supported types" (test/amf0.test.ts:5)
#[test]
fn round_trips_all_supported_types() {
    let long = "x".repeat(70000);
    let values = vec![
        n(1.5),
        Amf0Value::Boolean(true),
        Amf0Value::Boolean(false),
        s("héllo"),
        s(&long),
        Amf0Value::Null,
        Amf0Value::Undefined,
        Amf0Value::Object(Amf0Object::from([
            ("a", n(1.0)),
            ("b", Amf0Value::Object(Amf0Object::from([("c", s("d"))]))),
        ])),
        Amf0Value::EcmaArray(Amf0Object::from([
            ("duration", n(0.0)),
            ("stereo", Amf0Value::Boolean(true)),
        ])),
        Amf0Value::Array(vec![n(1.0), s("two"), Amf0Value::Array(vec![n(3.0)])]),
        Amf0Value::Date {
            ms: 1700000000000.0,
            timezone: 60,
        },
    ];
    let out = decode_all(&encode(&values).unwrap()).unwrap();
    assert_eq!(out.len(), values.len());
    assert_eq!(out[0], n(1.5));
    assert_eq!(out[1], Amf0Value::Boolean(true));
    assert_eq!(out[2], Amf0Value::Boolean(false));
    assert_eq!(out[3], s("héllo"));
    assert_eq!(out[4], s(&long));
    assert_eq!(out[5], Amf0Value::Null);
    assert_eq!(out[6], Amf0Value::Undefined);
    assert_eq!(
        out[7],
        Amf0Value::Object(Amf0Object::from([
            ("a", n(1.0)),
            ("b", Amf0Value::Object(Amf0Object::from([("c", s("d"))]))),
        ]))
    );
    // toBeInstanceOf(Amf0EcmaArray) + entries toEqual
    assert_eq!(
        out[8],
        Amf0Value::EcmaArray(Amf0Object::from([
            ("duration", n(0.0)),
            ("stereo", Amf0Value::Boolean(true)),
        ]))
    );
    assert_eq!(
        out[9],
        Amf0Value::Array(vec![n(1.0), s("two"), Amf0Value::Array(vec![n(3.0)])])
    );
    assert_eq!(
        out[10],
        Amf0Value::Date {
            ms: 1700000000000.0,
            timezone: 60
        }
    );
    // The whole list round-trips unchanged (stronger than the Node checks).
    assert_eq!(out, values);
}

/// Node: "uses the long string marker above 65535 bytes" (test/amf0.test.ts:30)
#[test]
fn uses_the_long_string_marker_above_65535_bytes() {
    assert_eq!(encode(&[s(&"x".repeat(65535))]).unwrap()[0], 0x02);
    assert_eq!(encode(&[s(&"x".repeat(65536))]).unwrap()[0], 0x0c);
}

/// Node: "handles the object-end marker" (test/amf0.test.ts:35)
#[test]
fn handles_the_object_end_marker() {
    assert_eq!(
        decode_one(&encode(&[Amf0Value::ObjectEnd]).unwrap(), 0)
            .unwrap()
            .0,
        Amf0Value::ObjectEnd
    );
    assert!(decode_all(&encode(&[Amf0Value::ObjectEnd]).unwrap()).is_err());
}

/// Node: "rejects an object-end marker used as a value inside containers" (test/amf0.test.ts:40)
#[test]
fn rejects_an_object_end_marker_used_as_a_value_inside_containers() {
    let key = [0u8, 1, 0x61]; // "a"
    let end = [0u8, 0, 9];
    let cat = |parts: &[&[u8]]| parts.concat();
    assert!(decode_all(&cat(&[&[0x03], &key, &[0x09], &end])).is_err()); // object
    assert!(decode_all(&cat(&[&[0x08, 0, 0, 0, 1], &key, &[0x09], &end])).is_err()); // ECMA array
    assert!(decode_all(&[0x0a, 0, 0, 0, 1, 0x09]).is_err()); // strict array
}

/// Node: "rejects truncated, unsupported and unterminated data" (test/amf0.test.ts:48)
#[test]
fn rejects_truncated_unsupported_and_unterminated_data() {
    assert!(decode_all(&[0x00, 1, 2]).is_err());
    assert!(decode_all(&[0x11]).is_err()); // AMF3 switch
    assert!(decode_all(&[0x03, 0, 1, 0x61]).is_err());
    assert!(decode_all(&[0x0a, 0xff, 0xff, 0xff, 0xff]).is_err());
}

/// Node: "does not let __proto__ keys pollute" (test/amf0.test.ts:55)
///
/// Adapted: Rust has no prototype chain. The Node checks (null prototype, no pollution of `{}`) become: the key is an
/// ordinary own property with its value, and it is the only property.
#[test]
fn does_not_let_proto_keys_pollute() {
    let b = [
        &[0x03u8, 0, 9][..],
        b"__proto__",
        &encode(&[n(1.0)]).unwrap(),
        &[0, 0, 9],
    ]
    .concat();
    let Amf0Value::Object(o) = decode_all(&b).unwrap().remove(0) else {
        panic!("object expected");
    };
    assert_eq!(o.len(), 1);
    assert_eq!(o.get("__proto__"), Some(&n(1.0)));
    assert_eq!(o.get("x"), None);
}
