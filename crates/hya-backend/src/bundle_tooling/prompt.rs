//! Shared confirmation for bundle changes and source builds.
use anyhow::{bail, ensure};

pub(super) fn confirm(summary: &str, verb: &str, yes: bool) -> anyhow::Result<()> {
    confirm_from(
        summary,
        verb,
        yes,
        std::io::stdin().lock(),
        std::io::stderr().lock(),
    )
}
pub(super) fn confirm_from(
    summary: &str,
    verb: &str,
    yes: bool,
    mut r: impl std::io::BufRead,
    mut w: impl std::io::Write,
) -> anyhow::Result<()> {
    if yes {
        return Ok(());
    }
    write!(w, "{summary}Proceed? [y/N] ")?;
    w.flush()?;
    let mut ans = String::new();
    if r.read_line(&mut ans)? == 0 {
        let _ = writeln!(w);
        bail!("bundle {verb} cancelled: no answer on stdin (pass -y to skip)");
    }
    let ans = ans.trim();
    ensure!(
        ans.eq_ignore_ascii_case("y") || ans.eq_ignore_ascii_case("yes"),
        "bundle {verb} cancelled"
    );
    Ok(())
}
