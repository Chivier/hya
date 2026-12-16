//! Read-only view of the current context and the notices used when replaying it.
use hya_domain::domain::{
    EventSeq, MessageProjection, PartProjection as PP, Projection, Role,
    context::COMPACT_CONTEXT_MARKER,
};

pub(super) const CRITERIA_CHECKPOINT: &str = "[hya] Goal checkpoint:";
pub const AGENT: &str = "kernel";
pub const EMPTY_TURN_NOTICES: usize = 2;
pub const COMPLETION_CHECK: &str = "[hya] Completion check, sent once before this run ends. Compare the result with the request itself, not with your memory of it.\n1. Re-read the request for deliverables, constraints, and exact requirements (paths, interfaces, strings, formats, commands, values, edge cases).\n2. Check final files on disk and real command output against each requirement. Reuse prior checks only if nothing changed since; otherwise inspect or test directly against expectations from the request or task materials, independent of your code. Compare required exact text or format character for character; for variable inputs, test beyond sample values.\n3. Review workspace status and diff: delete temporary files you created, and undo only your changes to existing behavior, interfaces, or defaults not required by the request or a reproduced failure (keep fixes for reproduced failures despite contrary comments).\n4. Fix and re-verify mismatches; leave satisfied results alone. Never repeat or reverse a completed external action—report doubts instead. Answer in the requested format, noting anything unverified only where that format allows.";
pub(crate) const EMPTY_TURN: &str = "[hya] Your last turn ended with thinking only: no answer or tool call was received (after {n} output tokens). Continue from any useful conclusion below with the next tool call or your final answer. Record results you need later in brief visible text or the todo list rather than holding them only in thought.";
pub struct View<'a> {
    pub projection: &'a Projection,
}
impl View<'_> {
    #[must_use]
    pub fn cut(&self) -> EventSeq {
        EventSeq(self.projection.last_seq)
    }
}
pub fn is_completion_check(text: &str) -> bool {
    text.lines().next() == COMPLETION_CHECK.lines().next()
}
pub fn is_empty_turn_notice(text: &str) -> bool {
    text.split(':').next() == EMPTY_TURN.split(':').next()
}
pub(crate) fn empty_turn_notice(tokens: Option<u64>) -> String {
    match tokens {
        Some(n) => EMPTY_TURN.replace("{n}", &n.to_string()),
        None => EMPTY_TURN.replace(" (after {n} output tokens)", ""),
    }
}
pub(crate) fn trunc_window(s: &str, head: usize, tail: usize) -> String {
    let (max, n) = (head + tail, s.chars().count());
    if n <= max {
        return s.to_owned();
    }
    format!(
        "{}\n… [{} chars omitted] …\n{}",
        s.chars().take(head).collect::<String>(),
        n - max,
        s.chars().skip(n - tail).collect::<String>()
    )
}
pub(crate) fn format_reasoning_excerpt(s: &str) -> String {
    trunc_window(s, 2_400, 4_000)
}
pub(super) fn sent_parts(m: &MessageProjection) -> &[PP] {
    &m.parts[m.folded_parts..]
}
pub fn compacted_messages(p: &Projection) -> &[MessageProjection] {
    let i = p.session.messages.iter().rposition(is_marker).unwrap_or(0);
    &p.session.messages[i..]
}
pub(crate) fn is_marker(m: &MessageProjection) -> bool {
    m.role == Role::System && collect_text(&m.parts).starts_with(COMPACT_CONTEXT_MARKER)
}
pub(super) fn head_marker(msgs: &[MessageProjection]) -> Option<&MessageProjection> {
    msgs.first().filter(|r| is_marker(r))
}
pub(crate) fn usage_in_current_context(
    message: &MessageProjection,
    marker: Option<&MessageProjection>,
) -> bool {
    marker.is_none_or(|marker| message.context_seq > marker.context_seq)
}
pub(super) fn collect_text(parts: &[PP]) -> String {
    let mut out = String::new();
    for p in parts {
        if let PP::Text { text, .. } = p {
            out.push_str(text);
        }
    }
    out
}
