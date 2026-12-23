//! Projection fields shared by session queries and stream events.
//! Add volatile fields such as busy state and descendant costs after cache lookup.
use super::session_content::{is_temp_chat, message_text};
use hya_api::{json::to_struct, protobuf::Timestamp, v2 as pb};
use hya_domain::domain::{CostTotal, FileRestore, FileState, Projection, SessionKind};
use serde_json::Value as J;

fn opt_str<T: ToString>(v: Option<&T>) -> String {
    v.map(ToString::to_string).unwrap_or_default()
}
pub fn model_ref(reference: &str) -> Option<pb::ModelRef> {
    let (provider, rest) = reference.split_once('/')?;
    let (model, variant) = rest.split_once('#').map_or((rest, ""), |(m, v)| (m, v));
    Some(pb::ModelRef {
        provider_id: provider.into(),
        model_id: model.into(),
        variant: variant.into(),
    })
}

pub(crate) fn session_cost(cost: CostTotal) -> Option<pb::SessionCost> {
    cost.amount.map(|amount| pb::SessionCost {
        amount,
        partial: cost.partial,
    })
}

pub(crate) fn session_info(proj: &Projection, started_ms: i64, updated_ms: i64) -> pb::SessionInfo {
    let s = &proj.session;
    let exts = (!proj.extensions.is_empty()).then(|| {
        to_struct(J::Object(
            proj.extensions
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ))
    });
    let usage = (!s.usage.is_empty()).then(|| {
        let t = s.usage.total();
        pb::TokenUsage {
            input: t.input,
            output: t.output,
            reasoning: t.reasoning,
            cache_read: t.cache_read,
            cache_write: t.cache_write,
            reasoning_unknown: t.reasoning_unknown_output > 0,
        }
    });
    let forked_from = s.forked_from.map(|src| pb::ForkSource {
        session: src.to_string(),
        message_id: opt_str(s.forked_before.as_ref()),
    });
    let revert = s.revert.as_ref().map(|r| pb::SessionRevert {
        message_id: r.message.to_string(),
        text: r
            .hidden
            .first()
            .map(|m| message_text(&m.parts))
            .unwrap_or_default(),
        hidden_messages: u32::try_from(r.hidden.len()).unwrap_or(u32::MAX),
        files: r.files.iter().map(|f| reverted_file(f, false)).collect(),
    });
    pb::SessionInfo {
        id: opt_str(s.id.as_ref()),
        parent: opt_str(s.parent.as_ref()),
        title: s.title.clone().unwrap_or_default(),
        agent: opt_str(s.agent.as_ref()),
        model: s.model.as_ref().and_then(|m| model_ref(&m.to_string())),
        workdir: s.workdir.clone().unwrap_or_default(),
        time_created: timestamp(started_ms),
        time_updated: timestamp(updated_ms),
        last_seq: proj.last_seq,
        extensions: exts,
        usage,
        own_cost: session_cost(s.cost),
        forked_from,
        revert,
        archived: s.is_archived(),
        archived_at: s.archived_at_millis().and_then(timestamp),
        ephemeral: s.ephemeral,
        temp_chat: is_temp_chat(s.metadata.as_ref()),
        project_id: opt_str(s.project.as_ref()),
        kind: match s.kind {
            SessionKind::Project => pb::SessionKind::Project,
            SessionKind::Temporary => pb::SessionKind::Temporary,
        } as i32,
        effort_source: pb::EffortSource::None as i32,
        jobs: background_jobs(s),
        additional_roots: s.additional_roots.clone(),
        instructions: s.instructions.clone(),
        ..Default::default()
    }
}

fn background_jobs(s: &hya_domain::domain::SessionProjection) -> Vec<pb::BackgroundJob> {
    let mut jobs: Vec<pb::BackgroundJob> = s
        .jobs
        .values()
        .map(|j| pb::BackgroundJob {
            id: j.id.clone(),
            command: j.command.clone(),
            cwd: j.cwd.clone(),
            pgid: j.pgid,
            output_path: j.output_path.clone(),
            status: j.reason.map_or("running", |r| r.as_str()).into(),
            exit_code: j.exit_code,
            started_at: timestamp(j.started_ms),
            finished_at: j.finished_ms.and_then(timestamp),
            notified: j.notified,
            tty: j.tty,
            service: j.service,
            notify: j.notify.clone(),
            oom_killed: j.oom_killed,
            signal: j.signal,
            residual_processes: j
                .residual_processes
                .iter()
                .map(|p| pb::ResidualProcess {
                    pid: p.pid,
                    command: p.command.clone(),
                })
                .collect(),
        })
        .collect();
    jobs.sort_by_key(|j| j.started_at.map(|t| (t.seconds, t.nanos)));
    jobs
}

pub fn reverted_file(f: &FileRestore, redo: bool) -> pb::RevertedFile {
    let (action, reason) = match (&f.error, &f.restored) {
        (Some(e), _) => ("failed", e.clone()),
        // A successful redo with no local blob was completed by the workspace driver.
        (None, FileState::Omitted { .. }) if redo && f.saved.restorable() => {
            ("restored", String::new())
        }
        (None, FileState::Omitted { reason, .. }) => ("skipped", reason.clone()),
        (None, r) if *r == f.saved => ("unchanged", String::new()),
        (None, FileState::Absent) => ("deleted", String::new()),
        (None, FileState::Stored { .. }) => ("restored", String::new()),
    };
    pb::RevertedFile {
        path: f.path.clone(),
        action: action.into(),
        reason,
    }
}
pub fn timestamp(ms: i64) -> Option<Timestamp> {
    Some(Timestamp::from_millis(ms))
}
