//! Title text: the first user prompt in, a clean one-line title out.

use hya_bus::{MessageProjection, PartProjection, Role};

const TITLE_LIMIT: usize = 100;

/// The text of the transcript's only user message; `None` when it holds none
/// or more than one.
pub(crate) fn only_user_text(messages: &[MessageProjection]) -> Option<String> {
    let mut text = None;
    for message in messages {
        match message.role {
            Role::User => {
                if text.is_some() {
                    return None;
                }
                text = Some(parts_text(&message.parts));
            }
            Role::Assistant | Role::System => {}
        }
    }
    text
}

fn parts_text(parts: &[PartProjection]) -> String {
    let mut out = String::new();
    for part in parts {
        match part {
            PartProjection::Text { text, .. } => out.push_str(text),
            PartProjection::Reasoning { .. } | PartProjection::Tool { .. } => {}
        }
    }
    out
}

/// Sanitize model title output; `None` if empty.
pub(crate) fn clean_title_output(output: &str) -> Option<String> {
    strip_think_blocks(output)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(truncate_title)
}

fn strip_think_blocks(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<think>") {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + "<think>".len()..];
        let Some(end) = after_start.find("</think>") else {
            rest = "";
            break;
        };
        rest = &after_start[end + "</think>".len()..];
    }
    out.push_str(rest);
    out
}

fn truncate_title(title: &str) -> String {
    let mut chars = title.chars();
    let truncated: String = chars.by_ref().take(TITLE_LIMIT).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_title_output_strips_think_blocks_and_uses_first_non_empty_line() {
        assert_eq!(
            clean_title_output("<think>hidden\nreasoning</think>\n\nUseful title\nSecond line")
                .as_deref(),
            Some("Useful title")
        );
    }

    #[test]
    fn clean_title_output_truncates_to_100_chars_with_ellipsis() {
        let long = "a".repeat(101);
        let expected = format!("{}...", "a".repeat(100));

        assert_eq!(clean_title_output(&long), Some(expected));
    }
}
