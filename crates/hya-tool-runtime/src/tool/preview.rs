//! Query-local ranking. The source stays in its existing artifact, never a
//! second index. Keep only term statistics and a bounded set of candidate rows.
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::LazyLock;

use hya_domain::domain::context_tokens::{CalibratedTokenizer, Tokenizer};
use regex::Regex;
use serde_json::Value;

use super::path::MAX_FILE_URI_BODY;

const MAX_TERMS: usize = 16;
const TOP: usize = 32;
const LINE_BYTES: usize = 768;
const MAX_PATTERNS: usize = 128;

static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(error(?:\[\w+\])?|fatal|failed|failure|panic(?:ked)?|exception|traceback|segfault|timeout|assertionerror)\b").unwrap_or_else(|_| unreachable!("static diagnostic pattern"))
});

#[derive(Clone, Debug)]
pub struct Preview {
    pub tokens: usize,
    intent: String,
}

pub const PREVIEW_THRESHOLD_BYTES: u64 = 8 * 1024;
pub const PREVIEW_HEAD_BYTES: usize = 3 * 1024;
pub const PREVIEW_TAIL_BYTES: usize = 5 * 1024;
/// Show the whole text rather than hide less than this. Longer than any marker,
/// so a preview is always shorter than its source.
pub const PREVIEW_MIN_OMITTED_BYTES: usize = 512;

impl Preview {
    /// Leave room for subsequent calls. Use the existing calibrated estimator
    /// for output as well as the request, without sending user text to tools.
    pub fn new(remaining: usize, intent: String) -> Self {
        Self {
            tokens: (remaining / 8).clamp(800, 2000),
            intent,
        }
    }

    /// A body over 8 KiB gets a head and tail preview with an artifact handle,
    /// as long as `read` can still load and search the artifact.
    pub fn eligible(bytes: u64) -> bool {
        bytes > PREVIEW_THRESHOLD_BYTES && bytes <= MAX_FILE_URI_BODY
    }

    pub fn excerpt(&self, body: &str) -> String {
        rank(body, &self.intent, self.tokens, false)
    }
}

pub fn search(body: &str, query: &str) -> String {
    search_with_budget(body, query, 2000)
}

pub fn search_with_budget(body: &str, query: &str, tokens: usize) -> String {
    rank(body, query, tokens, true)
}

// Normalize runs of digits in the first tokens only. Limit cardinality so
// generated identifiers cannot turn the histogram into another copy of the log.
fn pattern(line: &str) -> String {
    let mut s = String::new();
    let mut digit = false;
    for c in line.chars().take(96) {
        if c.is_ascii_digit() {
            if !digit {
                s.push('#');
            }
            digit = true;
        } else {
            digit = false;
            s.push(c);
        }
    }
    s
}

// Keep compact JSON arrays searchable by record. A majority value in a
// low-cardinality field is a useful signal even in non-English data.
fn records(body: &str) -> Option<(String, Vec<bool>)> {
    if body.len() > 2 * 1024 * 1024 || !body.trim_start().starts_with('[') {
        return None;
    }
    let rows: Vec<Value> = serde_json::from_str(body).ok()?;
    if !(2..=10_000).contains(&rows.len()) || !rows.iter().all(Value::is_object) {
        return None;
    }
    let mut rare = vec![false; rows.len()];
    if rows.len() >= 20 {
        for key in rows.first()?.as_object()?.keys().take(24) {
            let mut counts = HashMap::new();
            for row in &rows {
                let v = row.get(key);
                if v.is_some_and(|v| v.is_array() || v.is_object()) || counts.len() > 8 {
                    counts.clear();
                    break;
                }
                *counts.entry(v).or_insert(0usize) += 1;
            }
            if counts.values().any(|n| n * 10 >= rows.len() * 9) {
                for (flag, row) in rare.iter_mut().zip(&rows) {
                    *flag |= counts.get(&row.get(key)).is_some_and(|&n| n <= 2);
                }
            }
        }
    }
    let mut text = String::with_capacity(body.len());
    for row in rows {
        text.push_str(&row.to_string());
        text.push('\n');
    }
    Some((text, rare))
}

fn terms(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in query.split(|c: char| !c.is_alphanumeric() && c != '_') {
        if word.is_empty() || word.len() > 96 {
            continue;
        }
        let word = word.to_lowercase();
        if !out.contains(&word) {
            out.push(word);
        }
        if out.len() == MAX_TERMS {
            break;
        }
    }
    out
}

fn frequencies(line: &str, terms: &[String]) -> [usize; MAX_TERMS] {
    let mut counts = [0; MAX_TERMS];
    if !terms.is_empty() {
        let lower = line.to_lowercase();
        for (n, term) in counts.iter_mut().zip(terms) {
            *n = lower.matches(term).count();
        }
    }
    counts
}

fn excerpt(line: &str, terms: &[String], diagnostic: bool, width: usize) -> String {
    if line.len() <= width {
        return line.to_owned();
    }
    let at = diagnostic
        .then(|| DIAGNOSTIC.find(line))
        .flatten()
        .map(|m| m.start())
        .or_else(|| {
            let lower = line.to_lowercase();
            let found = terms.iter().find_map(|term| lower.find(term))?;
            if line.is_ascii() {
                return Some(found);
            }
            // Lowercasing can change byte offsets (for example U+0130).
            let mut pos = 0;
            for (i, ch) in line.char_indices() {
                pos += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
                if pos > found {
                    return Some(i);
                }
            }
            None
        })
        .unwrap_or(0);
    let start = line.floor_char_boundary(at.saturating_sub(width / 3).min(line.len() - width));
    let end = line.floor_char_boundary(start + width);
    format!(
        "{}{}{}",
        if start == 0 { "" } else { "…" },
        &line[start..end],
        if end == line.len() { "" } else { "…" }
    )
}

fn rank(body: &str, query: &str, tokens: usize, search: bool) -> String {
    let parsed = records(body);
    let (text, label) = parsed
        .as_ref()
        .map_or((body, "line"), |(s, _)| (s.as_str(), "row"));
    let terms = terms(query);
    let mut df = [0usize; MAX_TERMS];
    let mut patterns = HashMap::new();
    let mut n = 0usize;
    for line in text.lines() {
        n += 1;
        if line.trim().is_empty() {
            continue;
        }
        for (d, count) in df
            .iter_mut()
            .zip(frequencies(line, &terms))
            .take(terms.len())
        {
            *d += usize::from(count != 0);
        }
        if !search && parsed.is_none() && patterns.len() <= MAX_PATTERNS {
            *patterns.entry(pattern(line)).or_insert(0usize) += 1;
        }
    }
    let repeated =
        patterns.len() <= MAX_PATTERNS && n >= 20 && patterns.values().any(|count| *count >= n / 2);
    let avg = text.len().max(1) as f64 / n.max(1) as f64;
    let mut top = BinaryHeap::new();
    let mut priority: Vec<_> = (0..terms.len()).collect();
    priority.sort_by_key(|&i| df[i]);
    let anchors: Vec<_> = priority.into_iter().map(|i| terms[i].clone()).collect();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let tf = frequencies(line, &terms);
        // BM25, k1=1.2, b=0.75. Use byte length as a cheap length proxy.
        let mut score = 0.0;
        for (&f, &d) in tf
            .iter()
            .zip(&df)
            .take(terms.len())
            .filter(|(f, _)| **f > 0)
        {
            // A repeated field name (e.g. "status") is not a reason to
            // return dozens of ordinary rows in an automatic preview.
            if !search && n >= 20 && d * 10 >= n * 9 {
                continue;
            }
            let idf = ((n as f64 + 1.0) / (d as f64 + 0.5)).ln();
            score +=
                idf * f as f64 * 2.2 / (f as f64 + 1.2 * (0.25 + 0.75 * line.len() as f64 / avg));
        }
        let diagnostic = !search && DIAGNOSTIC.is_match(line);
        if !search {
            let rare = parsed.as_ref().is_some_and(|(_, flags)| flags[i])
                || (repeated && patterns.get(&pattern(line)).is_some_and(|&v| v <= 2));
            if diagnostic {
                score += 12.0;
            }
            if rare {
                score += 8.0;
            }
            if i == 0 || i + 1 == n {
                score += 0.001;
            } else if !repeated && parsed.is_none() && (i < 4 || i + 8 >= n) {
                // Keep some surrounding text when the intent finds no hits.
                score += 0.0001;
            }
        }
        if score <= 0.0 {
            continue;
        }
        let key = ((score * 1e6) as u64, i, line, diagnostic);
        if top.len() == TOP {
            if top.peek().is_some_and(|Reverse(v)| *v >= key) {
                continue;
            }
            top.pop();
        }
        top.push(Reverse(key));
    }

    let mut selected = Vec::new();
    let mut context = Vec::new();
    let mut left = tokens;
    let mut bytes = tokens.saturating_mul(4);
    let mut seen = Vec::new();
    for Reverse((_, i, line, diagnostic)) in top.into_sorted_vec() {
        if repeated {
            let k = pattern(line);
            if seen.contains(&k) {
                continue;
            }
            seen.push(k);
        }
        let render = |width| {
            format!(
                "{label} {}: {}\n",
                i + 1,
                excerpt(line, &anchors, diagnostic, width)
            )
        };
        let mut s = render(LINE_BYTES);
        if selected.is_empty() && CalibratedTokenizer.count_text(&s) > left {
            s = render(300);
        }
        let cost = CalibratedTokenizer.count_text(&s);
        if cost <= left && s.len() <= bytes {
            left -= cost;
            bytes -= s.len();
            selected.push((i, s));
            if diagnostic && parsed.is_none() {
                context.extend([i.saturating_sub(1), i + 1, i + 2]);
            }
        }
    }
    // Surround diagnostics with their source location/stack, after reserving
    // the hits. Do not restore repeated progress lines we just collapsed.
    if !context.is_empty() && left > 0 {
        context.sort_unstable();
        for (i, line) in text.lines().enumerate() {
            if context.binary_search(&i).is_err()
                || line.trim().is_empty()
                || selected.iter().any(|(j, _)| *j == i)
                || (repeated && patterns.get(&pattern(line)).is_some_and(|&c| c > 2))
            {
                continue;
            }
            let s = format!(
                "line {}: {}\n",
                i + 1,
                excerpt(line, &terms, false, LINE_BYTES)
            );
            let cost = CalibratedTokenizer.count_text(&s);
            if cost <= left && s.len() <= bytes {
                left -= cost;
                bytes -= s.len();
                selected.push((i, s));
            }
        }
    }
    selected.sort_unstable_by_key(|(i, _)| *i);
    selected.into_iter().map(|(_, s)| s).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_middle_of_repeated_log_and_collapses_noise() {
        let log: String = (0..3000)
            .map(|i| {
                if i == 1456 {
                    format!("ERROR job={i} payment timeout\n")
                } else {
                    format!("INFO job={i} payment completed\n")
                }
            })
            .collect();
        assert_eq!(log.len(), 94889);
        let s = Preview::new(50000, "payment timeout".into()).excerpt(&log);
        assert!(
            s.contains("line 1457: ERROR job=1456 payment timeout"),
            "{s}"
        );
        assert!(s.len() < 300);
        assert_eq!(
            search(&log, "TIMEOUT"),
            "line 1457: ERROR job=1456 payment timeout\n"
        );
        assert!(search(&log, "nonexistent").is_empty());
    }

    #[test]
    fn rare_log_and_json_values_need_no_english_keywords() {
        let preview = Preview::new(10000, String::new());
        let log = "作业 120 正常\n".repeat(40) + "作业 222 延迟\n" + &"作业 234 正常\n".repeat(40);
        assert!(preview.excerpt(&log).contains("line 41: 作业 222 延迟"));
        let rows = (0..150)
            .map(|i| serde_json::json!({"id":i,"state":if i == 37 {"滞留"} else {"正常"}}))
            .collect::<Vec<_>>();
        let raw = Value::Array(rows).to_string();
        let summary = preview.excerpt(&raw);
        assert!(
            summary.contains("row 38:") && summary.contains("滞留"),
            "{summary}"
        );
        assert!(search(&raw, "滞留").contains("row 38:"));
    }

    #[test]
    fn budgets_scale_and_hits_survive_long_utf8_lines() {
        let text = "🌙".repeat(8000) + "needle" + &"月".repeat(8000);
        for (remaining, budget) in [(1000, 800), (9600, 1200), (64000, 2000)] {
            let p = Preview::new(remaining, "needle".into());
            assert_eq!(p.tokens, budget);
            let got = p.excerpt(&text);
            assert!(got.contains("needle"));
            assert!(CalibratedTokenizer.count_text(&got) <= budget);
        }
    }

    #[test]
    fn keeps_diagnostic_context_and_rare_match_on_a_long_line() {
        let text = "progress 10\n".repeat(50)
            + "error[E0308]: mismatched types\n --> src/lib.rs:10:8\n  expected string\n"
            + &"progress 50\n".repeat(50);
        let got = Preview::new(5000, String::new()).excerpt(&text);
        assert!(
            got.contains("error[E0308]")
                && got.contains("src/lib.rs:10:8")
                && got.contains("expected string")
        );
        let raw = "İ".repeat(8000) + "柚子" + &"🍋".repeat(8000);
        assert!(search_with_budget(&raw, "柚子", 500).contains("柚子"));
    }

    #[test]
    fn preserves_order_after_ranking_and_respects_both_caps() {
        let text = (1..=100)
            .map(|i| format!("ERROR {} {i}\n", "?!".repeat(240)))
            .collect::<String>();
        let s = search(&text, "error");
        assert!(!s.is_empty());
        assert!(CalibratedTokenizer.count_text(&s) <= 2000);
        assert!(s.len() <= 8000);
        let nums: Vec<_> = s
            .lines()
            .filter_map(|line| {
                line.strip_prefix("line ")?
                    .split_once(':')?
                    .0
                    .parse::<usize>()
                    .ok()
            })
            .collect();
        assert!(nums.windows(2).all(|p| p[0] < p[1]));
    }
}
