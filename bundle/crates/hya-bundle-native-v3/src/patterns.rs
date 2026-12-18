/// `*` wildcard match (two-pointer, greedy backtrack). Used for permission
/// resource patterns like `git *`, `/tmp/*`, `*.rs`.
#[must_use]
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// Whether a remembered `ExternalDirectory` grant `pattern` covers the asked
/// resource `target` (ADR-0026).
///
/// The literal pattern `*` (a legacy action-wide grant) covers everything.
/// Any other pattern names exactly one directory: `<dir>/*` (as asked and
/// stored) or a bare `<dir>`. It covers `target` only when both name the same
/// directory, compared as strings; glob metacharacters are never interpreted,
/// and subdirectories are not covered. Asked resources carry the canonical
/// directory, so a symlink cannot make one directory pass for another.
#[must_use]
pub fn external_directory_grant_matches(pattern: &str, target: &str) -> bool {
    pattern == "*" || grant_directory(pattern) == grant_directory(target)
}

/// The directory an `ExternalDirectory` pattern or resource names: the text
/// before one trailing `/*`, `/` for the root.
fn grant_directory(pattern: &str) -> &str {
    match pattern.strip_suffix("/*") {
        Some("") => "/",
        Some(directory) => directory,
        None => pattern,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_directory_grants_match_one_literal_directory() {
        assert!(external_directory_grant_matches("*", "/actual/*"));
        assert!(external_directory_grant_matches("/*", "/"));
        assert!(external_directory_grant_matches("/literal*", "/literal*/*"));
        assert!(!external_directory_grant_matches(
            "/literal*",
            "/literal-1/*"
        ));
        assert!(!external_directory_grant_matches(
            "/actual/*",
            "/actual/child/*"
        ));
    }
}
