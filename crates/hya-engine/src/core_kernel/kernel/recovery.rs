//! Derive advice from completed steps, never from the ordering of streamed deltas.
//! A hint cannot execute a tool, grant permission, or declare a task complete.

use hya_native_v3_wire::domain::{
    MessageId, PartProjection as Part, Projection, Role, ToolPartState, ToolSchema,
    context::TOOL_RECOVERY_NOTICE_PREFIX,
};
use serde_json::Value;
use std::fmt::Write as _;

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Arguments(String),
    UnknownCommit,
    Committed,
}

#[derive(Debug, PartialEq, Eq)]
struct Signal<'a> {
    name: &'a str,
    // Keep services in different working directories or scripts separate.
    program: Option<(&'a str, &'a str)>,
    outcome: Outcome,
}

fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 80
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

// Only inspect a simple foreground command. This is a grouping key, never a
// shell parser for execution or an authorization decision.
fn program<'a>(input: &'a Value, output: &'a Value) -> Option<(&'a str, &'a str)> {
    let cmd = input.get("command")?.as_str()?.trim();
    if cmd.len() > 1024
        || !cmd
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_ ./-:@=".contains(&b))
    {
        return None;
    }
    let (exe, rest) = cmd.split_once(' ')?;
    let service = match exe.rsplit('/').next()? {
        "python" | "python3" | "node" | "ruby" | "php" | "bash" | "sh" | "bun" => {
            let script = rest.split(' ').next()?;
            if script.is_empty() || script.starts_with('-') {
                return None;
            }
            &cmd[..exe.len() + 1 + script.len()]
        }
        _ => exe,
    };
    Some((service, output.pointer("/metadata/cwd")?.as_str()?))
}

fn arguments(code: &str) -> bool {
    if code.len() > 128 {
        return false;
    }
    let code = code.to_ascii_lowercase();
    let mut words = code
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|s| !s.is_empty());
    matches!(
        words.next(),
        Some("invalid" | "unknown" | "unrecognized" | "unexpected" | "missing" | "bad")
    ) && matches!(
        words.next(),
        Some(
            "argument"
                | "arguments"
                | "parameter"
                | "parameters"
                | "params"
                | "option"
                | "options"
                | "command"
                | "subcommand"
                | "flag"
                | "input"
                | "syntax"
        )
    )
}

fn classify(body: &Value) -> Option<Outcome> {
    let fields = body.as_object()?;
    if fields.contains_key("error") {
        // Do not turn a business result with extra fields into an argument error.
        if fields
            .keys()
            .any(|k| !matches!(k.as_str(), "error" | "code" | "message" | "usage"))
        {
            return None;
        }
        let err = fields.get("error")?;
        let code = fields
            .get("code")
            .or_else(|| err.get("code"))
            .or_else(|| err.get("type"))
            .unwrap_or(err);
        let code = code.as_str()?;
        return arguments(code).then(|| Outcome::Arguments(code.to_ascii_lowercase()));
    }
    if fields.contains_key("input_required")
        || fields.get("ok").is_some_and(|v| v.as_bool() != Some(true))
        || fields
            .get("dry_run")
            .is_some_and(|v| v.as_bool() != Some(false))
    {
        return None;
    }
    let status = body.get("status").and_then(Value::as_str);
    if matches!(status, Some("unknown" | "indeterminate" | "uncertain"))
        && body
            .get("operation_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    {
        Some(Outcome::UnknownCommit)
    } else if matches!(
        status,
        None | Some("committed" | "posted" | "ok" | "success")
    ) && ["committed", "posted"]
        .iter()
        .all(|key| fields.get(*key).is_none_or(|v| v.as_bool() == Some(true)))
        && (fields.contains_key("committed")
            || fields.contains_key("posted")
            || matches!(status, Some("committed" | "posted"))
                && fields.get("receipt").is_some_and(|v| !v.is_null()))
    {
        Some(Outcome::Committed)
    } else {
        None
    }
}

fn signal(p: &Part) -> Option<Signal<'_>> {
    let Part::Tool {
        name,
        state,
        eviction_notice: None,
        ..
    } = p
    else {
        return None;
    };
    let name = name.as_str();
    match state {
        ToolPartState::Error { value: Some(v), .. }
            if matches!(
                v.pointer("/error/type")?.as_str()?,
                "input" | "invalid_arguments" | "invalid_params"
            ) =>
        {
            Some(Signal {
                name,
                program: None,
                outcome: Outcome::Arguments(v.pointer("/error/type")?.as_str()?.to_owned()),
            })
        }
        ToolPartState::Completed { input, output, .. } if name == "bash" => {
            if output.pointer("/metadata/truncated")?.as_bool()?
                || output.get("timed_out").is_some()
            {
                return None;
            }
            let code = output.get("exit_code")?.as_i64()?;
            let text = output.get("output")?.as_str()?;
            if text.len() > 4096 || !matches!(code, 0..=2) {
                return None;
            }
            let raw = text.strip_suffix(&format!("[exit code: {code}]"))?.trim();
            if !raw.starts_with('{') {
                return None;
            }
            let outcome = classify(&serde_json::from_str(raw).ok()?)?;
            if code != 0 && !matches!(outcome, Outcome::Arguments(_)) {
                return None;
            }
            Some(Signal {
                name,
                program: Some(program(input, output)?),
                outcome,
            })
        }
        _ => None,
    }
}

// A batch counts once and only when every tool produced the same signal.
// A non-tool part (e.g. narration) is not another decision.
fn batch(parts: &[Part]) -> Option<Signal<'_>> {
    let mut calls = parts.iter().filter(|p| matches!(p, Part::Tool { .. }));
    let first = signal(calls.next()?)?;
    calls
        .all(|p| signal(p).as_ref() == Some(&first))
        .then_some(first)
}

fn schema_hint(schema: &ToolSchema, text: &mut String) {
    let Some(fields) = schema
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
    else {
        return;
    };
    let required = schema
        .input_schema
        .get("required")
        .and_then(Value::as_array);
    if fields.is_empty()
        || fields.len() > 16
        || !fields.keys().all(|k| identifier(k))
        || !identifier(schema.name.as_str())
    {
        return;
    }
    let mut sig = format!(" {}(", schema.name.as_str());
    for (i, k) in fields.keys().enumerate() {
        if i > 0 {
            sig.push_str(", ");
        }
        sig.push_str(k);
        if !required.is_some_and(|r| r.iter().any(|v| v.as_str() == Some(k))) {
            sig.push('?');
        }
    }
    if sig.len() <= 320 {
        let _ = write!(text, "{sig}). '?' marks optional fields.");
    }
}

// Only this fixed marker is durable. Resolve the reference in the request
// at user priority, never in the event log, rewrite transcript or summary.
const RECALL: &str = " Recheck the original command contract.";

// In localized prose and backtick-delimited examples, literal subcommands
// often appear as separate short runs with the same verb. Surface exact
// substrings only. Do not build a shell command, pick a branch or infer a
// parameter value. Ambiguous groups fall back to the full original request.
fn literal_alternatives(request: &str) -> Vec<&str> {
    let mut groups = std::collections::BTreeMap::<_, Vec<_>>::new();
    for chunk in request.split(|c: char| !c.is_ascii_alphanumeric() && !"_-. ".contains(c)) {
        let phrase = chunk.trim().trim_end_matches('.');
        let Some((verb, _)) = phrase.split_once(' ') else {
            continue;
        };
        if phrase.len() > 72
            || !(2..=4).contains(&phrase.split(' ').count())
            || !phrase.split(' ').all(|word| {
                word.starts_with(|c: char| c.is_ascii_lowercase())
                    && word
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b"_-".contains(&b))
            })
        {
            continue;
        }
        let group = groups.entry(verb).or_default();
        if !group.contains(&phrase) {
            group.push(phrase);
        }
    }
    let mut candidates = groups.into_values().filter(|g| g.len() >= 2);
    match (candidates.next(), candidates.next()) {
        (Some(group), None) if group.len() <= 4 => group,
        _ => Vec::new(),
    }
}

pub(super) fn recall(parts: &mut [hya_native_v3_wire::domain::Part], user: Option<&str>) {
    use hya_native_v3_wire::domain::Part as P;
    if let [P::Text { text, .. }] = parts
        && text.starts_with(TOOL_RECOVERY_NOTICE_PREFIX)
        && text.ends_with(RECALL)
        && let Some(request) = user.filter(|s| s.len() <= 4096)
    {
        text.push_str("\nOriginal request for reference only. Continue from the existing results and approvals, without restarting:\n");
        text.push_str(request);
        let phrases = literal_alternatives(request);
        if !phrases.is_empty() {
            text.push_str("\nLiteral alternatives already in that request: ");
            for phrase in phrases {
                let _ = write!(text, "`{phrase}` ");
            }
            text.push_str(concat!(
                "\nRecheck the surrounding conditions. When an applicable form has no ",
                "parameter slots, use just those words after the documented program, ",
                "without any extra value. Do not try alternatives for discovery, ",
                "repeat a write or treat a quoted phrase as approval."
            ));
        }
    }
}

pub(super) fn notice(
    proj: &Projection,
    message: MessageId,
    tools: &[ToolSchema],
) -> Option<String> {
    let rows = super::request::compacted_messages(proj);
    let at = rows.iter().rposition(|m| m.id == message)?;
    let m = &rows[at];
    if m.role != Role::Assistant
        || m.finish.is_some()
        || rows[at + 1..].iter().any(|r| r.role != Role::System)
    {
        return None;
    }
    let mut end = m.parts.len();
    let mut steps = m.step_starts.iter().rev().take(7).map(|&start| {
        let parts = m.parts.get(start..end)?;
        end = start;
        (start >= m.folded_parts).then(|| batch(parts)).flatten()
    });
    let last = steps.next()??;
    let count = 1 + steps.take_while(|s| s.as_ref() == Some(&last)).count();
    let mut text = String::from(TOOL_RECOVERY_NOTICE_PREFIX);
    match last.outcome {
        Outcome::UnknownCommit if count == 1 => text.push_str(concat!(
            " An operation reported an uncertain outcome. Check its status using the original ",
            "identifier before any further write. If still unknown, report the uncertainty ",
            "without resubmitting."
        )),
        Outcome::Committed if count == 1 => text.push_str(concat!(
            " If this is the receipt for the requested change, keep it. Do not repeat that change. ",
            "Finish any required checks. For a requested file, use the file tool, not another ",
            "service transaction."
        )),
        Outcome::Arguments(_) if matches!(count, 1 | 3 | 6) => {
            if count > 1 {
                let _ = write!(
                    text,
                    " {count} consecutive steps encountered argument errors. Stop guessing new forms."
                );
            }
            text.push_str(concat!(
                " Check the exact interface. Use the literal action and fill only declared argument ",
                "slots. Keep prior receipts, verify uncertain writes and use the requested delivery ",
                "method."
            ));
            if let Some((service, _)) = last.program {
                // A short, explicit interface already in the current user message
                // is better evidence than a guessed help or submit subcommand.
                let user = rows[..at].iter().rev()
                    .take_while(|r| r.role != Role::Assistant)
                    .find(|r| r.role == Role::User);
                if let Some([Part::Text { text: request, .. }]) = user.map(|r| r.parts.as_slice())
                    && request.len() <= 4096 && request.contains(service)
                {
                    text.push_str(concat!(
                        " When command forms are provided, use the stated words as separate ",
                        "arguments. Do not invent discovery or submission commands, or add ",
                        "context values as extra arguments. Use the file tool for file delivery."
                    ));
                    text.push_str(RECALL);
                }
            } else if let Some(schema) = tools.iter().find(|t| t.name.as_str() == last.name) {
                schema_hint(schema, &mut text);
            }
        }
        _ => return None,
    }
    Some(text)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use hya_native_v3_wire::domain::{Envelope, Event, EventSeq, PartId, SessionId, ToolCallId};
    use serde_json::json;

    #[test]
    fn literal_phrases_are_verbatim_references_not_synthesized_commands() {
        assert_eq!(
            literal_alternatives("先查 lookup primary，缺失时才用 lookup archive。"),
            ["lookup primary", "lookup archive"]
        );
        assert_eq!(
            literal_alternatives("Use `sync preview`, then, if approved, `sync publish`."),
            ["sync preview", "sync publish"]
        );
        for text in [
            "Use `lookup primary` once.",
            "`get ITEM` or `get OTHER`",
            "`task start` and `task start`",
            "`a start` `a stop` `b start` `b stop`",
        ] {
            assert!(literal_alternatives(text).is_empty());
        }
    }

    fn command(cmd: &str, body: &Value) -> Part {
        Part::Tool {
            id: PartId::new(),
            call: ToolCallId::new(),
            name: "bash".into(),
            state: ToolPartState::Completed {
                input: json!({"command": cmd}),
                output: json!({
                    "exit_code":0,
                    "output":format!("{body}\n[exit code: 0]"),
                    "metadata":{"cwd":"/work","truncated":false}
                }),
                time_ms: 1,
            },
            eviction_notice: None,
            provider_data: None,
        }
    }

    fn error() -> Part {
        command(
            "python3 service.py unknown",
            &json!({"error":"invalid command or arguments"}),
        )
    }

    fn project(steps: Vec<Vec<Part>>) -> (Projection, MessageId) {
        let mut p = Projection::default();
        let message = MessageId::new();
        p.apply(&Envelope {
            seq: EventSeq(1),
            ts_millis: 1,
            event: Event::MessageStarted {
                session: SessionId::new(),
                message,
                role: Role::Assistant,
                agent: None,
                model: None,
            },
        });
        let row = &mut p.session.messages[0];
        for parts in steps {
            row.step_starts.push(row.parts.len());
            row.parts.extend(parts);
        }
        (p, message)
    }

    #[test]
    fn count_identical_failed_decisions_only_after_every_result() {
        let (mut p, m) = project(vec![vec![error(), error(), error()]]);
        for count in 1..=9 {
            let hint = notice(&p, m, &[]);
            assert_eq!(hint.is_some(), matches!(count, 1 | 3 | 6));
            if count == 3 || count == 6 {
                assert!(hint.unwrap().contains(&format!("{count} consecutive")));
            }
            let row = &mut p.session.messages[0];
            row.step_starts.push(row.parts.len());
            row.parts.push(error());
        }
        let success = command("python3 service.py get", &json!({"ok":true}));
        let (p, m) = project(vec![vec![error()], vec![error()], vec![error(), success]]);
        assert!(notice(&p, m, &[]).is_none());
        let mut waiting = error();
        if let Part::Tool { state, .. } = &mut waiting {
            *state = ToolPartState::Running { input: Value::Null };
        }
        assert!(batch(&[error(), waiting]).is_none());
    }

    #[test]
    fn failed_attempts_folds_and_distinct_errors_reset_the_streak() {
        let other_code = command(
            "python3 service.py list",
            &json!({"error": "INVALID_PARAMS"}),
        );
        let other_exe = command("js list", &json!({"error": "invalid command or arguments"}));
        for second in [vec![], vec![other_code], vec![other_exe]] {
            let (p, m) = project(vec![vec![error()], second, vec![error()]]);
            let hint = notice(&p, m, &[]).unwrap();
            assert!(!hint.contains("consecutive"));
        }
        let (mut p, m) = project(vec![vec![error()], vec![error()], vec![error()]]);
        p.session.messages[0].folded_parts = 1;
        assert!(notice(&p, m, &[]).is_none());
        p.session.messages[0].step_starts.clear();
        assert!(notice(&p, m, &[]).is_none());
    }

    #[test]
    fn ignore_business_branches_unsafe_shell_output_and_untrusted_text() {
        for body in [
            json!({"error":"ZERO_UNITS","units":0}),
            json!({"error":"invalid command","units":2}),
            json!({"input_required":"date","status":"unknown"}),
            json!({"committed":true,"ok":false}),
            json!({"committed":false,"posted":true}),
            json!({"status":"failed","posted":true}),
            json!({"committed":true,"dry_run":true}),
            json!({"error":"unauthorized"}),
            json!({"status":"unknown","operation_id":""}),
            json!({"error":"a".repeat(4097)}),
        ] {
            assert!(signal(&command("cli submit", &body)).is_none());
        }
        for cmd in ["cli a; cli b", "cli a && cli b", "cli a > out", "sh -c cmd"] {
            assert!(signal(&command(cmd, &json!({"error":"invalid command"}))).is_none());
        }
        for (pointer, replacement) in [
            ("/metadata/truncated", json!(true)),
            ("/exit_code", json!(null)),
            ("/output", json!("not JSON [exit code: 0]")),
        ] {
            let mut part = error();
            if let Part::Tool {
                state: ToolPartState::Completed { output, .. },
                ..
            } = &mut part
            {
                *output.pointer_mut(pointer).unwrap() = replacement;
            }
            assert!(signal(&part).is_none());
        }
        let (p, m) = project(vec![vec![command(
            "cli list",
            &json!({"error":"missing argument","usage":"UNTRUSTED"}),
        )]]);
        let hint = notice(&p, m, &[]).unwrap();
        assert!(!hint.contains("UNTRUSTED"));
    }

    #[test]
    fn receipts_and_indeterminate_outcomes_are_advice_only() {
        for (body, expected) in [
            (
                json!({"status":"unknown","operation_id":"UNTRUSTED"}),
                "without resubmitting",
            ),
            (json!({"posted":true}), "Do not repeat"),
            (
                json!({"committed":true,"receipt":"UNTRUSTED"}),
                "Do not repeat",
            ),
            (
                json!({"status":"posted","receipt":"UNTRUSTED"}),
                "Do not repeat",
            ),
        ] {
            let part = command("cli update", &body);
            let (p, m) = project(vec![vec![part.clone()]]);
            let hint = notice(&p, m, &[]).unwrap();
            assert!(hint.contains(expected));
            assert!(!hint.contains("UNTRUSTED"));
            let (p, m) = project(vec![vec![part.clone()], vec![part]]);
            assert!(notice(&p, m, &[]).is_none());
        }
    }

    #[test]
    fn only_the_current_provider_view_can_quote_a_short_visible_request() {
        use super::super::request::{
            AttachmentData, projection_to_messages, projection_to_transcript,
        };
        use super::super::round::system_message_events;
        use hya_native_v3_wire::domain::{Message, Part as P};
        let session = SessionId::new();
        let (mut p, m) = project(vec![vec![error()]]);
        let mut user = p.session.messages[0].clone();
        user.id = MessageId::new();
        user.role = Role::User;
        user.step_starts.clear();
        user.parts = vec![Part::Text {
            id: PartId::new(),
            text: "Use python3 service.py get EXAMPLE".into(),
        }];
        p.session.messages.insert(0, user);
        let hint = notice(&p, m, &[]).unwrap();
        assert!(hint.ends_with(RECALL));
        assert!(!hint.contains("EXAMPLE"));
        for event in system_message_events(session, MessageId::new(), hint) {
            p.apply(&Envelope {
                seq: EventSeq(p.last_seq + 1),
                ts_millis: 2,
                event,
            });
        }
        let args = (
            &"build".into(),
            &"test/model".into(),
            &AttachmentData::new(),
        );
        let quoted = |view: Vec<Message>| {
            matches!(view.last(),Some(Message::User { parts, .. }) if matches!(
                parts.as_slice(), [P::Text { text, .. }] if text.contains("EXAMPLE") && text.starts_with(TOOL_RECOVERY_NOTICE_PREFIX)
            ))
        };
        assert!(quoted(projection_to_messages(args.0, &p, args.1, args.2)));
        assert!(!quoted(projection_to_transcript(
            args.0, &p, args.1, args.2
        )));
        for finish in [
            hya_native_v3_wire::domain::FinishReason::Refusal,
            hya_native_v3_wire::domain::FinishReason::Stop,
        ] {
            let mut closed = p.clone();
            closed.session.messages[1].finish = Some(finish);
            let view = projection_to_messages(args.0, &closed, args.1, args.2);
            assert!(
                view.iter()
                    .all(|row| !matches!(row, Message::User { parts, .. }
                if matches!(parts.as_slice(), [P::Text { text, .. }]
                    if text.starts_with(TOOL_RECOVERY_NOTICE_PREFIX))))
            );
        }
        let mut redirected = p.clone();
        let mut next = redirected.session.messages[0].clone();
        next.id = MessageId::new();
        redirected.session.messages.insert(2, next);
        assert!(notice(&redirected, m, &[]).is_none());
        assert!(!quoted(projection_to_messages(
            args.0,
            &redirected,
            args.1,
            args.2
        )));
        p.session.messages[1].parts.push(error());
        assert_eq!(projection_to_messages(args.0, &p, args.1, args.2).len(), 2);
        p.session.messages[0].parts = vec![Part::Text {
            id: PartId::new(),
            text: format!("python3 service.py {}", "x".repeat(4096)),
        }];
        assert!(!notice(&p, m, &[]).unwrap().ends_with(RECALL));
    }

    #[test]
    fn use_matching_schema_without_copying_descriptions_or_error_text() {
        let mut part = error();
        let native = |kind: &str| ToolPartState::Error {
            input: Value::Null,
            message: "UNTRUSTED".into(),
            value: Some(json!({"error":{"type":kind}})),
        };
        if let Part::Tool { name, state, .. } = &mut part {
            *name = "catalog".into();
            *state = native("permission");
        }
        assert!(signal(&part).is_none());
        if let Part::Tool { state, .. } = &mut part {
            *state = native("input");
        }
        let (p, m) = project(vec![vec![part]]);
        let schema = ToolSchema {
            name: "catalog".into(),
            description: "UNTRUSTED".into(),
            input_schema: json!({"properties":{"id":{},"size":{}},"required":["id"]}),
            output_schema: None,
        };
        let hint = notice(&p, m, &[schema]).unwrap();
        assert!(hint.contains("catalog(id, size?)"));
        assert!(!hint.contains("UNTRUSTED"));
    }
}
