//! Build visible tools, messages and prompt data from the recorded turn.
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use hya_domain::domain::{ModelRef, Projection, Role, ToolSchema};

pub(super) use crate::core_kernel::kernel::request::AttachmentData;
use crate::core_kernel::kernel::request::compacted_messages;
pub(crate) use crate::core_kernel::kernel::request::map_parts;
use crate::core_kernel::kernel::tools::{SKILL, SKILL_PROMPT};
use crate::engine::engine::{AgentSpec, CodeTool};
use crate::engine::hooks::{ToolVisibilityInput, ToolVisibilityOutcome};
use crate::engine::runtime_registry::CompiledResourceView;
use crate::provider::ReasoningEffort;
use crate::tool::{NAMESPACE_SEPARATOR, ToolPermission, ToolRegistrySnapshot};
use hya_domain::domain::{AgentName, ConfigGeneration, Event, MessageId, SessionId};

pub(super) fn delivery_tool<'a>(
    res: &CompiledResourceView,
    offered: &'a [ToolSchema],
) -> Option<&'a str> {
    offered
        .iter()
        .map(|s| s.name.as_str())
        .find(|n| res.resolve_tool(n).is_some_and(|t| t.tool.ends_turn()))
}

impl crate::engine::SessionEngine {
    pub(in crate::engine::engine) async fn tool_visibility_outcome(
        &self,
        session: SessionId,
        agent: Option<&AgentName>,
        res: &CompiledResourceView,
        depth: u32,
    ) -> ToolVisibilityOutcome {
        let Some(hooks) = self.active_hook_dispatcher(session) else {
            return ToolVisibilityOutcome::Preserve;
        };
        let mut tools = Vec::new();
        for s in res.tool_schemas() {
            let c = res.resolve_tool(s.name.as_str()).map_or_else(
                || s.name.as_str().to_string(),
                |r| r.tool.name().to_string(),
            );
            if !tools.contains(&c) {
                tools.push(c);
            }
        }
        hooks
            .tool_visibility(ToolVisibilityInput {
                session,
                agent: agent.cloned(),
                candidate_tools: tools,
                interactive: self.interaction.is_available(),
                depth,
            })
            .await
    }
}
use crate::core_kernel::CoreError;
use hya_domain::domain::{
    Message, MessageProjection, PartProjection,
    context::{COMPACT_CONTEXT_MARKER, TOOL_RECOVERY_NOTICE_PREFIX},
};
fn window_messages(proj: &Projection) -> &[MessageProjection] {
    let prefix = format!("{COMPACT_CONTEXT_MARKER}\nPRIOR HANDOFF (generation ");
    let start = proj
        .session
        .messages
        .iter()
        .rposition(|m| m.role == Role::System && collect_text(&m.parts).starts_with(&prefix))
        .map_or(0, |i| i + 1);
    &proj.session.messages[start..]
}

pub(super) fn summary_messages(proj: &Projection) -> Result<Vec<Message>, CoreError> {
    if proj.session.id.is_none() {
        return Err(CoreError::Invalid("session not found".into()));
    }
    let agent = proj
        .session
        .agent
        .clone()
        .unwrap_or_else(|| AgentName::new(crate::engine::MAIN_AGENT_ID));
    let model = proj
        .session
        .model
        .clone()
        .unwrap_or_else(|| ModelRef::new("unknown"));
    Ok(window_messages(proj)
        .iter()
        .filter(|m| {
            m.role != Role::System
                || !collect_text(&m.parts).starts_with(TOOL_RECOVERY_NOTICE_PREFIX)
        })
        .map(|m| match m.role {
            Role::User => Message::User {
                id: m.id,
                parts: map_parts(&m.parts),
            },
            Role::Assistant => Message::Assistant {
                id: m.id,
                agent: agent.clone(),
                model: model.clone(),
                parts: map_parts(&m.parts),
                finish: m.finish,
                tokens: None,
                last_round: None,
                last_step_start: None,
            },
            Role::System => Message::System {
                id: m.id,
                content: collect_text(&m.parts),
            },
        })
        .collect())
}

fn collect_text(parts: &[PartProjection]) -> String {
    parts
        .iter()
        .filter_map(|p| match p {
            PartProjection::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Added to the Code Mode description when the turn can run child agents.
const SCRIPT_AGENTS: &str = "\n\nScripts can also run child agents: `await agent({agent, prompt, description?, result?, model?, effort?, timeout_secs?})` (or `agents.run(...)`) waits for one agent's report and resolves to `{handle, session, status, report, result}`. `result` maps field names to descriptions; the child ends its report with those fields as JSON, which comes back parsed (or `null`). A child gets 600 seconds unless you pass `timeout_secs` (at most 1800).";

pub(super) fn attachment_blobs(proj: &Projection) -> impl Iterator<Item = (String, String)> + '_ {
    compacted_messages(proj)
        .iter()
        .filter(|m| m.role == Role::User)
        .flat_map(|m| crate::engine::attachments::recorded_attachments(&m.files))
        .map(|a| (a.blob, a.mime))
}

pub(super) fn system_prompt(
    agent: &AgentSpec,
    wd: &Path,
    instructions: Option<&str>,
    init: Option<&str>,
    tools: &[ToolSchema],
    reg: &ToolRegistrySnapshot,
    actions: bool,
) -> String {
    let offered = |n: &str| tools.iter().any(|s| s.name.as_str() == n);
    let lines: Vec<_> = tools
        .iter()
        .filter_map(|s| {
            let n = s.name.as_str();
            reg.prompt_line(n)
                .or_else(|| (n == SKILL).then_some(SKILL_PROMPT))
                .map(|l| (n, l))
        })
        .collect();
    let kernel = if actions {
        crate::core_kernel::kernel::prompt::actions(wd)
    } else {
        crate::core_kernel::kernel::prompt::compose(
            wd,
            offered,
            &lines,
            reg.file_operations_rule(offered),
        )
    };
    [
        Some(kernel.as_str()),
        Some(agent.system_prompt.trim_end()),
        instructions,
        init,
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join("\n\n")
}

pub(super) fn prompt_digests(
    system: &str,
    tools: &[ToolSchema],
) -> Result<(String, String), crate::core_kernel::CoreError> {
    use sha2::{Digest, Sha256};
    let t = serde_json::to_vec(tools)
        .map_err(|e| crate::core_kernel::CoreError::Invalid(format!("tool schemas: {e}")))?;
    Ok((
        format!("{:x}", Sha256::digest(system.as_bytes())),
        format!("{:x}", Sha256::digest(t)),
    ))
}

pub(super) fn reasoning_for_model(
    m: &ModelRef,
    fb: Option<ReasoningEffort>,
) -> Option<ReasoningEffort> {
    match m.as_str().rsplit_once('#') {
        Some((_, v)) => ReasoningEffort::parse(v),
        None => fb,
    }
}

pub(in crate::engine::engine) fn tool_visible_by_outcome(
    schema: &str,
    canon: &str,
    out: &ToolVisibilityOutcome,
) -> bool {
    match out {
        ToolVisibilityOutcome::Preserve => true,
        ToolVisibilityOutcome::Hide { tools } => !tools.iter().any(|t| t == schema || t == canon),
        ToolVisibilityOutcome::AllowOnly { tools } => {
            tools.iter().any(|t| t == schema || t == canon)
        }
    }
}

pub(super) fn filtered_tool_schemas(
    res: &CompiledResourceView,
    vis: &ToolVisibilityOutcome,
    code: Option<&CodeTool>,
    model: &ModelRef,
) -> Vec<ToolSchema> {
    let offered: Vec<_> = res
        .tool_schemas()
        .into_iter()
        .filter(|s| {
            let n = s.name.as_str();
            advertise_tool(n, model)
                && res
                    .resolve_tool(n)
                    .is_some_and(|r| tool_visible_by_outcome(n, r.tool.name(), vis))
                && res.advertises(n)
        })
        .collect();
    let Some(code) = code.filter(|c| offered.iter().any(|s| s.name.as_str() == &*c.name)) else {
        return offered;
    };
    let (mut shown, mut names, mut namespaces) = (Vec::new(), Vec::new(), BTreeMap::new());
    for s in offered {
        let n = s.name.as_str();
        match res.resolve_tool(n) {
            Some(r) if n != &*code.name && !r.tool.ends_turn() => {
                if r.is_code_only() {
                    let ns = n.rsplit_once(NAMESPACE_SEPARATOR).map_or(n, |(ns, _)| ns);
                    let desc = r.namespace().and_then(|ns| ns.description.clone());
                    namespaces.insert(ns.to_owned(), desc);
                } else if code.exclusive {
                    names.push(s.name);
                } else {
                    shown.push(s);
                }
            }
            _ => shown.push(s),
        }
    }
    if let Some(tool) = shown.iter_mut().find(|s| s.name.as_str() == &*code.name) {
        let text = &mut tool.description;
        if res.has_tool_permission(ToolPermission::Task) {
            text.push_str(SCRIPT_AGENTS);
        }
        if !names.is_empty() {
            let names: Vec<_> = names.iter().map(|n| n.as_str()).collect();
            let _ = write!(
                text,
                "\n\nThese tools are not offered to you directly; only scripts can call them: {}.",
                names.join(", ")
            );
        }
        if !namespaces.is_empty() {
            text.push_str(
                "\n\nScripts can also call the tools of these namespaces; find them with `tools.search(query, {namespace})`:",
            );
            for (name, desc) in &namespaces {
                let _ = write!(text, "\n- `{name}`");
                if let Some(d) = desc {
                    let _ = write!(text, ": {d}");
                }
            }
        }
    }
    shown
}

pub(super) fn hidden_behind<'a>(
    offered: &[ToolSchema],
    code: Option<&'a CodeTool>,
    name: &str,
    code_only: bool,
) -> Option<&'a str> {
    code.filter(|c| offered.iter().any(|s| s.name.as_str() == &*c.name))
        .filter(|c| (c.exclusive || code_only) && !offered.iter().any(|s| s.name.as_str() == name))
        .map(|c| &*c.name)
}

fn advertise_tool(name: &str, model: &ModelRef) -> bool {
    if name != "apply_patch" {
        return true;
    }
    let id = model
        .as_str()
        .split_once('#')
        .map_or(model.as_str(), |(i, _)| i);
    let n = id
        .rsplit_once('/')
        .map_or(id, |(_, n)| n)
        .to_ascii_lowercase();
    n.starts_with("gpt") || n.contains("codex")
}

pub(super) fn binding_recorded(
    session: SessionId,
    message: MessageId,
    generation: ConfigGeneration,
    (system_sha256, tools_sha256): (String, String),
) -> Event {
    Event::TurnBindingRecorded {
        session,
        message,
        generation,
        system_sha256,
        tools_sha256,
    }
}
