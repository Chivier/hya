use super::*;

/// Decode a complete agent descriptor.
pub fn decode_agent(a: h::AgentDescriptor) -> Result<p::bundle::PreparedAgent> {
    let (pol, res) = (
        required(a.model_policy, "agent model policy")?,
        required(a.resources, "agent resources")?,
    );
    Ok(p::bundle::PreparedAgent {
        id: a.name.into(),
        description: a.description,
        role: decode_agent_role(a.role)?,
        handoff: decode_handoff_policy(a.handoff)?,
        color: a.color,
        prompt: a.system,
        prompt_source: a.prompt_source.map(utf8).transpose()?,
        prompt_digest: a.prompt_digest,
        model_policy: p::bundle::ModelPolicy {
            model: pol.model,
            category: pol.category,
            reasoning: pol.reasoning,
        },
        workdir: a.workdir.map(utf8).transpose()?,
        resource_view: p::bundle::ResourceView {
            allow: res.allow,
            deny: res.deny,
            aliases: res.aliases.into_iter().collect(),
            namespace: res.namespace,
        },
        can_spawn: a.can_spawn.into_iter().map(Into::into).collect(),
        private: a.private,
        advertise: a.advertise,
        hook_refs: a.hook_refs,
    })
}

/// Decode a bounded projection view.
pub fn decode_projection<M>(
    pkt: &Packet<M, impl CodecAttachment>,
    view: h::ProjectionView,
    enc: w::Encoding,
) -> Result<p::Projection> {
    decode_projection_atts(&pkt.attachments, view, enc)
}

fn decode_projection_atts(
    atts: &[impl CodecAttachment],
    view: h::ProjectionView,
    enc: w::Encoding,
) -> Result<p::Projection> {
    let mut s = p::SessionProjection {
        kind: nz(view.session_kind, decode_session_kind)?.unwrap_or_default(),
        permission_mode: view.permission_mode,
        initial_context: view.initial_context,
        ephemeral: view.ephemeral,
        forked_from: WireField::from_wire(atts, view.forked_from)?,
        forked_before: WireField::from_wire(atts, view.forked_before)?,
        file_revision: view.file_revision,
        agent_model_overrides: view
            .agent_model_overrides
            .into_iter()
            .map(|(k, v)| (k, model_ref(&v)))
            .collect(),
        ..Default::default()
    };
    if let Some(m) = view.session {
        s.id = Some(parse(&m.session)?);
        s.parent = WireField::from_wire(atts, m.parent)?;
        s.agent = m.agent.map(Into::into);
        s.model = m.model.as_ref().map(model_ref);
        s.workdir = m.workdir.map(utf8).transpose()?;
        s.project = WireField::from_wire(atts, m.project)?;
        (s.title, s.metadata, s.archived) = (
            m.title,
            decode_body_atts(atts, &m.metadata)?,
            m.archived.then(|| 0.into()),
        );
    }
    for f in Vec::<p::event::FileStamp>::from_wire(atts, view.files)? {
        s.files.insert(f.path.clone(), f);
    }
    if let Some(t) = view.todos {
        (s.todo_last_id, s.todos) = (t.last_id, Some(WireField::from_wire(atts, t.items)?));
    }
    for row in view.usage {
        let (m, purp, u) = (
            model_ref(&required(row.model, "serving model")?),
            decode_purpose(row.purpose)?,
            required(row.usage, "usage totals")?,
        );
        let t = p::UsageTotals {
            input: u.input,
            output: u.output,
            cache_read: u.cache_read,
            cache_write: u.cache_write,
            reasoning: u.reasoning,
            reasoning_unknown_output: u.reasoning_unknown_output,
            rounds: u.calls,
        };
        s.usage.by_model.entry(m).or_default().merge(&t);
        s.usage.by_purpose.entry(purp).or_default().merge(&t);
    }
    s.messages = view
        .messages
        .into_iter()
        .map(|r| projected_message(atts, r, enc))
        .collect::<Result<_>>()?;
    let extensions = view
        .extensions
        .into_iter()
        .map(|r| Ok((r.bundle, body_atts(atts, &r.value)?)))
        .collect::<Result<_>>()?;
    Ok(p::Projection {
        session: p::SessionProjection {
            cost: decode_recorded_cost(view.cost)?,
            ..s
        },
        extensions,
        last_seq: view.through_seq,
    })
}

fn decode_recorded_cost(cost: Option<h::RecordedCost>) -> Result<p::CostTotal> {
    cost.map_or(Ok(p::CostTotal::default()), |cost| {
        Ok(p::CostTotal {
            amount: cost.amount.map(cost_amount).transpose()?,
            partial: cost.partial,
        })
    })
}

fn projected_message(
    atts: &[impl CodecAttachment],
    row: h::ProjectedMessage,
    enc: w::Encoding,
) -> Result<p::MessageProjection> {
    let msg = match (row.message, row.message_body) {
        (Some(m), None) => m,
        (None, Some(r)) => {
            let (media, bytes) = get_att(atts, &r)?;
            if media
                != if enc == w::Encoding::Protojson {
                    MEDIA_JSON
                } else {
                    MEDIA_OPAQUE
                }
            {
                return Err(invalid(
                    "projected message media does not match call encoding",
                ));
            }
            crate::rpc::decode_message(bytes, enc as u32)?
        }
        _ => return Err(invalid("expected one projected message body")),
    };
    let h = decode_head(&msg)?;
    let mut parts = Vec::with_capacity(msg.parts.len());
    for pt in &msg.parts {
        match decode_part(atts, pt, true)? {
            WirePart::Text(id, text) => parts.push(p::PartProjection::Text { id, text }),
            WirePart::Reasoning(id, text, reason, provider_data) => {
                parts.push(p::PartProjection::Reasoning {
                    id,
                    text,
                    reason,
                    provider_data,
                })
            }
            WirePart::Tool(id, call, name, state, eviction_notice, provider_data) => {
                parts.push(p::PartProjection::Tool {
                    id,
                    call,
                    name,
                    state,
                    eviction_notice,
                    provider_data,
                })
            }
            WirePart::Media(..) => {}
        }
    }
    let step_starts: Vec<_> = row
        .step_starts
        .into_iter()
        .map(|i| usize::try_from(i).map_err(|_| invalid("invalid step offset")))
        .collect::<Result<_>>()?;
    if !step_starts.is_sorted() || step_starts.last().is_some_and(|&i| i > parts.len()) {
        return Err(invalid("invalid projected step boundaries"));
    }
    Ok(p::MessageProjection {
        id: h.id,
        role: h.role,
        agent: h.agent,
        model: h.model,
        finish: h.finish,
        tokens: h.tokens,
        step_starts,
        last_step_start: h.last_step_start,
        time_created: row.created_millis,
        time_updated: row.updated_millis,
        config_generation: row.config_generation.map(p::ConfigGeneration::from_raw),
        cause: nz(row.finish_cause, decode_cause)?,
        usage: None,
        cost: decode_recorded_cost(row.cost)?,
        context_seq: 0,
        files: WireField::from_wire(atts, row.files)?,
        agents: WireField::from_wire(atts, row.agents)?,
        parts,
        folded_parts: row.folded_parts as usize,
        file_changes: row
            .file_changes
            .into_iter()
            .map(|r| {
                let f = required(r.file, "file change")?;
                Ok(p::FileChangeRecord {
                    call: WireField::from_wire(atts, r.call_id)?,
                    path: utf8(f.path)?,
                    before: WireField::from_wire(atts, f.before)?,
                    observed: f.observed,
                    pinned: f.pinned,
                })
            })
            .collect::<Result<_>>()?,
        error: row.error.map(|e| p::MessageError {
            code: e.detail.map_or_else(|| e.code.to_string(), |d| d.reason),
            message: e.message,
        }),
    })
}
