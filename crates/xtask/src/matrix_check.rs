//! Validate `crates/hya-e2e/matrix.toml` against Track P tests.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

const MATRIX_REL: &str = "crates/hya-e2e/matrix.toml";

#[derive(Deserialize)]
struct Matrix {
    #[serde(default)]
    scenario: Vec<Scenario>,
    #[serde(default)]
    retired: Vec<Retired>,
}
#[derive(Deserialize)]
struct Scenario {
    id: String,
    title: String,
    track: String,
    path: String,
}
#[derive(Deserialize)]
struct Retired {
    id: String,
    reason: String,
}

pub fn run(_args: Vec<String>) -> Result<()> {
    let root = crate::workspace::root();
    let m: Matrix = toml::from_str(&std::fs::read_to_string(root.join(MATRIX_REL))?)?;
    let (mut problems, mut seen) = (Vec::new(), BTreeSet::new());
    let (mut used, mut reg) = (
        BTreeMap::<u32, BTreeSet<u32>>::new(),
        BTreeMap::<String, Vec<&str>>::new(),
    );

    for id in m
        .scenario
        .iter()
        .map(|s| s.id.as_str())
        .chain(m.retired.iter().map(|r| r.id.as_str()))
    {
        if !seen.insert(id) {
            problems.push(format!("duplicate id `{id}`"));
        }
        let ok = if let Some(r) = id.strip_prefix("I.") {
            !r.is_empty() && r.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        } else if let Some((a, b)) = id.strip_prefix('T').and_then(|r| r.split_once('.'))
            && let (Ok(maj), Ok(min)) = (a.parse(), b.parse())
        {
            used.entry(maj).or_default().insert(min);
            true
        } else {
            false
        };
        if !ok {
            problems.push(format!("malformed id `{id}`"));
        }
    }
    for r in m.retired.iter().filter(|r| r.reason.trim().is_empty()) {
        problems.push(format!("retired id `{}` has an empty reason", r.id));
    }
    for (maj, mins) in &used {
        let max = mins.iter().next_back().copied().unwrap_or(0);
        let gaps: Vec<_> = (1..=max)
            .filter(|n| !mins.contains(n))
            .map(|n| format!("T{maj}.{n}"))
            .collect();
        if !gaps.is_empty() {
            problems.push(format!("undeclared gaps in T{maj}: {}", gaps.join(", ")));
        }
    }
    for s in &m.scenario {
        if !root.join(&s.path).exists() {
            problems.push(format!("`{}` ({}) missing `{}`", s.id, s.title, s.path));
        }
        if s.track == "P" {
            reg.entry(s.path.clone()).or_default().push(&s.id);
        }
    }
    for (path, ids) in &reg {
        let full = root.join(path);
        if full.exists() && count_tests(&full)? == 0 {
            problems.push(format!("`{path}` ({ids:?}) contains no test function"));
        }
    }
    for p in crate::workspace::files_with_ext(&root.join("crates/hya-e2e/tests/it"), "rs")? {
        let rel = p.strip_prefix(&root)?.to_string_lossy().replace('\\', "/");
        if !reg.contains_key(&rel) {
            let n = count_tests(&p)?;
            if n > 0 {
                problems.push(format!("`{rel}` has {n} test(s) with no matrix entry"));
            }
        }
    }
    if problems.is_empty() {
        println!(
            "matrix-check: ok — {} scenario(s), {} retired id(s)",
            m.scenario.len(),
            m.retired.len()
        );
        return Ok(());
    }
    for p in &problems {
        eprintln!("matrix-check: {p}");
    }
    bail!("{} problem(s) in {MATRIX_REL}", problems.len())
}

fn count_tests(path: &Path) -> Result<usize> {
    let src = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let (mut count, mut attr) = (0, false);
    for l in src.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if l.starts_with("#[") {
            attr |= l.contains("test");
            continue;
        }
        if attr && (l.starts_with("fn ") || l.starts_with("async fn ")) {
            count += 1;
        }
        attr = false;
    }
    Ok(count)
}
