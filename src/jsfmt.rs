//! JavaScript number and JSON formatting, reproduced explicitly (design P2). No Node source file: these are
//! the ECMAScript semantics that leak into outputs (`Number.prototype.toFixed`, `String(number)`,
//! `JSON.stringify`, property order of objects).
//!
//! Checked against vectors produced by Node (`tools/vectors/gen.mjs`, `tests/jsfmt.rs`).

use serde_json::Value;

/// `String(n)` / `Number.prototype.toString()` (ECMA-262 Number::toString, radix 10).
pub fn number_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_string();
    }
    if n == 0.0 {
        return "0".to_string(); // also -0
    }
    if n.is_infinite() {
        return if n < 0.0 { "-Infinity" } else { "Infinity" }.to_string();
    }
    let sign = if n < 0.0 { "-" } else { "" };
    // Rust prints the shortest digit string that round-trips, like JS: "d.ddde<exp>" with a decimal exponent.
    let a = n.abs();
    let mut sci = format!("{:e}", a);
    // With k digits fixed, ECMAScript takes the candidate closest to the value and, on an exact tie, the even
    // one; Rust may pick the other one of a tie. The correctly rounded k-digit value (ties to even) is that
    // candidate whenever it reads back as the same number.
    let k = sci
        .split_once('e')
        .map_or(0, |(m, _)| m.chars().filter(char::is_ascii_digit).count());
    let closest = format!("{:.*e}", k - 1, a);
    if closest.parse::<f64>() == Ok(a) {
        sci = closest;
    }
    let (mantissa, exp) = sci
        .split_once('e')
        .expect("LowerExp always has an exponent");
    let exp: i32 = exp.parse().expect("exponent is an integer");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let point = exp + 1; // the "n" of the specification: value = 0.digits * 10^point
    let body = if k <= point && point <= 21 {
        format!("{digits}{}", "0".repeat((point - k) as usize))
    } else if 0 < point && point <= 21 {
        format!(
            "{}.{}",
            &digits[..point as usize],
            &digits[point as usize..]
        )
    } else if -6 < point && point <= 0 {
        format!("0.{}{digits}", "0".repeat((-point) as usize))
    } else {
        let e = point - 1;
        let esign = if e < 0 { '-' } else { '+' };
        if k == 1 {
            format!("{digits}e{esign}{}", e.abs())
        } else {
            format!("{}.{}e{esign}{}", &digits[..1], &digits[1..], e.abs())
        }
    };
    format!("{sign}{body}")
}

/// Number formatting of `JSON.stringify`: as `String(n)`, and `null` for NaN and the infinities.
pub fn json_number(n: f64) -> String {
    if n.is_finite() {
        number_to_string(n)
    } else {
        "null".to_string()
    }
}

/// The value of a parsed JSON number as a JS Number (`serde_json` keeps the number text; `1e999` is Infinity here).
pub fn number_to_f64(n: &serde_json::Number) -> f64 {
    n.to_string().parse().unwrap_or(f64::NAN)
}

/// `Number.prototype.toFixed(digits)`: the exact binary value is rounded half up (away from zero for negatives).
///
/// `digits` is 0..=100 as in JS (more panics, where JS throws a RangeError). Values with |n| >= 1e21 give `String(n)`.
pub fn to_fixed(n: f64, digits: usize) -> String {
    assert!(
        digits <= 100,
        "toFixed() digits argument must be between 0 and 100"
    );
    if !n.is_finite() {
        return number_to_string(n);
    }
    if n.abs() >= 1e21 {
        return number_to_string(n);
    }
    let sign = if n < 0.0 { "-" } else { "" };
    let a = n.abs();
    // Rust formats the exact binary value rounded to nearest, ties to even. A tie happens exactly when
    // a * 2^(digits+1) is an odd integer (a = j / 2^(digits+1), j odd, so a * 10^digits = j * 5^digits / 2).
    let scaled = a * 2f64.powi(digits as i32 + 1);
    let tie = scaled.fract() == 0.0 && scaled % 2.0 == 1.0;
    let body = if tie {
        // The exact expansion has digits+1 decimals and ends with 5: round half up by hand.
        let exact = format!("{:.*}", digits + 1, a);
        round_up_dropping_last(&exact, digits)
    } else {
        format!("{:.*}", digits, a)
    };
    format!("{sign}{body}")
}

/// `s` is a decimal with `digits + 1` decimals; drops the last decimal and adds one unit in the last kept place.
fn round_up_dropping_last(s: &str, digits: usize) -> String {
    let mut bytes: Vec<u8> = s.as_bytes()[..s.len() - 1].to_vec();
    if digits == 0 {
        bytes.pop(); // the trailing '.'
    }
    let mut i = bytes.len();
    loop {
        if i == 0 {
            bytes.insert(0, b'1');
            break;
        }
        i -= 1;
        match bytes[i] {
            b'.' => {}
            b'9' => bytes[i] = b'0',
            c => {
                bytes[i] = c + 1;
                break;
            }
        }
    }
    String::from_utf8(bytes).expect("ASCII digits")
}

/// Index of a canonical array-index key ("0", "7", "4294967294"), which JS orders before all other keys.
fn array_index(key: &str) -> Option<u32> {
    if key.is_empty()
        || key.len() > 10
        || !key.bytes().all(|b| b.is_ascii_digit())
        || (key.len() > 1 && key.starts_with('0'))
    {
        return None;
    }
    key.parse::<u64>()
        .ok()
        .filter(|v| *v < u32::MAX as u64)
        .map(|v| v as u32)
}

/// Own property order of a JS object whose properties were added in the order `keys`: array-index keys ascending,
/// then the others in insertion order (what `Object.keys` and `JSON.stringify` use).
pub fn js_key_order<'a>(keys: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let (mut idx, other): (Vec<_>, Vec<_>) =
        keys.into_iter().partition(|k| array_index(k).is_some());
    idx.sort_by_key(|k| array_index(k));
    idx.extend(other);
    idx
}

/// `JSON.stringify` string quoting (well-formed: lone surrogates cannot occur in a Rust string).
pub fn json_quote(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `JSON.stringify(value, replacer)` where the replacer returns `undefined` for the keys `omit` accepts
/// (the property is left out). No indentation; numbers in the JS form; object keys in JS property order.
pub fn json_stringify(value: &Value, omit: &dyn Fn(&str) -> bool) -> String {
    let mut out = String::new();
    write_json(value, omit, &mut out);
    out
}

fn write_json(value: &Value, omit: &dyn Fn(&str) -> bool, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&json_number(number_to_f64(n))),
        Value::String(s) => json_quote(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(v, omit, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut first = true;
            for k in js_key_order(map.keys().map(String::as_str)) {
                if omit(k) {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                json_quote(k, out);
                out.push(':');
                write_json(&map[k], omit, out);
            }
            out.push('}');
        }
    }
}
