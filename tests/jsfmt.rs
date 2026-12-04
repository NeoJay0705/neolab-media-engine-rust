//! Rust-only (RO): `jsfmt` against vectors produced by Node (`tools/vectors/gen.mjs`, `tests/vectors/jsfmt.json`).

use neolab_media_engine::jsfmt::{
    js_key_order, json_number, json_quote, json_stringify, number_to_f64, number_to_string,
    to_fixed,
};
use serde_json::{Value, json};

fn vectors() -> Vec<[String; 5]> {
    let v: Value = serde_json::from_str(include_str!("vectors/jsfmt.json")).unwrap();
    v["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let a = c.as_array().unwrap();
            std::array::from_fn(|i| a[i].as_str().unwrap().to_string())
        })
        .collect()
}

fn f64_of(bits: &str) -> f64 {
    f64::from_bits(u64::from_str_radix(bits, 16).unwrap())
}

#[test]
fn vectors_cover_the_required_inputs() {
    let cases = vectors();
    assert!(cases.len() >= 9000);
    let has = |n: f64| cases.iter().any(|c| f64_of(&c[0]).to_bits() == n.to_bits());
    for n in [
        0.0625,
        2.0625,
        1.0005,
        0.125,
        2.5e-7,
        -0.0,
        1e21,
        1e-7,
        1.0 / 90000.0,
        7.0 / 48000.0,
    ] {
        assert!(has(n), "missing {n}");
    }
}

#[test]
fn to_fixed_3_matches_node_for_every_vector() {
    for c in vectors() {
        assert_eq!(
            to_fixed(f64_of(&c[0]), 3),
            c[1],
            "toFixed(3) of bits {} ({})",
            c[0],
            c[3]
        );
    }
}

#[test]
fn to_fixed_5_matches_node_for_every_vector() {
    for c in vectors() {
        assert_eq!(
            to_fixed(f64_of(&c[0]), 5),
            c[2],
            "toFixed(5) of bits {} ({})",
            c[0],
            c[3]
        );
    }
}

#[test]
fn number_to_string_matches_node_for_every_vector() {
    for c in vectors() {
        assert_eq!(
            number_to_string(f64_of(&c[0])),
            c[3],
            "String(n) of bits {}",
            c[0]
        );
    }
}

#[test]
fn json_number_matches_node_for_every_vector() {
    for c in vectors() {
        assert_eq!(
            json_number(f64_of(&c[0])),
            c[4],
            "JSON.stringify(n) of bits {}",
            c[0]
        );
    }
}

#[test]
fn json_stringify_of_parsed_numbers_matches_node() {
    // Numbers read from JSON text and written again (the log path) round-trip through the same f64 form.
    for c in vectors() {
        if c[4] == "null" {
            continue;
        }
        let v: Value = serde_json::from_str(&c[4]).unwrap();
        assert_eq!(
            number_to_f64(v.as_number().unwrap()).to_bits(),
            if c[4] == "0" {
                f64_of(&c[0]).abs().to_bits()
            } else {
                f64_of(&c[0]).to_bits()
            }
        );
        assert_eq!(json_stringify(&v, &|_| false), c[4]);
    }
}

#[test]
fn to_fixed_spot_checks() {
    assert_eq!(to_fixed(0.0625, 3), "0.063");
    assert_eq!(to_fixed(0.015625, 5), "0.01563");
    assert_eq!(to_fixed(2.5, 0), "3");
    assert_eq!(to_fixed(-2.5, 0), "-3");
    assert_eq!(to_fixed(9.5, 0), "10");
    assert_eq!(to_fixed(0.9999, 3), "1.000");
    assert_eq!(to_fixed(-0.0001, 3), "-0.000");
    assert_eq!(to_fixed(-0.0, 3), "0.000");
    assert_eq!(to_fixed(1e21, 3), "1e+21");
    assert_eq!(to_fixed(f64::NAN, 3), "NaN");
    assert_eq!(to_fixed(f64::NEG_INFINITY, 3), "-Infinity");
}

#[test]
fn number_to_string_spot_checks() {
    assert_eq!(number_to_string(1e21), "1e+21");
    assert_eq!(number_to_string(1e-7), "1e-7");
    assert_eq!(number_to_string(1.5e-7), "1.5e-7");
    assert_eq!(
        number_to_string(123456789012345680000.0),
        "123456789012345680000"
    );
    assert_eq!(number_to_string(0.000001), "0.000001");
    assert_eq!(number_to_string(-0.0), "0");
    assert_eq!(number_to_string(5e-324), "5e-324");
    assert_eq!(number_to_string(f64::MAX), "1.7976931348623157e+308");
}

#[test]
fn js_property_order_puts_array_index_keys_first() {
    assert_eq!(
        js_key_order(["b", "10", "a", "2", "01", "4294967295", "4294967294"]),
        ["2", "10", "4294967294", "b", "a", "01", "4294967295"]
    );
    assert_eq!(
        json_stringify(&json!({"b": 1, "1": 2, "a": 3}), &|_| false),
        r#"{"1":2,"b":1,"a":3}"#
    );
}

#[test]
fn json_quote_matches_json_stringify_of_strings() {
    let mut out = String::new();
    json_quote(
        "a\"b\\c\n\r\t\u{8}\u{c}\u{1}\u{1f}\u{7f}é\u{2028}😀",
        &mut out,
    );
    assert_eq!(
        out,
        "\"a\\\"b\\\\c\\n\\r\\t\\b\\f\\u0001\\u001f\u{7f}é\u{2028}😀\""
    );
}
