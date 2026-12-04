//! Port of `test/helpers/prom.ts`: a strict parser of the Prometheus text format 0.0.4 (as written by `src/metrics`); it
//! returns an error on anything unexpected. Node's regular expressions are written out by hand (same accepted language).

use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Debug, PartialEq)]
pub struct PromSample {
    pub name: String,
    pub labels: BTreeMap<String, String>,
    pub value: f64,
}

#[derive(Clone, Debug)]
pub struct PromFamily {
    pub name: String,
    pub kind: String,
    pub help: String,
    pub samples: Vec<PromSample>,
}

#[derive(Debug)]
pub struct Prom {
    /// In order of appearance.
    pub families: Vec<PromFamily>,
    pub samples: Vec<PromSample>,
}

fn is_name(s: &str, colon: bool) -> bool {
    let mut it = s.chars();
    let ok0 = |c: char| c.is_ascii_alphabetic() || c == '_' || (colon && c == ':');
    let ok = |c: char| c.is_ascii_alphanumeric() || c == '_' || (colon && c == ':');
    matches!(it.next(), Some(c) if ok0(c)) && it.all(ok)
}

/// `VALUE_RE` and `Number(s)`.
fn parse_value(s: &str, line: &str) -> Result<f64, String> {
    let bad = || format!("bad value in: {line}");
    match s {
        "+Inf" => return Ok(f64::INFINITY),
        "-Inf" => return Ok(f64::NEG_INFINITY),
        "NaN" => return Ok(f64::NAN),
        _ => {}
    }
    let t = s.strip_prefix(['+', '-']).unwrap_or(s);
    let (mant, exp) = match t.find(['e', 'E']) {
        Some(i) => (&t[..i], Some(&t[i + 1..])),
        None => (t, None),
    };
    let (int, frac) = match mant.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (mant, None),
    };
    let digits = |x: &str| x.chars().all(|c| c.is_ascii_digit());
    let mant_ok = match frac {
        None => !int.is_empty() && digits(int),
        Some(f) => digits(int) && digits(f) && !(int.is_empty() && f.is_empty()),
    };
    let exp_ok = exp.is_none_or(|e| {
        let e = e.strip_prefix(['+', '-']).unwrap_or(e);
        !e.is_empty() && digits(e)
    });
    if !mant_ok || !exp_ok {
        return Err(bad());
    }
    s.parse::<f64>().map_err(|_| bad())
}

fn unescape(v: &str) -> String {
    let mut out = String::new();
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') => out.push('\n'),
                Some(x) => out.push(x),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// `LABEL_RE` at the start of `rest`: the name, the raw value and the consumed length.
fn label_at(rest: &str) -> Option<(&str, &str, usize)> {
    let eq = rest.find("=\"")?;
    let name = &rest[..eq];
    if !is_name(name, false) {
        return None;
    }
    let b = rest.as_bytes();
    let start = eq + 2;
    let mut i = start;
    while i < b.len() {
        match b[i] {
            b'"' => return Some((name, &rest[start..i], i + 1)),
            b'\n' => return None,
            b'\\' => {
                if matches!(b.get(i + 1), Some(b'\\' | b'"' | b'n')) {
                    i += 2;
                } else {
                    return None;
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn parse_sample(line: &str) -> Result<PromSample, String> {
    let bad = || format!("bad sample line: {line}");
    let (head, value) = line.rsplit_once(' ').ok_or_else(bad)?;
    if value.is_empty() || value.contains(char::is_whitespace) {
        return Err(bad());
    }
    let (name, labels_text) = match head.find('{') {
        Some(i) if head.ends_with('}') => (&head[..i], Some(&head[i + 1..head.len() - 1])),
        Some(_) => return Err(bad()),
        None => (head, None),
    };
    if !is_name(name, true) {
        return Err(bad());
    }
    let mut labels = BTreeMap::new();
    if let Some(mut rest) = labels_text {
        while !rest.is_empty() {
            let (k, v, used) = label_at(rest).ok_or_else(|| format!("bad label in: {line}"))?;
            if labels.insert(k.to_string(), unescape(v)).is_some() {
                return Err(format!("duplicate label in: {line}"));
            }
            rest = &rest[used..];
            if let Some(r) = rest.strip_prefix(',') {
                rest = r;
                if rest.is_empty() {
                    return Err(format!("trailing comma in: {line}"));
                }
            } else if !rest.is_empty() {
                return Err(format!("bad label separator in: {line}"));
            }
        }
    }
    Ok(PromSample {
        name: name.to_string(),
        labels,
        value: parse_value(value, line)?,
    })
}

pub fn parse_prom(text: &str) -> Result<Prom, String> {
    if !text.ends_with('\n') {
        return Err("text must end with a newline".into());
    }
    let mut families: Vec<PromFamily> = Vec::new();
    let mut samples = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut helps: BTreeMap<String, String> = BTreeMap::new();
    for line in text[..text.len() - 1].split('\n') {
        if line.is_empty() {
            return Err("blank line".into());
        }
        if let Some(r) = line.strip_prefix("# HELP ") {
            let (n, h) = r
                .split_once(' ')
                .ok_or_else(|| format!("bad HELP: {line}"))?;
            if !is_name(n, true) {
                return Err(format!("bad HELP: {line}"));
            }
            if helps.contains_key(n) {
                return Err(format!("duplicate HELP: {n}"));
            }
            if h.replace("\\\\", "").replace("\\n", "").contains('\\') {
                return Err(format!("bad escape in HELP: {line}"));
            }
            helps.insert(n.to_string(), h.to_string());
        } else if let Some(r) = line.strip_prefix("# TYPE ") {
            let (n, k) = r
                .split_once(' ')
                .ok_or_else(|| format!("bad TYPE: {line}"))?;
            if !is_name(n, true)
                || !["counter", "gauge", "histogram", "summary", "untyped"].contains(&k)
            {
                return Err(format!("bad TYPE: {line}"));
            }
            if families.iter().any(|f| f.name == n) {
                return Err(format!("duplicate TYPE: {n}"));
            }
            let help = helps
                .get(n)
                .ok_or_else(|| format!("TYPE without HELP: {n}"))?;
            families.push(PromFamily {
                name: n.to_string(),
                kind: k.to_string(),
                help: help.clone(),
                samples: Vec::new(),
            });
        } else if line.starts_with('#') {
            return Err(format!("unexpected comment: {line}"));
        } else {
            let s = parse_sample(line)?;
            let cur = families
                .last_mut()
                .ok_or_else(|| format!("sample outside its family: {line}"))?;
            let ok = if cur.kind == "histogram" {
                ["_bucket", "_sum", "_count"]
                    .iter()
                    .any(|x| s.name == format!("{}{x}", cur.name))
            } else {
                s.name == cur.name
            };
            if !ok {
                return Err(format!("sample outside its family: {line}"));
            }
            let key = format!("{}{:?}", s.name, s.labels);
            if !seen.insert(key) {
                return Err(format!("duplicate series: {line}"));
            }
            cur.samples.push(s.clone());
            samples.push(s);
        }
    }
    for f in families.iter().filter(|f| f.kind == "histogram") {
        check_histogram(f)?;
    }
    Ok(Prom { families, samples })
}

/// Per label set: le ascending, cumulative counts non-decreasing, the last bucket is +Inf and equals _count, _sum present.
fn check_histogram(f: &PromFamily) -> Result<(), String> {
    let mut groups: Vec<(BTreeMap<String, String>, Vec<&PromSample>)> = Vec::new();
    for s in &f.samples {
        let mut rest = s.labels.clone();
        rest.remove("le");
        match groups.iter_mut().find(|(k, _)| *k == rest) {
            Some((_, v)) => v.push(s),
            None => groups.push((rest, vec![s])),
        }
    }
    for (k, ss) in &groups {
        let named = |suffix: &str| -> Vec<&&PromSample> {
            ss.iter()
                .filter(|s| s.name == format!("{}{suffix}", f.name))
                .collect()
        };
        let (buckets, count, sum) = (named("_bucket"), named("_count"), named("_sum"));
        if count.len() != 1 || sum.len() != 1 || buckets.is_empty() {
            return Err(format!("incomplete histogram {} {k:?}", f.name));
        }
        let (mut prev_le, mut prev) = (f64::NEG_INFINITY, 0.0);
        for b in &buckets {
            let le = match b.labels.get("le") {
                Some(l) => parse_value(l, "le")?,
                None => f64::NAN,
            };
            if le.is_nan() || le <= prev_le {
                return Err(format!("le not ascending in {} {k:?}", f.name));
            }
            if b.value < prev {
                return Err(format!("bucket not cumulative in {} {k:?}", f.name));
            }
            prev_le = le;
            prev = b.value;
        }
        if prev_le != f64::INFINITY {
            return Err(format!("last bucket is not +Inf in {} {k:?}", f.name));
        }
        if prev != count[0].value {
            return Err(format!("+Inf bucket != _count in {} {k:?}", f.name));
        }
    }
    Ok(())
}

fn matches(s: &PromSample, labels: &[(&str, &str)]) -> bool {
    labels
        .iter()
        .all(|(k, v)| s.labels.get(*k).is_some_and(|x| x == v))
}

impl Prom {
    /// All samples with this name whose labels include `labels`.
    pub fn select(&self, name: &str, labels: &[(&str, &str)]) -> Vec<&PromSample> {
        self.samples
            .iter()
            .filter(|s| s.name == name && matches(s, labels))
            .collect()
    }

    /// The value of the one sample with this exact name and label set; `None` when absent.
    pub fn get(&self, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
        let r: Vec<_> = self
            .samples
            .iter()
            .filter(|s| s.name == name && s.labels.len() == labels.len() && matches(s, labels))
            .collect();
        assert!(r.len() <= 1, "ambiguous: {name}");
        r.first().map(|s| s.value)
    }

    pub fn family(&self, name: &str) -> Option<&PromFamily> {
        self.families.iter().find(|f| f.name == name)
    }
}
