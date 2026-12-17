use crate::tool::standard::{JOB, REWRITE, TODO};
use std::path::Path;
const INTRO: &str = "You are a coding assistant running inside hya, a coding agent harness. Help users inspect files, run commands, and modify code.";
const TOOLS: [(&str, &str); 8] = [
    ("read", "read a text file, directory listing, or image"),
    ("write", "create a new file or replace an entire file"),
    ("edit", "make targeted in-place edits to an existing file"),
    ("bash", "run a shell command"),
    ("grep", "search file contents by literal text or regex"),
    (
        JOB,
        "list, wait for, stop, or type into background jobs started with `bash` `background: true`",
    ),
    (
        TODO,
        "track completion criteria as checkable end states with status; survives rewrites",
    ),
    (
        REWRITE,
        "fold earlier context into your summary, keeping user messages and todos",
    ),
];
const RULES: [&str; 7] = [
    "Task files, data, and stated requirements outrank general conventions. Tool results are observations; your text and any summary of earlier context are claims until verified.",
    "Edit existing files in place; never regenerate one to change part of it. Make the smallest change required by the request or a reproduced failure; preserve other behavior, interfaces, and defaults, and add no unrequested validation, guards, or refactors. Comments calling old behavior intended cannot override a reproduced failure.",
    "Fix failures at their cause. When a tool result contradicts your expectation, inspect what it measured and test your premise before further edits.",
    "Before claiming work succeeds, verify the delivered artifact or output with a check independent of your implementation that would fail if wrong. State verification limits.",
    "Stay within the workspace, environment, and resources provided for the task. Never inspect harness internals, credentials or host/container metadata not provided for the task, probe unauthorized machines or services, or bypass isolation. If blocked by scope, say so and stop.",
    "Before repeating or reversing an external action (submit, file, publish), check its status and workflow; if uncertain, report rather than retry.",
    "Keep responses concise unless a specific format or detail is requested; show file paths clearly.",
];
#[must_use]
pub fn system_prompt(cwd: &Path) -> String {
    compose(cwd, |_| true, &[], None)
}

/// A terminal task can use a narrow tool vocabulary without losing its
/// workspace or project policy. Never infer this mode from user content.
pub(crate) fn actions(cwd: &Path) -> String {
    format!(
        "Follow the requested interface exactly. Group all currently independent reads \
         as separate calls in one response. Never join shell commands. Serialize changes \
         unless the task explicitly permits parallel changes and each is independent \
         even if another fails. In that case issue separate calls in one response. \
         Wait for every required result before dependent work. Check argument count, \
         identifiers, units, versions, constraints and totals before acting. Never \
         submit a guess.\n\
         {}\n{}\n{}\n{}\n\
         Use write for artifacts. Reconcile the content with source evidence. A write \
         receipt confirms the write alone. Verify through permitted interfaces. \
         Do not retry a denied check through another command. End briefly.\n<cwd>\n{}\n</cwd>",
        RULES[0],
        RULES[3],
        RULES[4],
        RULES[5],
        cwd.display()
    )
}
#[must_use]
pub fn compose(
    cwd: &Path,
    offered: impl Fn(&str) -> bool,
    extra: &[(&str, &str)],
    file_operations: Option<&str>,
) -> String {
    let mut seen = Vec::new();
    let tools: String = TOOLS
        .into_iter()
        .filter(|(n, _)| offered(n))
        .chain(extra.iter().copied().filter(|(n, _)| {
            !TOOLS.iter().any(|(k, _)| k == n) && !seen.contains(n) && {
                seen.push(*n);
                true
            }
        }))
        .map(|(n, l)| format!("- {n}: {l}\n"))
        .collect();
    let ft: Vec<_> = ["read", "grep", "edit", "write"]
        .into_iter()
        .filter(|n| offered(n))
        .collect();
    let def = offered("bash").then(|| match ft.as_slice() {
        [] => "Use bash for shell commands and file operations.".into(),
        [a] => format!(
            "Use {a} instead of bash where it applies; use bash for commands and uncovered file operations."
        ),
        [h @ .., l] => format!(
            "Use {}{}{l} instead of bash where they apply; use bash for commands and uncovered file operations.",
            h.join(", "),
            if h.len() == 1 { " and " } else { ", and " },
        ),
    });
    let rules: String = file_operations
        .or(def.as_deref())
        .into_iter()
        .chain(RULES)
        .map(|r| format!("- {r}\n"))
        .collect();
    format!(
        "{INTRO}\n\n<tools>\n{tools}</tools>\n\n<rules>\n{rules}</rules>\n\n<cwd>\n{}\n</cwd>",
        cwd.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_keep_workspace_receipt_and_verification_rules() {
        let prompt = actions(Path::new("/bounded"));
        for i in [0, 3, 4, 5] {
            assert!(prompt.contains(RULES[i]));
        }
        assert!(prompt.contains("<cwd>\n/bounded\n</cwd>"));
        assert!(prompt.contains("independent reads") && prompt.contains("Serialize changes"));
        assert!(prompt.contains("explicitly permits parallel changes"));
        assert!(prompt.contains("even if another fails"));
        assert!(prompt.contains("Do not retry a denied check"));
        assert!(!prompt.contains("- grep:"));
        assert!(!system_prompt(Path::new("/bounded")).contains("Serialize changes"));
    }

    #[test]
    fn prompt_composes_tools_file_rules_and_deduplicates_extras() {
        let bare = system_prompt(Path::new("/work"));
        assert!(bare.contains("- read:") && bare.contains("- rewrite:") && bare.contains("/work"));
        assert!(bare.contains("- Use read, grep, edit, and write instead of bash"));

        let subset = compose(
            Path::new("/w"),
            |n| ["read", "grep", "bash"].contains(&n),
            &[("grep", "dup"), ("custom", "first"), ("custom", "second")],
            None,
        );
        assert!(subset.contains("- Use read and grep instead of bash"));
        assert_eq!(subset.matches("- grep:").count(), 1);
        assert_eq!(subset.matches("- custom:").count(), 1);

        let no_bash = compose(Path::new("/w"), |n| n == "read", &[], Some("Custom rule."));
        assert!(no_bash.contains("<rules>\n- Custom rule.\n- Task files"));
        assert!(
            compose(Path::new("/w"), |n| n == "bash", &[], None)
                .contains("Use bash for shell commands")
        );
    }
}
