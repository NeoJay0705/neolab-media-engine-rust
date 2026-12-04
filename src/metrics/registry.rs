//! Port of `node:src/metrics/registry.ts`: a minimal metrics registry with Prometheus text format 0.0.4 exposition
//! (P4 design §1 D1, D3): push counters, histograms, and counters/gauges whose samples are read from a callback at
//! scrape time. Numbers are formatted as JS does (`crate::jsfmt::number_to_string`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::jsfmt::number_to_string;

/// Label pairs in insertion order (a JS object's property order: label names cannot be array indices).
pub type Labels = Vec<(String, String)>;

pub struct Sample {
    pub labels: Labels,
    pub value: f64,
}

impl Sample {
    pub fn new(value: f64) -> Sample {
        Sample {
            labels: Vec::new(),
            value,
        }
    }

    pub fn labelled(labels: &[(&str, &str)], value: f64) -> Sample {
        Sample {
            labels: labels
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            value,
        }
    }
}

/// `Counter`.
#[derive(Clone)]
pub struct Counter(Rc<Cell<f64>>);

impl Counter {
    /// `inc(n)`.
    pub fn inc(&self, n: f64) {
        self.0.set(self.0.get() + n);
    }
}

struct Series {
    labels: Labels,
    /// Non-cumulative; the last slot is +Inf.
    counts: Vec<u64>,
    sum: f64,
    count: u64,
}

struct HistInner {
    label_names: Vec<String>,
    buckets: Vec<f64>,
    series: RefCell<Vec<(String, Rc<RefCell<Series>>)>>,
}

/// `Histogram`.
#[derive(Clone)]
pub struct Histogram(Rc<HistInner>);

/// `HistogramSeries`.
#[derive(Clone)]
pub struct HistogramSeries {
    buckets: Rc<HistInner>,
    s: Rc<RefCell<Series>>,
}

impl HistogramSeries {
    pub fn observe(&self, v: f64) {
        let b = &self.buckets.buckets;
        let mut i = 0;
        while i < b.len() && v > b[i] {
            i += 1;
        }
        let mut s = self.s.borrow_mut();
        s.counts[i] += 1;
        s.sum += v;
        s.count += 1;
    }
}

impl Histogram {
    /// The series for these label values (created on first use); a missing label value is "".
    pub fn labels(&self, values: &[(&str, &str)]) -> HistogramSeries {
        let h = &self.0;
        let labels: Labels = h
            .label_names
            .iter()
            .map(|n| {
                let v = values
                    .iter()
                    .find(|(k, _)| k == n)
                    .map_or("", |(_, v)| *v)
                    .to_string();
                (n.clone(), v)
            })
            .collect();
        let key = labels
            .iter()
            .map(|(_, v)| v.as_str())
            .collect::<Vec<_>>()
            .join("\u{0}");
        let mut all = h.series.borrow_mut();
        let s = match all.iter().find(|(k, _)| *k == key) {
            Some((_, s)) => Rc::clone(s),
            None => {
                let s = Rc::new(RefCell::new(Series {
                    labels,
                    counts: vec![0; h.buckets.len() + 1],
                    sum: 0.0,
                    count: 0,
                }));
                all.push((key, Rc::clone(&s)));
                s
            }
        };
        HistogramSeries {
            buckets: Rc::clone(&self.0),
            s,
        }
    }
}

type RenderFn = Box<dyn Fn(&mut Vec<String>) -> Result<(), String>>;

fn valid_name(s: &str) -> bool {
    let mut it = s.chars();
    matches!(it.next(), Some(c) if c.is_ascii_alphabetic() || c == '_' || c == ':')
        && it.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
}

fn valid_label_name(s: &str) -> bool {
    let mut it = s.chars();
    matches!(it.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && it.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `escapeLabelValue`.
pub fn escape_label_value(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn escape_help(v: &str) -> String {
    v.replace('\\', "\\\\").replace('\n', "\\n")
}

/// `formatValue`.
pub fn format_value(v: f64) -> String {
    if v.is_nan() {
        "NaN".into()
    } else if v == f64::INFINITY {
        "+Inf".into()
    } else if v == f64::NEG_INFINITY {
        "-Inf".into()
    } else {
        number_to_string(v)
    }
}

fn label_pairs(labels: &Labels, extra: Option<(&str, &str)>) -> Result<String, String> {
    let mut parts = Vec::new();
    for (k, v) in labels {
        if !valid_label_name(k) {
            return Err(format!("invalid label name: {k}"));
        }
        parts.push(format!("{k}=\"{}\"", escape_label_value(v)));
    }
    if let Some((k, v)) = extra {
        parts.push(format!("{k}=\"{}\"", escape_label_value(v)));
    }
    Ok(if parts.is_empty() {
        String::new()
    } else {
        format!("{{{}}}", parts.join(","))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetricType {
    Counter,
    Gauge,
}

impl MetricType {
    fn as_str(self) -> &'static str {
        match self {
            MetricType::Counter => "counter",
            MetricType::Gauge => "gauge",
        }
    }
}

#[derive(Default)]
pub struct Registry {
    families: RefCell<Vec<(String, RenderFn)>>,
}

impl Registry {
    pub fn new() -> Registry {
        Registry::default()
    }

    fn add(&self, name: &str, help: &str, ty: &str, f: RenderFn) -> Result<(), String> {
        if !valid_name(name) {
            return Err(format!("invalid metric name: {name}"));
        }
        let mut fams = self.families.borrow_mut();
        if fams.iter().any(|(n, _)| n == name) {
            return Err(format!("duplicate metric: {name}"));
        }
        let (name_s, help_s, ty_s) = (name.to_string(), escape_help(help), ty.to_string());
        fams.push((
            name.to_string(),
            Box::new(move |out| {
                out.push(format!("# HELP {name_s} {help_s}"));
                out.push(format!("# TYPE {name_s} {ty_s}"));
                f(out)
            }),
        ));
        Ok(())
    }

    /// A counter incremented by the caller.
    pub fn counter(&self, name: &str, help: &str) -> Result<Counter, String> {
        let value = Rc::new(Cell::new(0.0));
        let v = Rc::clone(&value);
        let n = name.to_string();
        self.add(
            name,
            help,
            "counter",
            Box::new(move |out| {
                out.push(format!("{n} {}", format_value(v.get())));
                Ok(())
            }),
        )?;
        Ok(Counter(value))
    }

    /// A counter or gauge whose samples are read from `collect` at every scrape.
    pub fn collected(
        &self,
        ty: MetricType,
        name: &str,
        help: &str,
        collect: impl Fn() -> Vec<Sample> + 'static,
    ) -> Result<(), String> {
        let n = name.to_string();
        self.add(
            name,
            help,
            ty.as_str(),
            Box::new(move |out| {
                for s in collect() {
                    out.push(format!(
                        "{n}{} {}",
                        label_pairs(&s.labels, None)?,
                        format_value(s.value)
                    ));
                }
                Ok(())
            }),
        )
    }

    pub fn histogram(
        &self,
        name: &str,
        help: &str,
        label_names: &[&str],
        buckets: &[f64],
    ) -> Result<Histogram, String> {
        for (i, b) in buckets.iter().enumerate() {
            if !b.is_finite() || (i > 0 && *b <= buckets[i - 1]) {
                return Err(format!(
                    "histogram buckets must be finite and ascending: {name}"
                ));
            }
        }
        let h = Rc::new(HistInner {
            label_names: label_names.iter().map(|s| (*s).to_string()).collect(),
            buckets: buckets.to_vec(),
            series: RefCell::new(Vec::new()),
        });
        let hh = Rc::clone(&h);
        let n = name.to_string();
        self.add(
            name,
            help,
            "histogram",
            Box::new(move |out| {
                for (_, s) in hh.series.borrow().iter() {
                    let s = s.borrow();
                    let mut cum = 0u64;
                    for (i, b) in hh.buckets.iter().enumerate() {
                        cum += s.counts[i];
                        out.push(format!(
                            "{n}_bucket{} {cum}",
                            label_pairs(&s.labels, Some(("le", &format_value(*b))))?
                        ));
                    }
                    out.push(format!(
                        "{n}_bucket{} {}",
                        label_pairs(&s.labels, Some(("le", "+Inf")))?,
                        s.count
                    ));
                    out.push(format!(
                        "{n}_sum{} {}",
                        label_pairs(&s.labels, None)?,
                        format_value(s.sum)
                    ));
                    out.push(format!(
                        "{n}_count{} {}",
                        label_pairs(&s.labels, None)?,
                        s.count
                    ));
                }
                Ok(())
            }),
        )?;
        Ok(Histogram(h))
    }

    /// Text format 0.0.4. Error: a collected sample has an invalid label name (Node: the render throws).
    pub fn render(&self) -> Result<String, String> {
        let mut out = Vec::new();
        for (_, f) in self.families.borrow().iter() {
            f(&mut out)?;
        }
        Ok(out.join("\n") + "\n")
    }
}
