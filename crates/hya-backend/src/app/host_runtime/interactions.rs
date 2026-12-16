use super::{AppHostRuntime, HostControls, bad};
use crate::app::pending::{
    InteractionSnapshot, PendingEvent, PendingReceiver, PermissionReply, PermissionRequestView,
    QuestionRequestView,
};
use crate::tool::host_runtime::{
    HostError, InteractionKind, InteractionReply, InteractionResponse, PendingInteraction,
    PermissionChoice, ports,
};
use hya_domain::domain::projection::INTERACTION_STARTERS_KEY;
use hya_domain::domain::{AgentName, SessionId};
use serde_json::{Value, json};
use std::sync::{Arc, Weak};

fn permission_interaction(v: PermissionRequestView) -> Option<PendingInteraction> {
    Some(PendingInteraction {
        id: v.id,
        session: v.session?,
        kind: InteractionKind::Permission {
            action: v.action,
            resource: v.resource,
            always: v.always,
            tool: v.tool.map(|t| (t.name, t.input)),
            follower_count: v.follower_count,
            group: v.group.map(|g| json!(g)),
        },
    })
}
fn question_interaction(v: QuestionRequestView) -> PendingInteraction {
    PendingInteraction {
        id: v.id,
        session: v.session,
        kind: InteractionKind::Question(json!(v.questions)),
    }
}
fn interaction_observation(snapshot: InteractionSnapshot) -> Option<(SessionId, Value)> {
    match snapshot {
        InteractionSnapshot::Permission(p) => {
            let p = *p;
            let session = p.session?;
            let mut payload = json!({
                "id": p.id, "session": session, "type": "permission",
                "action": p.action, "resource": p.resource, "always": p.always,
                "follower_count": p.follower_count,
            });
            if let Some(tool) = p.tool {
                payload["tool"] = json!(tool.name);
                payload["input"] = tool.input;
            }
            if let Some(group) = p.group {
                payload["group"] = json!(group);
            }
            Some((session, payload))
        }
        InteractionSnapshot::Question(q) => Some((
            q.session,
            json!({
                "id": q.id, "session": q.session, "type": "question",
                "questions": q.questions, "follower_count": 0,
            }),
        )),
    }
}

impl AppHostRuntime {
    pub(crate) fn attach_interactions(
        self: &Arc<Self>,
        controls: &HostControls,
        handlers: &crate::app::tasks::TaskGroup,
    ) {
        if self.interactions.set(controls.clone()).is_err() {
            return;
        }
        for rx in [
            controls.permissions.subscribe(),
            controls.questions.subscribe(),
        ] {
            handlers.spawn(Self::observe_interactions(Arc::downgrade(self), rx));
        }
    }

    async fn observe_interactions(host: Weak<Self>, mut rx: PendingReceiver) {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            let (point, snapshot) = match rx.recv().await.map(Arc::unwrap_or_clone) {
                Ok(PendingEvent::PermissionRequested(v)) => (
                    "interaction.requested",
                    InteractionSnapshot::Permission(Box::new(v)),
                ),
                Ok(PendingEvent::QuestionRequested(v)) => {
                    ("interaction.requested", InteractionSnapshot::Question(v))
                }
                Ok(PendingEvent::Resolved {
                    snapshot: Some(v), ..
                }) => ("interaction.resolved", v),
                Ok(_) => continue,
                Err(RecvError::Lagged(dropped)) => {
                    tracing::warn!(dropped, "interaction observation receiver lagged");
                    continue;
                }
                Err(RecvError::Closed) => break,
            };
            let Some(host) = host.upgrade() else {
                break;
            };
            if let Some((session, payload)) = interaction_observation(snapshot)
                && let Ok(engine) = host.engine()
            {
                engine
                    .observe_pending_interaction(session, point, &payload)
                    .await;
            }
        }
    }

    pub(in crate::app) async fn interaction_scope(
        &self,
        bundle: &str,
        session: SessionId,
    ) -> Option<Option<AgentName>> {
        let engine = self.engine().ok()?;
        let mut seen = std::collections::HashSet::new();
        let mut current = Some(session);
        let mut active_agent = None;
        while let Some(id) = current.filter(|id| seen.insert(*id)) {
            let meta = ports::SessionRead::session_metadata(self, id)
                .await
                .ok()
                .flatten()?;
            if id == session {
                active_agent.clone_from(&meta.agent);
            }
            if meta
                .metadata
                .get(INTERACTION_STARTERS_KEY)
                .and_then(Value::as_array)
                .is_some_and(|starters| starters.iter().any(|b| b.as_str() == Some(bundle)))
            {
                return Some(active_agent);
            }
            if let Some(agent) = meta.agent.as_ref()
                && let Ok(binding) = engine.acquire_session_catalog(id).await
                && binding
                    .resolve_agent(agent.as_str())
                    .is_some_and(|d| d.origin.bundle_id() == Some(bundle))
            {
                return Some(active_agent);
            }
            current = meta.parent;
        }
        None
    }
}

impl ports::Interactions for AppHostRuntime {
    host_on! { self;
        list_interactions(bundle: &'a str, session: Option<SessionId>) -> Vec<PendingInteraction> {
            let Some(queues) = self.interactions.get() else { return Ok(Vec::new()); };
            let all = queues.permissions.list().await.into_iter().filter_map(permission_interaction)
                .chain(queues.questions.list().await.into_iter().map(question_interaction));
            let mut visible = Vec::new();
            let mut scopes = std::collections::HashMap::new();
            for interaction in all {
                let id = interaction.session;
                if session.is_some_and(|s| s != id) { continue; }
                let allowed = match scopes.get(&id) { Some(allowed) => *allowed, None => {
                    let allowed = self.interaction_scope(bundle, id).await.is_some();
                    scopes.insert(id, allowed);
                    allowed
                } };
                if allowed { visible.push(interaction); }
            }
            Ok(visible)
        }
        respond_interaction(bundle: &'a str, request: InteractionResponse) -> () {
            use InteractionReply as Reply;
            let queues = self.interactions.get().ok_or_else(|| HostError::Unavailable("pending interactions unavailable".into()))?;
            let not_found = || HostError::NotFound("pending interaction".into());
            let reply = request.reply.ok_or_else(|| bad("missing interaction reply"))?;
            let session = match reply {
                Reply::Permission { .. } => queues.permissions.session_for(&request.id).await,
                Reply::Question { .. } => queues.questions.session_for(&request.id).await,
            }.ok_or_else(not_found)?;
            self.interaction_scope(bundle, session).await.ok_or_else(not_found)?;
            let taken = match reply {
                Reply::Permission { choice, feedback } => {
                    let reply = match choice {
                        PermissionChoice::Once => PermissionReply::Once,
                        PermissionChoice::Always => PermissionReply::Always,
                        PermissionChoice::Reject => PermissionReply::Reject,
                        PermissionChoice::Invalid => return Err(bad("expected once, always or reject")),
                    };
                    let taken = queues.permissions.reply(session, &request.id, reply, feedback, queues.rules.as_deref()).await
                        .map_err(|e| bad(e.message))?;
                    if taken && matches!(reply, PermissionReply::Always) && queues.rules.is_some() {
                        queues.metadata_epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                        crate::app::control::publish_catalog_updated(&queues.catalog_updates, None);
                    }
                    Ok(taken)
                }
                Reply::Question { rejected: true, answers } => {
                    if !answers.is_empty() { return Err(bad("a rejected question cannot contain answers")); }
                    queues.questions.reject(session, &request.id).await
                }
                Reply::Question { answers, .. } => queues.questions.reply(session, &request.id, answers).await,
            }.map_err(|e| bad(e.message))?;
            if !taken { return Err(not_found()); }
            Ok(())
        }
    }
}
