use serde_norway::Value as Y;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub(crate) use crate::tool::{
    MAX_SKILL_DESCRIPTION_CHARS, ParsedSkill, SkillCatalogEntry, SkillCatalogOrigin,
    SkillDiagnostic, SkillDiagnosticKind as DK, SkillDiscovery, SkillParseError as PE,
    skill_name_problem,
};

pub fn discover(w: Option<&Path>, rs: &[PathBuf]) -> SkillDiscovery {
    let ps = w.map(|d| hya_runtime_catalog::catalog_scope::inert_catalog_dirs(Some(d), rs));
    let ps = ps.as_deref().unwrap_or(&[]);
    discover_skill_dirs(&skill_dirs(ps), ps)
}
pub fn skill_dirs_for(w: &Path, rs: &[PathBuf]) -> Vec<PathBuf> {
    skill_dirs(&hya_runtime_catalog::catalog_scope::inert_catalog_dirs(
        Some(w),
        rs,
    ))
}
pub fn discover_skills_from_dirs_with_diagnostics(dirs: &[PathBuf]) -> SkillDiscovery {
    discover_skill_dirs(dirs, &[])
}
pub fn parse_skill(content: &str) -> Option<ParsedSkill> {
    parse_skill_checked(content).ok()
}
pub fn skill_dirs(pdirs: &[&Path]) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    let mut dirs: Vec<_> = pdirs
        .iter()
        .map(|d| d.join(".hya/skills"))
        .chain(crate::version::paths::config_dir().map(|d| d.join("skills")))
        .chain(home.as_ref().map(|h| h.join(".claude/skills")))
        .chain(pdirs.iter().map(|d| d.join(".agents/skills")))
        .chain(
            home.iter()
                .flat_map(|h| [h.join(".codex/skills"), h.join(".agents/skills")]),
        )
        .collect();
    let mut seen = HashSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    dirs
}
fn unquote(s: &str) -> &str {
    ['"', '\'']
        .into_iter()
        .find_map(|q| {
            s.strip_prefix(q)?
                .strip_suffix(q)
                .filter(|i| !i.contains(q))
        })
        .unwrap_or(s)
}
fn lenient_scalar(lines: &[&str]) -> Option<String> {
    let v = lines
        .first()?
        .trim_end_matches('\r')
        .split_once(':')?
        .1
        .trim();
    let lit = matches!(v, "|" | "|-" | "|+");
    let blk = lit || matches!(v, ">" | ">-" | ">+");
    let rest = lines[1..]
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty());
    let ps: Vec<_> = (!blk && !v.is_empty())
        .then_some(v)
        .into_iter()
        .chain(rest)
        .collect();
    let joined = (!ps.is_empty()).then(|| ps.join(if lit { "\n" } else { " " }))?;
    let out = if ps.len() == 1 && !blk {
        unquote(&joined).to_owned()
    } else {
        joined
    };
    (!out.is_empty()).then_some(out)
}
fn split_front(content: &str) -> Result<(&str, &str), PE> {
    let s = content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .trim_start_matches(['\r', '\n']);
    let (first, rest) = s.split_once('\n').unwrap_or((s, ""));
    if first.trim_end_matches([' ', '\t', '\r']) != "---" {
        return Err(PE::NoFrontmatter);
    }
    let mut off = 0;
    while off < rest.len() {
        let end = rest[off..].find('\n').map_or(rest.len(), |r| off + r);
        if rest[off..end].trim_end_matches([' ', '\t', '\r']) == "---" {
            return Ok((&rest[..off], &rest[end + usize::from(end < rest.len())..]));
        }
        if end == rest.len() {
            break;
        }
        off = end + 1;
    }
    Err(PE::UnclosedFrontmatter)
}
fn split_tools(raw: &str) -> Vec<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Vec::new();
    }
    let (mut d, mut commas) = (0usize, false);
    for ch in raw.chars() {
        if ch == '(' {
            d += 1;
        } else if ch == ')' {
            d = d.saturating_sub(1);
        } else if ch == ',' && d == 0 {
            commas = true;
            break;
        }
    }
    let (mut out, mut cur, mut d) = (Vec::new(), String::new(), 0usize);
    for ch in raw.chars() {
        if d == 0 && ((commas && ch == ',') || (!commas && ch.is_whitespace())) {
            if !cur.trim().is_empty() {
                out.push(cur.trim().to_owned());
            }
            cur.clear();
        } else {
            if ch == '(' {
                d += 1;
            } else if ch == ')' {
                d = d.saturating_sub(1);
            }
            cur.push(ch);
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_owned());
    }
    out
}
pub(crate) fn parse_skill_checked(content: &str) -> Result<ParsedSkill, PE> {
    let (front, body) = split_front(content)?;
    let map = if front.trim().is_empty() {
        HashMap::new()
    } else {
        parse_front_map(front)?
    };
    let as_bool = |k: &str| {
        matches!(map.get(k), Some(Y::Bool(true)))
            || matches!(map.get(k), Some(Y::String(s)) if s.trim().eq_ignore_ascii_case("true"))
    };
    if as_bool("disable") {
        return Err(PE::Disabled);
    }
    let req = |k: &str, miss: PE| match map.get(k) {
        Some(Y::String(s)) => Ok(s.clone()),
        None | Some(Y::Null) => Err(miss),
        _ => Err(PE::Yaml(format!("invalid `{k}`"))),
    };
    let allowed_tools = match map.get("allowed-tools") {
        Some(Y::Sequence(xs)) => xs
            .iter()
            .filter_map(|x| match x {
                Y::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
                _ => None,
            })
            .collect(),
        Some(Y::String(s)) => split_tools(s),
        _ => Vec::new(),
    };
    let model = match map.get("model") {
        Some(Y::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        _ => None,
    };
    Ok(ParsedSkill {
        name: req("name", PE::MissingName)?,
        description: req("description", PE::MissingDescription)?,
        content: body.to_string(),
        allowed_tools,
        model,
        disable_model_invocation: as_bool("disable-model-invocation"),
    })
}
fn parse_front_map(front: &str) -> Result<HashMap<String, Y>, PE> {
    let strict = serde_norway::from_str::<Y>(front)
        .map_err(|e| PE::Yaml(e.to_string()))
        .and_then(|v| match v {
            Y::Null => Ok(HashMap::new()),
            Y::Mapping(m) => {
                let mut out = HashMap::new();
                for (k, v) in m {
                    if let Y::String(k) = k {
                        if matches!(k.as_str(), "name" | "description")
                            && !matches!(v, Y::String(_) | Y::Null)
                        {
                            return Err(PE::Yaml(format!("invalid `{k}`")));
                        }
                        out.insert(k, v);
                    }
                }
                Ok(out)
            }
            _ => Err(PE::Yaml("frontmatter must be a mapping".into())),
        });
    let Err(err) = strict else { return strict };
    let mut ents: Vec<(&str, Vec<&str>)> = Vec::new();
    for line in front.lines() {
        let t = line.trim_end_matches('\r');
        let key = (!t.is_empty() && !t.starts_with([' ', '\t', '#']))
            .then(|| t.split_once(':'))
            .flatten()
            .filter(|(k, r)| {
                !k.is_empty()
                    && k.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    && (r.is_empty() || r.starts_with([' ', '\t']))
            })
            .map(|(k, _)| k);
        if let Some(k) = key {
            ents.push((k, vec![line]));
        } else if let Some((_, ls)) = ents.last_mut() {
            ls.push(line);
        }
    }
    if ents.is_empty() {
        return Err(err);
    }
    let mut out = HashMap::new();
    for (k, ls) in ents {
        if !matches!(
            k,
            "name"
                | "description"
                | "allowed-tools"
                | "model"
                | "disable"
                | "disable-model-invocation"
        ) {
            continue;
        }
        if let Ok(Y::Mapping(m)) = serde_norway::from_str::<Y>(&ls.join("\n"))
            && let Some((_, v)) = m.into_iter().next()
            && (!matches!(k, "name" | "description") || matches!(v, Y::String(_) | Y::Null))
        {
            out.insert(k.to_owned(), v);
            continue;
        }
        if k == "name" {
            return Err(err);
        }
        let val = if k == "allowed-tools" {
            let items: Vec<_> = ls[1..]
                .iter()
                .filter_map(|l| l.trim().strip_prefix('-'))
                .map(|r| unquote(r.trim()).trim().to_owned())
                .filter(|s| !s.is_empty())
                .map(Y::String)
                .collect();
            if !items.is_empty() {
                Some(Y::Sequence(items))
            } else {
                lenient_scalar(&ls).map(|s| {
                    let t = s.trim();
                    Y::String(
                        t.strip_prefix('[')
                            .and_then(|x| x.strip_suffix(']'))
                            .unwrap_or(t)
                            .into(),
                    )
                })
            }
        } else {
            lenient_scalar(&ls).map(Y::String)
        };
        if let Some(v) = val {
            out.insert(k.to_owned(), v);
        }
    }
    Ok(out)
}
fn parse_err_diag(e: PE) -> (DK, String) {
    match e {
        PE::MissingName => (DK::MissingName, "no `name`; skipped".into()),
        PE::MissingDescription => (DK::MissingDescription, "no `description`; skipped".into()),
        PE::NoFrontmatter => (
            DK::Invalid,
            "does not start with a `---` frontmatter fence; skipped".into(),
        ),
        PE::UnclosedFrontmatter => (
            DK::Invalid,
            "the frontmatter has no closing `---`; skipped".into(),
        ),
        PE::Yaml(y) => (DK::Invalid, format!("frontmatter: {y}; skipped")),
        PE::Disabled => unreachable!(),
    }
}
fn discover_skill_dirs(dirs: &[PathBuf], pdirs: &[&Path]) -> SkillDiscovery {
    let mut first: HashMap<String, (usize, PathBuf, Option<PathBuf>)> = HashMap::new();
    let (mut seen_roots, mut out) = (HashSet::new(), SkillDiscovery::default());
    for (ridx, root) in dirs.iter().enumerate() {
        let (dir, bound) = match pdirs
            .iter()
            .find(|d| *root == d.join(".hya/skills") || *root == d.join(".agents/skills"))
        {
            Some(p) => match (root.canonicalize(), p.canonicalize()) {
                (Ok(d), Ok(b)) if d.starts_with(&b) => (d, Some(b)),
                _ => continue,
            },
            None => (root.clone(), None),
        };
        if !seen_roots.insert(dir.canonicalize().unwrap_or_else(|_| dir.clone())) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut ents: Vec<_> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        ents.sort_unstable();
        for ep in ents {
            let path = ep.join("SKILL.md");
            let src = match &bound {
                Some(b) => match path.canonicalize() {
                    Ok(r) if r.starts_with(b) => r,
                    _ => continue,
                },
                None => path.clone(),
            };
            let Ok(raw) = std::fs::read_to_string(&src) else {
                continue;
            };
            let canon = if bound.is_some() {
                Some(src)
            } else {
                src.canonicalize().ok()
            };
            let mut diag = |kind, msg: String| {
                out.diagnostics.push(SkillDiagnostic {
                    message: format!("{}: {msg}", path.display()),
                    path: path.clone(),
                    kind,
                });
            };
            let p = match parse_skill_checked(&raw) {
                Ok(p) => p,
                Err(PE::Disabled) => continue,
                Err(e) => {
                    let (k, m) = parse_err_diag(e);
                    diag(k, m);
                    continue;
                }
            };
            if let Some((ei, ep0, ec)) = first.get(&p.name) {
                if *ei == ridx && !(ec.is_some() && *ec == canon) {
                    diag(
                        DK::Collision,
                        format!(
                            "`{}` is already defined by {}; skipped",
                            p.name,
                            ep0.display()
                        ),
                    );
                }
                continue;
            }
            if let Some(prob) = skill_name_problem(&p.name) {
                diag(DK::Name, format!("the name `{}` {prob}", p.name));
            }
            if p.description.chars().count() > MAX_SKILL_DESCRIPTION_CHARS {
                diag(
                    DK::DescriptionLength,
                    format!(
                        "the description is longer than {MAX_SKILL_DESCRIPTION_CHARS} characters"
                    ),
                );
            }
            first.insert(p.name.clone(), (ridx, path.clone(), canon));
            let dir = path.parent().map_or_else(|| ep.clone(), Path::to_path_buf);
            out.skills.push(SkillCatalogEntry {
                name: p.name,
                description: p.description,
                content: p.content,
                allowed_tools: p.allowed_tools,
                model: p.model,
                path,
                dir,
                origin: SkillCatalogOrigin::Filesystem,
                disable_model_invocation: p.disable_model_invocation,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    fn write_skill(dir: &Path, name: &str, desc: &str) {
        let d = dir.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {desc}\n---\nbody"),
        )
        .unwrap();
    }
    #[test]
    fn parses_strict_and_lenient_frontmatter() {
        let full = parse_skill("---\nname: reviewer\ndescription: reviews\nallowed-tools: [read, grep]\nmodel: a/b\n---\nBODY\n").unwrap();
        assert_eq!(
            (
                full.name.as_str(),
                full.content.as_str(),
                full.model.as_deref()
            ),
            ("reviewer", "BODY\n", Some("a/b"))
        );
        assert_eq!(full.allowed_tools, ["read", "grep"]);
        assert!(parse_skill("---\nname: off\ndescription: x\ndisable: \"true\"\n---\nb").is_none());
        let loose = parse_skill_checked("\u{feff}--- \r\nname: deploy\r\ndescription: Use when: deploying (a: b)\r\nargument-hint: [x]\r\nallowed-tools: Bash(npm run *) Read\r\ndisable-model-invocation: \"true\"\r\n---").unwrap();
        assert_eq!(loose.description, "Use when: deploying (a: b)");
        assert_eq!(loose.allowed_tools, ["Bash(npm run *)", "Read"]);
        assert!(loose.disable_model_invocation);
        assert!(matches!(
            parse_skill_checked("---\nname: [bad\n---\nb"),
            Err(PE::Yaml(_))
        ));
    }
    #[test]
    fn discovery_precedence_and_diagnostics() {
        let tmp = tempfile::tempdir().unwrap();
        let (first, second) = (tmp.path().join("first"), tmp.path().join("second"));
        write_skill(&first, "shared", "first");
        write_skill(&second, "shared", "second");
        write_skill(&second, "Bad_Name", "warn");
        for (dir, text) in [
            ("dup-a", "---\nname: dup\ndescription: a\n---\nb"),
            ("dup-b", "---\nname: dup\ndescription: b\n---\nb"),
            ("bad", "---\nname: [x\n---\nb"),
            ("no-name", "---\ndescription: y\n---\nb"),
            ("no-desc", "---\nname: z\n---\nb"),
        ] {
            std::fs::create_dir_all(second.join(dir)).unwrap();
            std::fs::write(second.join(dir).join("SKILL.md"), text).unwrap();
        }
        let d = discover_skills_from_dirs_with_diagnostics(&[first, second]);
        assert_eq!(
            d.skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["shared", "Bad_Name", "dup"]
        );
        assert_eq!(d.skills[0].description, "first");
        assert_eq!(
            d.diagnostics
                .iter()
                .map(|x| x.kind.as_str())
                .collect::<Vec<_>>(),
            [
                "name",
                "invalid",
                "collision",
                "missing_description",
                "missing_name"
            ]
        );
    }
    #[cfg(unix)]
    #[test]
    fn repository_skills_stay_within_project_root() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let (root, outside) = (tmp.path().join("project"), tmp.path().join("outside"));
        let skill_root = root.join(".hya/skills");
        write_skill(&outside, "external", "outside");
        write_skill(&skill_root, "local", "inside");
        symlink(outside.join("external"), skill_root.join("escaped")).unwrap();
        let d = discover_skill_dirs(&[skill_root], &[&root]);
        assert_eq!(
            d.skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["local"]
        );
    }
}
