//! Shared metrics for the pipeline and end-to-end benchmark binaries.

use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Clone, Debug, Default)]
pub(crate) struct LatencyStats {
    samples: usize,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    over_10ms: usize,
}

impl LatencyStats {
    pub(crate) fn from_micros(mut samples: Vec<u64>) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        samples.sort_unstable();
        let n = samples.len();
        let at = |pct: f64| -> f64 {
            let idx = ((n - 1) as f64 * pct).ceil() as usize;
            samples[idx.min(n - 1)] as f64 / 1_000.0
        };
        let over_10ms = samples.iter().filter(|&&us| us >= 10_000).count();
        Self {
            samples: n,
            p50_ms: at(0.50),
            p95_ms: at(0.95),
            p99_ms: at(0.99),
            max_ms: samples[n - 1] as f64 / 1_000.0,
            over_10ms,
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        json!({
            "samples": self.samples,
            "p50_ms": round3(self.p50_ms),
            "p95_ms": round3(self.p95_ms),
            "p99_ms": round3(self.p99_ms),
            "max_ms": round3(self.max_ms),
            "over_10ms": self.over_10ms,
        })
    }
}

pub(crate) fn round3(v: f64) -> f64 {
    (v * 1_000.0).round() / 1_000.0
}

pub(crate) fn wal_bytes(db_path: &std::path::Path) -> u64 {
    let wal = PathBuf::from(format!("{}-wal", db_path.display()));
    std::fs::metadata(wal).map_or(0, |m| m.len())
}

pub(crate) fn marker_ns(text: &str, prefix: &str) -> Vec<u64> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some((_, after)) = rest.split_once(prefix) {
        let Some((stamp, next)) = after.split_once('~') else {
            break;
        };
        if let Ok(ns) = stamp.parse() {
            out.push(ns);
        }
        rest = next;
    }
    out
}
