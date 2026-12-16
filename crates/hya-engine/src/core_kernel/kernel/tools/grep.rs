//! Pure-Rust `grep` tool with `.gitignore`/`.ignore`, scope, and permission checks.

use super::arguments::{
    MAX_CODING_OUTPUT_BYTES as MAX_OUT, args, cap, check_cancel, ensure, workdir_normalized,
};
use crate::core_kernel::output_cap::serialized_string_len;
use crate::tool::path::{display_path, resolve_file};
use crate::tool::permission_batch::BatchSnapshot;
use crate::tool::{
    Action, Mode, PermissionPlane, PermissionPolicy, ProjectScope, Resource, ToolCtx, ToolError,
};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const MAX_LINE: usize = 1024 * 1024;
const MAX_IGN: usize = 10_000;
const BIN_EXT: &str = "zip tar gz exe dll so class jar war 7z doc docx xls xlsx ppt pptx odt ods odp bin dat obj o a lib wasm pyc pyo png jpg jpeg gif webp pdf";
const DISP_NOTE: &str =
    " Some matching context was omitted because it exceeded the display budget.";

type PolicySource = Arc<dyn Fn() -> Arc<dyn BatchSnapshot> + Send + Sync>;
struct IgnRule {
    start: usize,
    matcher: Glob,
    dir_only: bool,
    negated: bool,
    path_pattern: bool,
    // Number of immediately preceding rules with the same literal folder
    // and base. Never skip across an intervening exception or another base.
    preceding: usize,
}
type Warn = (PathBuf, PathBuf, bool, String);
type Hit = (
    PathBuf,
    PathBuf,
    bool,
    Vec<usize>,
    Vec<(usize, String)>,
    bool,
    bool,
);
tokio::task_local! { static GREP_POLICY: PolicySource; }

pub async fn with_grep_policy<T>(
    source: impl Fn() -> Arc<dyn BatchSnapshot> + Send + Sync + 'static,
    execute: impl Future<Output = T>,
) -> T {
    GREP_POLICY.scope(Arc::new(source), execute).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    #[serde(rename = "ignoreCase")]
    ignore_case: Option<bool>,
    literal: Option<bool>,
    context: Option<i64>,
    limit: Option<usize>,
}

pub(super) async fn exec(ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
    check_cancel(ctx)?;
    if let Some(o) = input.as_object() {
        for f in ["path", "glob", "ignoreCase", "literal", "context", "limit"] {
            ensure!(
                !o.get(f).is_some_and(Value::is_null),
                "{f} must not be null"
            );
        }
    }
    let a: GrepArgs = args(input)?;
    let (rc, rl) = (a.context.unwrap_or(0), a.limit.unwrap_or(50));
    ensure!(rl > 0, "limit must be at least 1 (max 200)");
    ensure!(
        a.glob.as_deref().is_none_or(|g| g.len() <= 4096),
        "grep glob pattern exceeds 4096 bytes"
    );
    let context = usize::try_from(rc.max(0)).map_or(5, |v| v.min(5));
    let ctx_note = (!usize::try_from(rc).is_ok_and(|v| v == context))
        .then(|| format!("context clamped to {context}: requested {rc}, allowed 0–5"));
    let (limit, lim_note) = (
        rl.min(200),
        (rl > 200).then(|| format!("limit clamped to 200: requested {rl}, allowed 1–200")),
    );
    let clamp = [ctx_note.as_deref(), lim_note.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("; ");
    let lit = a.literal.unwrap_or(false);
    let expr = if lit {
        regex::escape(&a.pattern)
    } else {
        a.pattern.clone()
    };
    let matcher = RegexBuilder::new(&expr)
        .case_insensitive(a.ignore_case.unwrap_or(false))
        .build()
        .map_err(|e| ToolError::Input(if lit { e.to_string() } else { format!("{e}\nhya's grep uses Rust `regex` syntax: look-around and backreferences are not supported; escape metacharacters or set \"literal\": true.") }))?;
    let wd = workdir_normalized(&ctx.workdir);
    let root = a
        .path
        .as_deref()
        .map_or_else(|| wd.clone(), |p| resolve_file(&wd, p));
    let plane = ctx.permission.with_permission_workdir(wd.clone());
    let target = PermissionPolicy::resolve_subject_path(&root).unwrap_or_else(|| root.clone());
    let mut scope = ProjectScope::for_ctx(ctx).roots().to_vec();
    let ext = (!scope.iter().any(|b| target.starts_with(b))).then(|| {
        (
            target.parent().unwrap_or(Path::new("/")).to_path_buf(),
            scope.clone(),
        )
    });
    if let Some((dir, _)) = &ext {
        ctx.permission
            .assert(
                Action::ExternalDirectory,
                Resource::Path(display_path(&dir.join("*"))),
            )
            .await?;
    }
    check_cancel(ctx)?;
    let mt = target.clone();
    let meta = tokio::task::spawn_blocking(move || fs::metadata(&mt))
        .await
        .map_err(std::io::Error::other)??;
    check_cancel(ctx)?;
    let (sroot, explicit) = if meta.is_dir() {
        plane
            .assert(Action::Grep, Resource::Glob(a.pattern.clone()))
            .await?;
        if ext.is_some() {
            scope.push(target.clone());
        }
        (root.clone(), None)
    } else if meta.is_file() {
        plane
            .assert(
                Action::Grep,
                Resource::Path(root.to_string_lossy().into_owned()),
            )
            .await?;
        if let Some((d, _)) = &ext {
            scope.push(d.clone());
        }
        (
            root.parent()
                .map_or_else(|| PathBuf::from("/"), Path::to_path_buf),
            Some((root, target)),
        )
    } else {
        return Err(ToolError::Input(format!(
            "grep path is not a file or directory: {}",
            display_path(&root)
        )));
    };
    let ign_base = if sroot.starts_with(&wd) {
        wd.clone()
    } else {
        sroot.clone()
    };
    let mut perm = ScanPerm::new(GREP_POLICY.try_with(Arc::clone).ok(), &plane, &wd, ext).await;
    let req = Req {
        perm: perm.clone(),
        scope,
        sroot,
        explicit,
        ign_base,
        glob: a.glob,
        // A match with no positional assertions survives embedding a line
        // in a larger string. Anchors and word boundaries require line mode.
        block_search: lit
            || !expr.contains(['^', '$', '\\'])
            || regex_syntax::ParserBuilder::new()
                .case_insensitive(a.ignore_case.unwrap_or(false))
                .build()
                .parse(&expr)
                .is_ok_and(|hir| hir.properties().look_set().is_empty()),
        matcher,
        limit,
        context,
        cancel: ctx.cancel.clone(),
    };
    let mut res = tokio::task::spawn_blocking(move || run_search(req))
        .await
        .map_err(|e| ToolError::Other(format!("grep worker failed: {e}")))??;
    check_cancel(ctx)?;
    perm.refresh();
    res.hits.retain(|h| perm.allows(&h.0, &h.1, h.2));
    res.warnings.retain(|w| perm.allows(&w.0, &w.1, w.2));
    let total: usize = res.hits.iter().map(|h| h.3.len()).sum();
    let truncated = res.hits.iter().any(|h| h.6);
    let (mut warns, mut wb) = (vec![], 0);
    for w in ctx_note
        .into_iter()
        .chain(lim_note)
        .chain(res.warnings.into_iter().map(|w| w.3))
    {
        if warns.len() >= 16 || wb >= 4096 {
            break;
        }
        let s = &w[..w.floor_char_boundary((4096 - wb).min(w.len()))];
        wb += s.len();
        warns.push(s.to_owned());
    }
    let sfx = if clamp.is_empty() {
        String::new()
    } else {
        format!(" ({clamp})")
    };
    let sum_fn = |m, f| {
        format!(
            "{m} {} in {f} {}.{}",
            if m == 1 { "match" } else { "matches" },
            if f == 1 { "file" } else { "files" },
            if truncated {
                format!(" (truncated at {limit})")
            } else {
                String::new()
            }
        )
    };
    let (mut parts, mut ob, mut db, mut rn, mut groups, mut fn_, mut rm, mut dt) =
        (vec![], 0, 0, 0, vec![], 0, vec![], false);
    for (hp, _, _, hm, hrows, hom, _) in res.hits {
        if hm.is_empty() {
            continue;
        }
        if groups.len() >= 100 || rn >= 2000 {
            dt = true;
            break;
        }
        if hom {
            dt = true;
            continue;
        }
        let disp = hp
            .strip_prefix(&wd)
            .map_or_else(|_| display_path(&hp), display_path);
        let mut body = String::new();
        for (i, (ln, txt)) in hrows.iter().enumerate() {
            if i > 0 {
                body.push_str(if hrows[i - 1].0 + 1 == *ln {
                    "\n"
                } else {
                    "\n--\n"
                });
            }
            let _ = write!(
                body,
                "{ln}{}{txt}",
                if hm.binary_search(ln).is_ok() {
                    ':'
                } else {
                    '-'
                }
            );
        }
        let gt = format!("{disp}:\n{body}\n---");
        let (gser, sep) = (
            serialized_string_len(&gt) - 2,
            usize::from(!parts.is_empty()) * 2,
        );
        let chk = format!("{}{DISP_NOTE}{sfx}", sum_fn(total, fn_ + 1));
        if 2 + ob + sep + gser + 2 + (serialized_string_len(&chk) - 2) > MAX_OUT {
            dt = true;
            continue;
        }
        let bud = 2000 - rn;
        dt |= hrows.len() > bud;
        let (mut rows, mut radd) = (vec![], vec![]);
        for (l, t) in hrows.iter().take(bud) {
            let m = hm.binary_search(l).is_ok();
            rows.push(json!({"line": l, "text": t, "isMatch": m}));
            if m {
                radd.push(json!({"file": disp, "line": l, "text": t}));
            }
        }
        let n_rows = rows.len();
        let group = json!({"path": disp, "rows": rows});
        let gbytes = serde_json::to_vec(&group).map_err(ToolError::Json)?.len();
        if db + gbytes > MAX_OUT {
            dt = true;
            continue;
        }
        rm.extend(radd);
        (db, rn, ob, fn_) = (db + gbytes, rn + n_rows, ob + sep + gser, fn_ + 1);
        groups.push(group);
        parts.push(gt);
    }
    let out = if total == 0 {
        format!("No matches found for {}.{sfx}", a.pattern)
    } else {
        let sum = format!(
            "{}{}{sfx}",
            sum_fn(total, fn_),
            if dt { DISP_NOTE } else { "" }
        );
        if parts.is_empty() {
            sum
        } else {
            parts.push(sum);
            parts.join("\n")
        }
    };
    let mut meta = json!({"matches": total, "files": fn_, "truncated": truncated || dt, "display": {"groups": groups}});
    if dt {
        meta["displayTruncated"] = json!(true);
    }
    if !warns.is_empty() {
        meta["warnings"] = json!(warns);
    }
    cap(json!({"title": a.pattern, "output": out, "metadata": meta, "matches": rm, "total": total}))
}

#[derive(Clone)]
enum ScanPerm {
    Compiled(
        PolicySource,
        Arc<dyn BatchSnapshot>,
        u64,
        PathBuf,
        Option<PathBuf>,
        Option<(PathBuf, Vec<PathBuf>)>,
    ),
    Direct(Arc<dyn Fn(&Resource) -> Mode + Send + Sync>),
}
impl ScanPerm {
    async fn new(
        src: Option<PolicySource>,
        plane: &PermissionPlane,
        wd: &Path,
        ext: Option<(PathBuf, Vec<PathBuf>)>,
    ) -> Self {
        if let Some(src) = src {
            let s = src();
            return Self::Compiled(
                src,
                s.clone(),
                s.generation(),
                wd.into(),
                PermissionPolicy::resolve_subject_path(wd),
                ext,
            );
        }
        Self::Direct(Arc::new(plane.grep_resource_check()))
    }
    fn refresh(&mut self) {
        if let Self::Compiled(src, snap, ..) = self {
            *snap = src();
        }
    }
    fn allows(&self, path: &Path, canon: &Path, explicit: bool) -> bool {
        let (mode, once) = match self {
            Self::Compiled(_, s, gen0, wd, cwd, ext) => {
                if let Some((adir, roots)) = ext
                    && !roots.iter().any(|r| canon.starts_with(r))
                {
                    let dir = canon.parent().unwrap_or(Path::new("/"));
                    if s.external_directory_mode(adir) == Mode::Deny
                        || (dir != adir && s.external_directory_mode(dir) == Mode::Deny)
                    {
                        return false;
                    }
                }
                (
                    s.grep_path_mode(path, Some(canon), wd, cwd.as_deref()),
                    explicit && s.generation() == *gen0,
                )
            }
            Self::Direct(f) => {
                let m = f(&Resource::Path(path.to_string_lossy().into_owned()));
                let cm = if path == canon {
                    m
                } else {
                    f(&Resource::Path(canon.to_string_lossy().into_owned()))
                };
                if m == Mode::Deny || cm == Mode::Deny {
                    return false;
                }
                (m, explicit)
            }
        };
        mode == Mode::Allow || (once && mode == Mode::Ask)
    }
    fn denies_subtree(&self, dir: &Path) -> bool {
        match self {
            Self::Compiled(_, s, _, wd, ..) => s.denies_grep_subtree(dir, wd),
            Self::Direct(_) => false,
        }
    }
}

struct Req {
    perm: ScanPerm,
    scope: Vec<PathBuf>,
    sroot: PathBuf,
    explicit: Option<(PathBuf, PathBuf)>,
    ign_base: PathBuf,
    glob: Option<String>,
    matcher: Regex,
    block_search: bool,
    limit: usize,
    context: usize,
    cancel: CancellationToken,
}
#[derive(Default)]
struct Res {
    hits: Vec<Hit>,
    total: usize,
    truncated: bool,
    warnings: Vec<Warn>,
}

fn norm_rel(p: &Path, base: &Path) -> String {
    p.strip_prefix(base)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

// Keep common ignore patterns as strings. Reserve the regex translation
// for escapes, character classes, and combinations of wildcards.
enum Glob {
    Exact(Box<str>),
    Star {
        pattern: Box<str>,
        at: usize,
        recursive: bool,
    },
    Tree {
        pattern: Box<str>,
        at: usize,
    },
    Regex(Regex),
}

impl Glob {
    fn compile(pat: &str) -> Option<Self> {
        if !pat.contains(['?', '[', '\\']) {
            if let Some((root, name)) = pat.split_once("**/")
                && !root.contains('*')
                && !name.contains('/')
                && name.matches('*').count() <= 1
            {
                return Some(Self::Tree {
                    pattern: pat.into(),
                    at: root.len(),
                });
            }
            let Some((prefix, rest)) = pat.split_once('*') else {
                return Some(Self::Exact(pat.into()));
            };
            let recursive = rest.starts_with('*') && !rest.starts_with("*/");
            if !rest[usize::from(recursive)..].contains('*') {
                return Some(Self::Star {
                    pattern: pat.into(),
                    at: prefix.len(),
                    recursive,
                });
            }
        }
        glob_to_regex(pat).map(Self::Regex)
    }

    // A slash in the fixed prefix guarantees that this rule is relative
    // to the ignore file, even if it is a negation or directory-only rule.
    fn folder(&self) -> Option<&str> {
        let fixed = match self {
            Self::Exact(p) => p,
            Self::Star { pattern, at, .. } | Self::Tree { pattern, at } => &pattern[..*at],
            Self::Regex(_) => return None,
        };
        Some(&fixed[..=fixed.find('/')?])
    }

    fn is_match(&self, text: &str) -> bool {
        match self {
            Self::Exact(pat) => text == pat.as_ref(),
            // In the original expression * is [^/]* and ** is .*, so line
            // breaks in filenames are allowed only by the former.
            Self::Star {
                pattern,
                at,
                recursive,
            } => text
                .strip_prefix(&pattern[..*at])
                .and_then(|rest| rest.strip_suffix(&pattern[*at + 1 + usize::from(*recursive)..]))
                .is_some_and(|middle| !middle.contains(if *recursive { '\n' } else { '/' })),
            Self::Tree { pattern, at } => text.strip_prefix(&pattern[..*at]).is_some_and(|rest| {
                let (dirs, file) = rest.rsplit_once('/').unwrap_or(("", rest));
                let name = &pattern[*at + 3..];
                !dirs.contains('\n')
                    && match name.split_once('*') {
                        Some((prefix, suffix)) => file
                            .strip_prefix(prefix)
                            .is_some_and(|s| s.ends_with(suffix)),
                        None => file == name,
                    }
            }),
            Self::Regex(re) => re.is_match(text),
        }
    }
}

fn glob_to_regex(pat: &str) -> Option<Regex> {
    let (mut cs, mut out) = (pat.chars().peekable(), String::from("^(?:"));
    while let Some(c) = cs.next() {
        match c {
            '*' if cs.peek() == Some(&'*') => {
                cs.next();
                out.push_str(if cs.next_if_eq(&'/').is_some() {
                    "(?:.*/)?"
                } else {
                    ".*"
                });
            }
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str("[^/]"),
            '\\' => {
                if let Some(x) = cs.next() {
                    out.push_str(&regex::escape(&x.to_string()));
                } else {
                    out.push_str(r"\\");
                }
            }
            '[' => {
                let (mut tmp, mut inner, mut closed) = (cs.clone(), String::new(), false);
                while let Some(x) = tmp.next() {
                    if x == ']' && !inner.is_empty() {
                        cs = tmp;
                        let (neg, body) = inner
                            .strip_prefix(['!', '^'])
                            .map_or(("", inner.as_str()), |r| ("^/", r));
                        let _ = write!(out, "[{neg}");
                        for ch in body.chars() {
                            if matches!(ch, '\\' | '[' | ']') {
                                out.push('\\');
                            }
                            out.push(ch);
                        }
                        out.push(']');
                        closed = true;
                        break;
                    }
                    inner.push(x);
                }
                if !closed {
                    out.push_str(r"\[");
                }
            }
            _ => out.push_str(&regex::escape(&c.to_string())),
        }
    }
    Regex::new(&format!("{out})$")).ok()
}

fn load_ign(
    dir: &Path,
    req: &Req,
    rules: &mut Vec<IgnRule>,
    res: &mut Res,
) -> Result<(), ToolError> {
    let rel = norm_rel(dir, &req.ign_base);
    let start = rel.len() + usize::from(!rel.is_empty());
    for name in [".gitignore", ".ignore"] {
        if req.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let p = dir.join(name);
        if !fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let Some(canon) = fs::canonicalize(dir)
            .ok()
            .map(|c| c.join(name))
            .filter(|c| req.scope.iter().any(|r| c.starts_with(r)))
        else {
            continue;
        };
        if !req.perm.allows(&p, &canon, false) {
            continue;
        }
        let Some(f) = open_regular(&canon) else {
            continue;
        };
        let mut raw = Vec::new();
        if f.take(MAX_LINE as u64 + 1).read_to_end(&mut raw).is_err() {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&raw) else {
            continue;
        };
        let msg = || format!("Skipping oversized ignore file {}", display_path(&p));
        if raw.len() > MAX_LINE {
            res.warnings.push((p.clone(), canon, false, msg()));
            continue;
        }
        // Oversized ignore files are ignored atomically. Roll back their
        // entries without allocating a second copy of the rule list.
        let saved = rules.len();
        for (idx, line) in text.lines().enumerate() {
            if line.len() > 4096 || idx >= MAX_IGN {
                res.warnings.push((p.clone(), canon.clone(), false, msg()));
                rules.truncate(saved);
                break;
            }
            let l = line.trim_end_matches([' ', '\t']);
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            let (neg, rest) = l.strip_prefix('!').map_or((false, l), |r| (true, r));
            let pat = rest.trim_matches('/');
            if !pat.is_empty()
                && let Some(re) = Glob::compile(pat)
            {
                let preceding = re
                    .folder()
                    .and_then(|folder| {
                        rules
                            .last()
                            .filter(|r| r.start == start && r.matcher.folder() == Some(folder))
                    })
                    .map_or(0, |r| r.preceding + 1);
                rules.push(IgnRule {
                    start,
                    matcher: re,
                    dir_only: rest.ends_with('/'),
                    negated: neg,
                    path_pattern: rest.starts_with('/') || pat.contains('/'),
                    preceding,
                });
            }
        }
        if rules.len() > MAX_IGN {
            rules.truncate(saved);
        }
    }
    Ok(())
}

fn is_ignored(rules: &[IgnRule], path: &Path, is_dir: bool, base: &Path) -> bool {
    if rules.is_empty() {
        return false;
    }
    let rel = norm_rel(path, base);
    let mut remaining = rules;
    while let Some((rule, prev)) = remaining.split_last() {
        remaining = prev;
        let Some(sub) = rel.get(rule.start..) else {
            continue;
        };
        let re = &rule.matcher;
        if rule.preceding > 0 && re.folder().is_some_and(|prefix| !sub.starts_with(prefix)) {
            remaining = &prev[..prev.len() - rule.preceding];
            continue;
        }
        let hit = if rule.dir_only {
            let d = if is_dir {
                sub
            } else {
                let Some((p, _)) = sub.rsplit_once('/') else {
                    continue;
                };
                p
            };
            if rule.path_pattern {
                re.is_match(d) || d.match_indices('/').any(|(e, _)| re.is_match(&d[..e]))
            } else {
                d.split('/').any(|n| re.is_match(n))
            }
        } else {
            re.is_match(if rule.path_pattern {
                sub
            } else {
                sub.rsplit('/').next().unwrap_or(sub)
            })
        };
        if hit {
            return !rule.negated;
        }
    }
    false
}

fn run_search(mut req: Req) -> Result<Res, ToolError> {
    if req.cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    req.perm.refresh();
    let mut res = Res::default();
    if req.explicit.is_none() && req.perm.denies_subtree(&req.sroot) {
        return Ok(res);
    }
    let glob = req.glob.as_deref().and_then(|g| {
        let norm = g.replace('\\', "/");
        let (excl, rest) = norm
            .strip_prefix('!')
            .map_or((false, norm.as_str()), |r| (true, r));
        let d = rest.trim_end_matches('/');
        let pat = if !d.is_empty() && !d.contains(['*', '?', '[']) && req.sroot.join(d).is_dir() {
            format!("{d}/**")
        } else {
            rest.into()
        };
        Glob::compile(&pat).map(|re| (re, excl, !pat.contains('/')))
    });
    let allows_glob = |p: &Path| {
        glob.as_ref().is_none_or(|(re, excl, bn)| {
            let rel = norm_rel(p, &req.sroot);
            re.is_match(if *bn {
                rel.rsplit('/').next().unwrap_or(&rel)
            } else {
                &rel
            }) != *excl
        })
    };
    let mut rules = vec![];
    if let Ok(rel) = req.sroot.strip_prefix(&req.ign_base)
        && !rel.as_os_str().is_empty()
    {
        let mut cur = req.ign_base.clone();
        load_ign(&cur, &req, &mut rules, &mut res)?;
        let cs: Vec<_> = rel.components().collect();
        for c in &cs[..cs.len().saturating_sub(1)] {
            cur.push(c.as_os_str());
            load_ign(&cur, &req, &mut rules, &mut res)?;
        }
    }
    if let Some((path, canon)) = req.explicit.clone() {
        load_ign(&req.sroot, &req, &mut rules, &mut res)?;
        if !is_ignored(&rules, &path, false, &req.ign_base) && allows_glob(&path) {
            scan_file(&path, &canon, true, &req, &mut res)?;
        }
    } else {
        walk_dir(&req.sroot, &req, &mut rules, &allows_glob, &mut res)?;
    }
    Ok(res)
}

fn walk_dir(
    dir: &Path,
    req: &Req,
    rules: &mut Vec<IgnRule>,
    allows_glob: &impl Fn(&Path) -> bool,
    res: &mut Res,
) -> Result<(), ToolError> {
    if req.cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    if res.truncated {
        return Ok(());
    }
    let Ok(canon) = fs::canonicalize(dir) else {
        return Ok(());
    };
    if !req.scope.iter().any(|r| canon.starts_with(r)) {
        return Ok(());
    }
    let saved = rules.len();
    load_ign(dir, req, rules, res)?;
    if let Ok(rd) = fs::read_dir(&canon) {
        // DirEntry::file_name allocates. Materialize each name once rather
        // than twice per comparison, and release the directory stream early.
        let mut es: Vec<_> = rd
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                if name.as_encoded_bytes().starts_with(b".") {
                    return None;
                }
                Some((name, entry.file_type().ok()?))
            })
            .collect();
        es.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (name, ft) in es {
            if req.cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            if res.truncated {
                break;
            }
            let (p, c) = (dir.join(&name), canon.join(name));
            if ft.is_dir()
                && !req.perm.denies_subtree(&p)
                && !is_ignored(rules, &p, true, &req.ign_base)
            {
                walk_dir(&p, req, rules, allows_glob, res)?;
            } else if ft.is_file()
                && !is_ignored(rules, &p, false, &req.ign_base)
                && allows_glob(&p)
            {
                scan_file(&p, &c, false, req, res)?;
            }
        }
    }
    rules.truncate(saved);
    Ok(())
}

/// Read a single logical line, counting CRLF as one separator even across
/// buffers. Keep only enough bytes to detect a line over the size limit.
fn read_logical_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> std::io::Result<usize> {
    line.clear();
    let mut consumed = 0;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(consumed);
        }
        let end = memchr::memchr2(b'\r', b'\n', buf).unwrap_or(buf.len());
        let separator = buf.get(end).copied();
        line.extend_from_slice(&buf[..end.min(MAX_LINE + 1 - line.len())]);
        let count = end + usize::from(separator.is_some());
        reader.consume(count);
        consumed += count;
        if let Some(sep) = separator {
            if sep == b'\r' && reader.fill_buf()?.first() == Some(&b'\n') {
                reader.consume(1);
                consumed += 1;
            }
            return Ok(consumed);
        }
    }
}

fn scan_file(
    path: &Path,
    canon: &Path,
    explicit: bool,
    req: &Req,
    res: &mut Res,
) -> Result<(), ToolError> {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| BIN_EXT.split(' ').any(|k| e.eq_ignore_ascii_case(k)))
        || !req.perm.allows(path, canon, explicit)
    {
        return Ok(());
    }
    let Some(f) = open_regular(canon) else {
        return Ok(());
    };
    let mut rdr = BufReader::with_capacity(64 * 1024, f);
    let Ok(s) = rdr.fill_buf() else { return Ok(()) };
    let s = &s[..s.len().min(4096)];
    if !s.is_empty()
        && (s.contains(&0)
            || s.iter().filter(|&&b| b < 9 || (b > 13 && b < 32)).count() * 10 > s.len() * 3)
    {
        return Ok(());
    }
    let (mut matches, mut rows, mut before) = (vec![], vec![], VecDeque::new());
    let (mut ln, mut rb, rem) = (0usize, 0usize, req.limit - res.total);
    let (mut extra, mut omitted, mut warned, mut raw) = (false, false, false, vec![]);
    let mut checked = 0usize;
    let mut push = |l: usize, t: Option<String>| {
        if !omitted {
            if let Some(s) = t
                && rb + s.len() <= MAX_OUT
            {
                rb += s.len();
                rows.push((l, s));
            } else {
                omitted = true;
            }
        }
    };
    loop {
        if req.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        // Probe each buffered block once. Only skip complete short lines
        // outside the preceding match's context, leaving enough trailing
        // lines for a match in the next block. A bare CR changes logical
        // numbering and invalid UTF-8 needs the lossy line decoder.
        if checked == 0
            && (extra || req.block_search)
            && matches.last().is_none_or(|&m| m + req.context <= ln)
        {
            let buf = rdr.buffer();
            checked = buf.len();
            if let Some(end) = memchr::memrchr(b'\n', buf)
                && (extra
                    || std::str::from_utf8(&buf[..=end])
                        .is_ok_and(|text| !req.matcher.is_match(text)))
                && let Some(last) = memchr::memchr_iter(b'\n', &buf[..=end])
                    .rev()
                    .nth(req.context)
                && memchr::memchr_iter(b'\r', &buf[..last]).all(|i| buf[i + 1] == b'\n')
            {
                let lines = memchr::memchr_iter(b'\n', &buf[..=last]).count();
                ln += lines;
                rdr.consume(last + 1);
                checked -= last + 1;
            }
        }
        let Ok(consumed) = read_logical_line(&mut rdr, &mut raw) else {
            break;
        };
        if consumed == 0 {
            break;
        }
        checked = checked.saturating_sub(consumed);
        ln += 1;
        if raw.len() > MAX_LINE {
            if !warned {
                warned = true;
                res.warnings.push((
                    path.into(),
                    canon.into(),
                    explicit,
                    format!(
                        "Skipping oversized logical line in {} (limit {MAX_LINE} bytes)",
                        display_path(path)
                    ),
                ));
            }
        } else if !extra && req.matcher.is_match(&String::from_utf8_lossy(&raw)) {
            if matches.len() < rem {
                matches.push(ln);
                for (bl, bt) in before.drain(..) {
                    if bl + req.context >= ln {
                        push(bl, bt);
                    }
                }
            } else {
                extra = true;
            }
        }
        let owned = || (raw.len() <= MAX_OUT).then(|| String::from_utf8_lossy(&raw).into_owned());
        if matches.last().is_some_and(|&m| ln <= m + req.context) {
            push(ln, owned());
        } else if !extra && req.context > 0 {
            if before.len() == req.context {
                before.pop_front();
            }
            before.push_back((ln, owned()));
        }
    }
    res.total += matches.len();
    res.truncated |= extra;
    if !matches.is_empty() || extra {
        res.hits.push((
            path.into(),
            canon.into(),
            explicit,
            matches,
            rows,
            omitted,
            extra,
        ));
    }
    Ok(())
}

fn open_regular(path: &Path) -> Option<File> {
    #[cfg(unix)]
    let f = {
        use std::os::unix::fs::OpenOptionsExt as _;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?
    };
    #[cfg(not(unix))]
    let f = fs::symlink_metadata(path)
        .ok()?
        .is_file()
        .then(|| File::open(path).ok())
        .flatten()?;
    f.metadata().ok()?.is_file().then_some(f)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::tool::{PermissionPlane, PermissionPolicy};

    #[tokio::test]
    async fn grep_respects_gitignore_glob_context_binary_skip_and_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(".gitignore"), "ignored.rs\n").unwrap();
        fs::write(root.join("a.rs"), "line1\nneedle here\nline3\nneedle two\n").unwrap();
        fs::write(root.join("ignored.rs"), "needle ignored\n").unwrap();
        fs::write(root.join("bin.dat"), b"\0needle\0").unwrap();
        fs::write(root.join("other.txt"), "needle txt\n").unwrap();
        let plane = PermissionPlane::new(PermissionPolicy::default()).0;
        let ctx = ToolCtx::new(root.to_path_buf(), plane, CancellationToken::new());
        let out = exec(
            &ctx,
            json!({"pattern": "needle", "glob": "*.rs", "context": 1, "limit": 1}),
        )
        .await
        .unwrap();
        assert_eq!(out["metadata"]["matches"], 1);
        assert_eq!(out["metadata"]["truncated"], true);
        let text = out["output"].as_str().unwrap();
        assert!(
            text.contains("1-line1\n2:needle here\n3-line3")
                && !text.contains("ignored.rs")
                && !text.contains("other.txt")
        );
        assert_eq!(
            exec(
                &ctx,
                json!({"pattern": "NEEDLE", "literal": true, "ignoreCase": true})
            )
            .await
            .unwrap()["metadata"]["matches"],
            3
        );
        assert!(
            exec(&ctx, json!({"pattern": "(?=lookahead)"}))
                .await
                .unwrap_err()
                .to_string()
                .contains("look-around")
        );
    }

    #[test]
    fn compact_globs_match_the_regex_translation() {
        for pat in [
            "",
            "*",
            "*.rs",
            "a*b",
            "abc*abc",
            "dir/*/x",
            "dir*/x",
            "源*",
            "a+b",
            "foo.bar",
            "a?b",
            "[ab]*",
            "**/*.rs",
            "a**b",
            "**",
            "**/",
            "dir/**",
            "dir/**/x",
            "a**/b",
            "dir/**/*.rs",
            "**/*",
            "***/foo",
            "a**/b/c",
            r"\*",
            r"\[",
            "a[*]",
        ] {
            let glob = Glob::compile(pat).unwrap();
            let reference = glob_to_regex(pat).unwrap();
            for text in [
                "",
                "/",
                "a",
                "ab",
                "a/b",
                "a\nb",
                "abc",
                "abcabc",
                "dir//x",
                "dir/a/x",
                "dir/a/b/x",
                "dir/a.rs",
                "dir/\n/b.rs",
                "dir/a/\n.rs",
                "dir/a/b.rs",
                "dir/\n/x",
                "dir/a/b/c",
                "a/b/c",
                ".rs",
                "a.rs",
                "源文",
                "a+b",
                "foo.bar",
                "*",
                "[",
                "a*",
                "a.rs\n",
            ] {
                assert_eq!(
                    glob.is_match(text),
                    reference.is_match(text),
                    "{pat:?} / {text:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn ignore_runs_preserve_negation_order_and_nested_bases() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let plane = PermissionPlane::new(PermissionPolicy::default()).0;
        let ctx = ToolCtx::new(root.to_path_buf(), plane, CancellationToken::new());
        for sub in ["build", "src", "src/build", "src/build/cache"] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        for name in [
            "build/a.rs",
            "build/b.rs",
            "src/build/a.rs",
            "src/build/b.rs",
            "src/build/cache/x.rs",
            "src/c.rs",
            "src/d.rs",
        ] {
            fs::write(root.join(name), "target\n").unwrap();
        }
        fs::write(
            root.join(".gitignore"),
            "*.rs\n!src/**\nsrc/c.rs\nbuild/*.rs\n!build/a.rs\n",
        )
        .unwrap();
        fs::write(
            root.join("src/.gitignore"),
            "build/a.rs\nbuild/cache/\n!c.rs\nbuild/*.tmp\nbuild/**/z.rs\n",
        )
        .unwrap();
        fs::write(root.join("src/.ignore"), "build/*.bin\nbuild/tmp/\nd.rs\n").unwrap();
        let out = exec(&ctx, json!({"pattern":"target"})).await.unwrap();
        assert_eq!(out["total"], 3);
        let text = out["output"].as_str().unwrap();
        for path in ["build/a.rs", "src/build/b.rs", "src/c.rs"] {
            assert!(text.contains(path), "{text}");
        }
        assert!(!text.contains("src/build/a.rs"));
    }

    #[tokio::test]
    async fn bare_cr_matches_and_context_use_the_same_logical_lines() {
        let dir = tempfile::tempdir().unwrap();
        let plane = PermissionPlane::new(PermissionPolicy::default()).0;
        let ctx = ToolCtx::new(dir.path().to_path_buf(), plane, CancellationToken::new());
        let log = dir.path().join("log");
        fs::write(
            &log,
            "10%\r100%\nneedle here\nunrelated\r\nneedle two\rneedle last",
        )
        .unwrap();
        for pattern in ["needle", "^needle"] {
            let out = exec(&ctx, json!({"pattern":pattern,"path":"log","context":1}))
                .await
                .unwrap();
            assert_eq!(out["total"], 3);
            assert_eq!(
                out["matches"],
                json!([
                    {"file":"log","line":3,"text":"needle here"},
                    {"file":"log","line":5,"text":"needle two"},
                    {"file":"log","line":6,"text":"needle last"},
                ])
            );
            assert!(
                out["output"]
                    .as_str()
                    .unwrap()
                    .contains("2-100%\n3:needle here\n4-unrelated\n5:needle two\n6:needle last")
            );
        }

        // CRLF across the buffer boundary and an oversized progress update.
        let mut bytes = vec![b'x'; 65535];
        bytes.extend_from_slice(b"\r\n");
        bytes.extend_from_slice(&vec![b'y'; MAX_LINE + 1]);
        bytes.extend_from_slice(b"\rneedle");
        fs::write(&log, bytes).unwrap();
        let out = exec(&ctx, json!({"pattern":"needle","path":"log"}))
            .await
            .unwrap();
        assert_eq!(
            out["matches"],
            json!([{"file":"log","line":3,"text":"needle"}])
        );
        assert!(out.to_string().contains("oversized logical line"));
    }

    #[tokio::test]
    async fn block_scan_preserves_boundaries_line_numbers_and_late_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let plane = PermissionPlane::new(PermissionPolicy::default()).0;
        let ctx = ToolCtx::new(root.to_path_buf(), plane, CancellationToken::new());
        let mut data = b"skip\r\n".repeat(10_000);
        data.resize(65533, b'a');
        data.extend_from_slice(b"needle\nno\xffmatch\nneedle\nneedle\n");
        data.extend_from_slice(&b"x\n".repeat(100_000));
        data.extend_from_slice(&vec![b'x'; MAX_LINE + 10]);
        fs::write(root.join("log"), data).unwrap();
        for (limit, context) in [(1, 0), (2, 2), (10, 5)] {
            let query =
                |pattern| json!({"pattern":pattern,"path":"log","limit":limit,"context":context});
            let out = exec(&ctx, query("needle")).await.unwrap();
            let mut reference = exec(&ctx, query("^.*needle")).await.unwrap();
            reference["title"] = json!("needle");
            assert_eq!(out, reference);
            assert!(out.to_string().contains("oversized logical line"));
        }
    }
}
