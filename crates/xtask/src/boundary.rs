//! Core/bundle boundary guard (ADR-0040), run by `cargo test -p xtask`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::str::FromStr as _;

use anyhow::Context as _;
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    scan: Scan,
    identifiers: Identifiers,
    rings: crate::rings::Rings,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scan {
    roots: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identifiers {
    deny: Vec<String>,
    #[serde(default)]
    exempt: Vec<String>,
}

fn identifier_findings(
    root: &Path,
    cfg: &Config,
) -> anyhow::Result<BTreeMap<String, BTreeSet<String>>> {
    let deny: Vec<Vec<String>> = cfg.identifiers.deny.iter().map(|d| words(d)).collect();
    let files = source_files(root, &cfg.scan)?;
    let workers = std::thread::available_parallelism()
        .map_or(2, usize::from)
        .min(files.len().max(1));
    let chunk_size = files.len().div_ceil(workers).max(1);
    let mut findings = BTreeMap::new();
    std::thread::scope(|scope| -> anyhow::Result<()> {
        let handles: Vec<_> = files
            .chunks(chunk_size)
            .map(|chunk| {
                let deny = &deny;
                scope.spawn(move || -> anyhow::Result<Vec<(String, BTreeSet<String>)>> {
                    let mut local = Vec::new();
                    for file in chunk {
                        let path = file
                            .strip_prefix(root)
                            .unwrap_or(file)
                            .to_string_lossy()
                            .replace('\\', "/");
                        let text = std::fs::read_to_string(file)
                            .with_context(|| format!("read {path}"))?;
                        // Every word produced by `words(ident)` is a contiguous lowercased slice
                        // of `ident`, so any matching identifier requires all words of at least
                        // one deny sequence to appear in the lowercased file text.
                        let lower = text.to_lowercase();
                        if !deny.iter().any(|seq| {
                            !seq.is_empty() && seq.iter().all(|w| lower.contains(w.as_str()))
                        }) {
                            continue;
                        }
                        let idents = if path.ends_with(".rs") {
                            rust_identifiers(&text)?
                        } else {
                            c_like_identifiers(&text)
                        };
                        let mut hits = BTreeSet::new();
                        for (q, ident) in idents {
                            if exempt(&cfg.identifiers.exempt, &path, q.as_deref(), &ident) {
                                continue;
                            }
                            let iw = words(&ident);
                            for (name, seq) in cfg.identifiers.deny.iter().zip(deny) {
                                if !seq.is_empty()
                                    && iw.windows(seq.len()).any(|w| w == seq.as_slice())
                                {
                                    hits.insert(name.clone());
                                }
                            }
                        }
                        if !hits.is_empty() {
                            local.push((path, hits));
                        }
                    }
                    Ok(local)
                })
            })
            .collect();
        for handle in handles {
            for (path, hits) in handle
                .join()
                .map_err(|_| anyhow::anyhow!("boundary worker panicked"))??
            {
                findings.insert(path, hits);
            }
        }
        Ok(())
    })?;
    Ok(findings)
}

fn exempt(list: &[String], file: &str, q: Option<&str>, ident: &str) -> bool {
    list.iter().any(|e| match e.rsplit_once("::") {
        Some((s, n)) if s.contains('/') => n == ident && (file == s || file.starts_with(s)),
        Some((p, n)) => n == ident && q == Some(p),
        None => e == ident,
    })
}

fn source_files(root: &Path, scan: &Scan) -> anyhow::Result<Vec<PathBuf>> {
    let excl: Vec<_> = scan.exclude.iter().map(|e| root.join(e)).collect();
    let include = |p: &Path| {
        p.extension()
            .is_some_and(|e| matches!(e.to_str(), Some("rs" | "ts" | "tsx" | "proto" | "h")))
            && !excl.iter().any(|e| p.starts_with(e))
            && !is_test_or_generated(p.strip_prefix(root).unwrap_or(p))
    };
    let mut files = Vec::new();
    for r in &scan.roots {
        let entry = root.join(r);
        if entry.is_file() {
            if include(&entry) {
                files.push(entry);
            }
        } else if entry.exists() {
            let mut stack = vec![entry];
            while let Some(dir) = stack.pop() {
                for e in std::fs::read_dir(&dir)? {
                    let e = e?;
                    let (p, name) = (e.path(), e.file_name());
                    if e.file_type()?.is_dir() {
                        if name != "target" && name != "node_modules" && name != ".git" {
                            stack.push(p);
                        }
                    } else if include(&p) {
                        files.push(p);
                    }
                }
            }
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

fn is_test_or_generated(path: &Path) -> bool {
    let comps: Vec<_> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if comps.iter().any(|c| {
        matches!(
            c.as_str(),
            "tests"
                | "test"
                | "benches"
                | "examples"
                | "fixtures"
                | "gen"
                | "target"
                | "e2e"
                | "tui-exp"
        )
    }) {
        return true;
    }
    let n = comps.last().map_or("", String::as_str);
    n == "tests.rs"
        || n.ends_with("_tests.rs")
        || n.ends_with(".test.ts")
        || n.ends_with(".test.tsx")
        || n.ends_with(".spec.ts")
        || n.ends_with(".spec.tsx")
        || n.ends_with(".gen.ts")
        || n.ends_with(".generated.ts")
}

fn words(ident: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in ident.split('_').filter(|p| !p.is_empty()) {
        let chars: Vec<char> = part.chars().collect();
        let mut word = String::new();
        for (i, &c) in chars.iter().enumerate() {
            if c.is_uppercase()
                && !word.is_empty()
                && (chars[i - 1].is_lowercase()
                    || chars[i - 1].is_ascii_digit()
                    || chars.get(i + 1).is_some_and(|n| n.is_lowercase()))
            {
                out.push(std::mem::take(&mut word));
            }
            word.extend(c.to_lowercase());
        }
        if !word.is_empty() {
            out.push(word);
        }
    }
    out
}

fn rust_identifiers(text: &str) -> anyhow::Result<Vec<(Option<String>, String)>> {
    let mut out = Vec::new();
    collect_rust(
        TokenStream::from_str(text).map_err(|e| anyhow::anyhow!("{e}"))?,
        &mut out,
    );
    Ok(out)
}

fn collect_rust(stream: TokenStream, out: &mut Vec<(Option<String>, String)>) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let (mut i, mut skip) = (0, false);
    while i < tokens.len() {
        match &tokens[i] {
            TokenTree::Punct(p) if p.as_char() == '#' => {
                if let Some(TokenTree::Group(attr)) = tokens.get(i + 1)
                    && attr.delimiter() == Delimiter::Bracket
                {
                    let s = attr.stream().to_string().replace(' ', "");
                    if s.starts_with("cfg(test") || s == "test" || s.starts_with("tokio::test") {
                        skip = true;
                    }
                    i += 2;
                    continue;
                }
            }
            TokenTree::Group(g) => {
                if skip && g.delimiter() == Delimiter::Brace {
                    skip = false;
                } else {
                    collect_rust(g.stream(), out);
                }
            }
            TokenTree::Ident(id) if !skip => {
                let q = (i >= 3)
                    .then(|| match (&tokens[i - 3], &tokens[i - 2], &tokens[i - 1]) {
                        (TokenTree::Ident(q), TokenTree::Punct(a), TokenTree::Punct(b))
                            if a.as_char() == ':' && b.as_char() == ':' =>
                        {
                            Some(q.to_string())
                        }
                        _ => None,
                    })
                    .flatten();
                out.push((q, id.to_string()));
            }
            TokenTree::Punct(p) if skip && p.as_char() == ';' => skip = false,
            _ => {}
        }
        i += 1;
    }
}

fn c_like_identifiers(text: &str) -> Vec<(Option<String>, String)> {
    let chars: Vec<char> = text.chars().collect();
    let (mut out, mut i, mut tmpl, mut brace, mut last) =
        (Vec::new(), 0, Vec::new(), 0usize, Vec::<String>::new());
    while i < chars.len() {
        let (c, next) = (chars[i], chars.get(i + 1).copied());
        if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
        } else if c == '"' || c == '\'' {
            i += 1;
            while i < chars.len() && chars[i] != c && chars[i] != '\n' {
                if chars[i] == '\\' {
                    i += 1;
                }
                i += 1;
            }
            i += 1;
        } else if c == '`' || (c == '}' && tmpl.last() == Some(&brace)) {
            if c == '}' {
                tmpl.pop();
            }
            i += 1;
            while i < chars.len() {
                match chars[i] {
                    '\\' => i += 2,
                    '`' => {
                        i += 1;
                        break;
                    }
                    '$' if chars.get(i + 1) == Some(&'{') => {
                        tmpl.push(brace);
                        i += 2;
                        break;
                    }
                    _ => i += 1,
                }
            }
        } else if c.is_alphabetic() || c == '_' || c == '$' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$')
            {
                i += 1;
            }
            let id: String = chars[start..i].iter().collect();
            let q = (last.len() >= 2 && last[last.len() - 1] == ".")
                .then(|| last[last.len() - 2].clone());
            last.push(id.clone());
            out.push((q, id));
            continue;
        } else {
            if c == '{' {
                brace += 1;
            } else if c == '}' {
                brace = brace.saturating_sub(1);
            }
            if !c.is_whitespace() {
                last.push(c.to_string());
            }
            i += 1;
        }
        if last.len() > 4 {
            last.drain(..last.len() - 4);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn repository() -> (PathBuf, Config) {
        let root = crate::workspace::root();
        let text = std::fs::read_to_string(root.join("crates/xtask/boundary.toml")).unwrap();
        (root, toml::from_str(&text).unwrap())
    }

    #[test]
    fn core_names_no_bundle_domain_word() {
        let (root, cfg) = repository();
        let found = identifier_findings(&root, &cfg).unwrap();
        assert!(
            found.is_empty(),
            "core source names bundle domain words: {found:?}"
        );
    }

    #[test]
    fn rings_depend_only_inward() {
        let (root, cfg) = repository();
        let found = crate::rings::violations(&root, &cfg.rings).unwrap();
        assert!(
            found.is_empty(),
            "crates depend on an outer ring: {found:?}"
        );
    }

    #[test]
    fn scanner_splits_words_and_skips_comments_literals_and_tests() {
        assert_eq!(words("SubagentGovernor"), ["subagent", "governor"]);
        assert_eq!(words("LSPPlane"), ["lsp", "plane"]);
        let src = r#"// subagent
            fn plain(f: &mut fmt::Formatter<'_>) { let s = "mailbox"; let _ = mpsc::channel(1); }
            fn real_hit() { let goal_driver = 1; }
            #[cfg(test)] mod tests { fn team() {} }"#;
        let ex = vec!["fmt::Formatter".into(), "mpsc::channel".into()];
        let found: BTreeSet<_> = rust_identifiers(src)
            .unwrap()
            .into_iter()
            .filter(|(q, i)| !exempt(&ex, "crates/demo/src/lib.rs", q.as_deref(), i))
            .flat_map(|(_, i)| words(&i))
            .collect();
        assert!(
            found.contains("goal")
                && !found.contains("subagent")
                && !found.contains("mailbox")
                && !found.contains("team")
                && !found.contains("formatter")
        );
        let ts: Vec<_> = c_like_identifiers("// team\nconst a = 'subagent'; const b = `workflow ${goalName}`; /* lsp */ const mailboxView = 1").into_iter().map(|(_, i)| i).collect();
        assert!(
            ts.contains(&"goalName".into())
                && ts.contains(&"mailboxView".into())
                && !ts.contains(&"subagent".into())
        );
    }
}
