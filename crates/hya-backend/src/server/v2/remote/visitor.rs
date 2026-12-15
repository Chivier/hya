//! Every visitor operation starts here, including the gRPC binding's unary
//! requests. Scope is resolved on the host; unrecognised operations are denied.
use super::{Principal, denied, failure, manager};
use crate::server::{
    ServerState, SharedState,
    v2::{self, Json, QMap, V2Error, catalog, convert, core, extra, parse_session, query_request},
};
use axum::{
    extract::{FromRequest, Path, Query, Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use hya_api::v2::{self as pb, remote_scope::Resource};
use serde::de::DeserializeOwned;
use std::collections::HashSet;

mod events;
pub(in crate::server::v2) mod sandbox;
pub(in crate::server::v2) use events::frames;

fn missing() -> V2Error {
    V2Error::not_found("resource not found")
}

enum Scope {
    Sessions(HashSet<String>),
    Project(String),
}
impl Scope {
    async fn load(st: &ServerState, p: &Principal) -> Result<Self, V2Error> {
        if !p.valid() || p.owner() {
            return Err(denied());
        }
        let resource = p
            .grant
            .scope
            .as_ref()
            .and_then(|s| s.resource.as_ref())
            .ok_or_else(denied)?;
        match resource {
            Resource::ProjectId(id) => Ok(Self::Project(id.clone())),
            Resource::SessionId(id) => {
                let mut ids: HashSet<_> = manager(st)?
                    .forks(p)
                    .await
                    .map_err(|_| denied())?
                    .into_iter()
                    .collect();
                ids.insert(id.clone());
                Ok(Self::Sessions(ids))
            }
        }
    }
    async fn check(&self, st: &ServerState, id: &str) -> Result<(), V2Error> {
        let sid = parse_session(id).map_err(|_| missing())?;
        if sid.to_string() != id {
            return Err(missing());
        }
        match self {
            Self::Sessions(ids) => {
                if !ids.contains(id) {
                    return Err(missing());
                }
                st.require_session(sid).await.map_err(|_| missing())?;
            }
            Self::Project(project) => {
                let proj = st.require_proj_core(sid).await.map_err(|_| missing())?;
                if proj.session.project != Some(v2::parse_project(project)?) {
                    return Err(missing());
                }
            }
        }
        Ok(())
    }
    fn project(&self) -> Option<&str> {
        match self {
            Self::Project(p) => Some(p),
            Self::Sessions(_) => None,
        }
    }
    fn redact(&self, s: &mut pb::SessionInfo) {
        s.extensions = None;
        s.additional_roots.clear();
        s.instructions = None;
        s.total_cost = s.own_cost;
        s.pinned_server_instance.clear();
        s.forked_from = None;
        if let Self::Sessions(ids) = self {
            if !ids.contains(&s.parent) {
                s.parent.clear();
            }
            s.project_id.clear();
        }
    }
    async fn info(&self, st: &ServerState, id: &str) -> Result<pb::SessionInfo, V2Error> {
        self.check(st, id).await?;
        let mut s = core::get_session_info(st, id).await?;
        self.redact(&mut s);
        Ok(s)
    }
    async fn list(
        &self,
        st: &ServerState,
        mut r: pb::ListSessionsRequest,
    ) -> Result<pb::ListSessionsResponse, V2Error> {
        if !r.parent.is_empty() {
            self.check(st, &r.parent).await?;
        }
        if !r.project_id.is_empty() && self.project() != Some(r.project_id.as_str()) {
            return Err(missing());
        }
        let ids = match self {
            Self::Project(project) => {
                r.project_id.clone_from(project);
                None
            }
            Self::Sessions(ids) => Some(ids),
        };
        let mut result = core::list_sessions_filtered(st, r, ids).await?;
        for s in &mut result.sessions {
            self.redact(s);
        }
        Ok(result)
    }
    async fn projects(&self, st: &SharedState) -> Result<Vec<pb::ProjectInfo>, V2Error> {
        match self.project() {
            Some(id) => Ok(vec![
                core::get_project(State(st.clone()), Path(id.to_owned()))
                    .await?
                    .0,
            ]),
            None => Ok(vec![]),
        }
    }
    async fn hydrate(
        &self,
        st: &SharedState,
        p: &Principal,
        r: pb::HydrateTuiRequest,
    ) -> Result<pb::HydrateTuiResponse, V2Error> {
        let sessions = self
            .list(
                st,
                pb::ListSessionsRequest {
                    page: Some(pb::PageRequest {
                        limit: 500,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await?
            .sessions;
        let projects = self.projects(st).await?;
        let selected = [&r.session, &r.resume_session]
            .into_iter()
            .find(|s| !s.is_empty());
        let initial = match selected {
            Some(id) => Some(self.info(st, id).await?),
            None => match p.grant.scope.as_ref().and_then(|s| s.resource.as_ref()) {
                Some(Resource::SessionId(id)) => self
                    .info(st, id)
                    .await
                    .ok()
                    .or_else(|| sessions.first().cloned()),
                _ => sessions.first().cloned(),
            },
        };
        let mut loc = core::location_info(st, None);
        loc.drain_url.clear();
        loc.replacement_url.clear();
        loc.pid = 0;
        loc.directory = initial
            .as_ref()
            .map(|s| s.workdir.clone())
            .or_else(|| projects.first()?.roots.first().cloned())
            .unwrap_or_default();
        let models = catalog::model_rows(&st.engine.provider_catalog_snapshot());
        let agents = if loc.directory.is_empty() {
            vec![]
        } else {
            let place = v2::catalog_scope(st, &loc.directory)
                .await?
                .with_trust(st)
                .await?;
            catalog::agent_rows(st, &place).await?
        };
        let bootstrap = pb::Bootstrap {
            location: Some(loc.clone()),
            models,
            agents,
            ..Default::default()
        };
        let mut out = pb::HydrateTuiResponse {
            remote_visitor: true,
            trusted: true,
            location: Some(loc),
            active_project: projects.first().cloned(),
            projects,
            sessions,
            bootstrap: Some(bootstrap),
            initial_session_resumed: initial.is_some(),
            ..Default::default()
        };
        if let Some(s) = initial {
            let msgs = extra::list_messages_resp(
                st,
                pb::ListMessagesRequest {
                    session: s.id.clone(),
                    tail: if r.tail_messages == 0 {
                        50
                    } else {
                        r.tail_messages
                    },
                    ..Default::default()
                },
            )
            .await?;
            let page = msgs.page.unwrap_or_default();
            out.initial_messages = msgs.messages;
            out.has_older_messages = page.has_more;
            out.older_messages_cursor = page.next_cursor;
            out.initial_todos = Some(
                extra::get_session_todo(State(st.clone()), Path(s.id.clone()))
                    .await?
                    .0,
            );
            out.initial_session = Some(s);
        }
        Ok(out)
    }
}

async fn body<T: DeserializeOwned>(st: &ServerState, req: Request) -> Result<T, V2Error> {
    Json::<T>::from_request(req, st)
        .await
        .map(|j| j.0)
        .map_err(|_| V2Error::invalid_argument("invalid request body"))
}
fn query(req: &Request) -> Result<QMap, V2Error> {
    Query::<QMap>::try_from_uri(req.uri())
        .map(|q| q.0)
        .map_err(|_| V2Error::invalid_argument("invalid query"))
}
pub(in crate::server::v2) async fn authorize_session(
    st: &ServerState,
    p: &Principal,
    id: &str,
) -> Result<(), V2Error> {
    Scope::load(st, p).await?.check(st, id).await
}
pub(in crate::server::v2) async fn authorize_pty(
    st: &ServerState,
    p: &Principal,
    id: &str,
    ticket: Option<&str>,
) -> Result<(), V2Error> {
    let scope = Scope::load(st, p).await?;
    let sid = st
        .pty
        .visitor_session(id, p, ticket)
        .await
        .ok_or_else(missing)?;
    scope.check(st, &sid).await
}
pub(super) async fn dispatch(
    st: &SharedState,
    p: Principal,
    req: Request,
    next: Next,
) -> Result<Response, V2Error> {
    let scope = Scope::load(st, &p).await?;
    let uri = req.uri().clone();
    let parts = uri.path().split('/').collect::<Vec<_>>();
    let ["", "v2", route @ ..] = parts.as_slice() else {
        return Err(denied());
    };
    let method = req.method().clone();
    let method = method.as_str();
    let state = State(st.clone());
    match (method, route) {
        ("GET", ["pty", "shells"]) if p.grant.allow_shell => {
            return Ok(Json(pb::ListShellsResponse {
                shells: vec!["/bin/bash".into()],
            })
            .into_response());
        }
        ("POST", ["pty"]) if p.grant.allow_shell => {
            let r: pb::CreatePtyRequest = body(st, req).await?;
            let id = if r.session.is_empty() {
                match p.grant.scope.as_ref().and_then(|s| s.resource.as_ref()) {
                    Some(Resource::SessionId(id)) => id.clone(),
                    _ => return Err(denied()),
                }
            } else {
                r.session
            };
            scope.check(st, &id).await?;
            let wd = core::session_workdir(st, parse_session(&id)?).await?;
            if !matches!(r.shell.as_str(), "" | "bash" | "/bin/bash")
                || !r.env.is_empty()
                || [&r.directory, &r.cwd]
                    .iter()
                    .any(|s| !s.is_empty() && std::path::Path::new(s) != wd)
            {
                return Err(denied());
            }
            return Ok(extra::visitor_pty(st.clone(), id, wd, &p)
                .await?
                .into_response());
        }
        ("GET" | "PUT" | "DELETE", ["pty", id])
        | ("POST", ["pty", id, "connect-token"])
        | ("GET", ["pty", id, "connect"])
            if p.grant.allow_shell =>
        {
            authorize_pty(st, &p, id, None).await?;
            return Ok(next.run(req).await);
        }
        ("GET", ["health"]) => return Ok(next.run(req).await),
        ("GET", ["interactions"]) => {
            let r: pb::ListInteractionsRequest = query_request(&[], &query(&req)?)?;
            if !r.session.is_empty() {
                scope.check(st, &r.session).await?;
            }
            let mut visible = vec![];
            if matches!(
                r.r#type(),
                pb::InteractionType::Question | pb::InteractionType::Unspecified
            ) {
                for q in st.controls.questions.list().await {
                    let id = q.session.to_string();
                    if (r.session.is_empty() || r.session == id)
                        && scope.check(st, &id).await.is_ok()
                    {
                        visible.push(pb::Interaction::from(q));
                    }
                }
            }
            let (interactions, page) = v2::paginate(visible, &r.page)?;
            return Ok(Json(pb::ListInteractionsResponse {
                interactions,
                page: Some(page),
            })
            .into_response());
        }
        ("POST", ["interactions", id, "respond"]) => {
            use pb::respond_interaction_request::Response as R;
            let r: pb::RespondInteractionRequest = body(st, req).await?;
            if !matches!(&r.response, Some(R::Question(_) | R::QuestionBatch(_))) {
                return Err(denied());
            }
            let sid = st
                .controls
                .questions
                .session_for(id)
                .await
                .ok_or_else(missing)?;
            scope.check(st, &sid.to_string()).await?;
            return Ok(extra::respond_local_interaction(st, (*id).to_owned(), &r)
                .await?
                .into_response());
        }
        ("GET", ["sessions"]) => {
            let r = query_request(&[], &query(&req)?)?;
            return Ok(Json(scope.list(st, r).await?).into_response());
        }
        ("POST", ["sessions"]) => {
            let project = scope.project().ok_or_else(denied)?;
            let mut r: pb::CreateSessionRequest = body(st, req).await?;
            if !r.parent.is_empty()
                || !r.additional_roots.is_empty()
                || r.instructions.is_some()
                || r.initialize
                || (!r.project_id.is_empty() && r.project_id != project)
                || r.kind() == pb::SessionKind::Temporary
            {
                return Err(denied());
            }
            r.project_id = project.into();
            let Json(mut out) = core::create_session(state, Json(r)).await?;
            if let Some(s) = out.session.as_mut() {
                scope.redact(s);
            }
            return Ok(Json(out).into_response());
        }
        ("GET", ["projects"]) => {
            let r: pb::ListProjectsRequest = query_request(&[], &query(&req)?)?;
            let (projects, page) = v2::paginate(scope.projects(st).await?, &r.page)?;
            return Ok(Json(pb::ListProjectsResponse {
                projects,
                page: Some(page),
            })
            .into_response());
        }
        ("GET", ["projects", id]) if !matches!(*id, "trust" | "current" | "resolve") => {
            if scope.project() != Some(*id) {
                return Err(missing());
            }
            return Ok(next.run(req).await);
        }
        ("POST", ["tui-hydrate"]) => {
            return Ok(Json(scope.hydrate(st, &p, body(st, req).await?).await?).into_response());
        }
        ("GET", ["bootstrap" | "location" | "models" | "agents"]) => {
            let h = scope.hydrate(st, &p, Default::default()).await?;
            let b = h.bootstrap.unwrap_or_default();
            return Ok(match route[0] {
                "location" => Json(h.location.unwrap_or_default()).into_response(),
                "models" => Json(pb::ListModelsResponse {
                    models: b.models,
                    ..Default::default()
                })
                .into_response(),
                "agents" => Json(pb::ListAgentsResponse {
                    agents: b.agents,
                    ..Default::default()
                })
                .into_response(),
                _ => Json(b).into_response(),
            });
        }
        ("GET", ["events", "stream"]) => {
            let r: pb::StreamGlobalEventsRequest = query_request(&[], &query(&req)?)?;
            return events::sse(st, p, None, r.since_seq, r.interactions_only).await;
        }
        _ => {}
    }
    let ["sessions", id, tail @ ..] = route else {
        return Err(denied());
    };
    let id = *id;
    scope.check(st, id).await?;
    let path = Path(id.to_owned());
    match (method, tail) {
        ("GET", []) => Ok(Json(scope.info(st, id).await?).into_response()),
        ("GET", ["messages"] | ["messages", _] | ["todo"] | ["turns", _])
        | ("POST", ["turns", _, "wait" | "cancel"])
        | ("DELETE", ["messages", _, "parts", _]) => Ok(next.run(req).await),
        ("DELETE", []) => {
            if !st
                .store()
                .list_child_sessions(parse_session(id)?)
                .await?
                .is_empty()
            {
                return Err(denied());
            }
            Ok(next.run(req).await)
        }
        ("POST", ["turns"]) => {
            use pb::create_turn_request::Kind;
            let sid = parse_session(id)?;
            // A predecessor only accepts local requests. Never forward the
            // guest's work without its authenticated execution context.
            if st.draining_peers.peer_for_session(sid).is_some() || st.is_draining() {
                return Err(V2Error::unavailable(
                    "reconnect when the workstation has restarted",
                ));
            }
            let mut turn: pb::CreateTurnRequest = body(st, req).await?;
            match turn.kind.take() {
                Some(Kind::Prompt(prompt)) => turn.kind = Some(Kind::Prompt(prompt)),
                Some(Kind::Shell(cmd))
                    if p.grant.allow_bash && cmd.agent.is_empty() && cmd.model.is_none() =>
                {
                    turn.kind = Some(Kind::Shell(cmd));
                }
                // Accept already-rendered prompts only. Expanding an arbitrary
                // command on the workstation could invoke a plugin or hook.
                Some(Kind::Command(cmd)) if !cmd.text.is_empty() && cmd.model.is_empty() => {
                    turn.kind = Some(Kind::Prompt(pb::PromptTurn {
                        text: cmd.text,
                        ..Default::default()
                    }));
                }
                _ => return Err(denied()),
            }
            turn.session = id.to_owned();
            let wd = core::session_workdir(st, sid).await?;
            let tools = sandbox::tools(
                wd,
                p.cancel.clone(),
                p.grant.allow_bash,
                scope.project().is_some() || p.grant.allow_bash,
            );
            // Keep the capability-limited engine local to this visitor.
            let mut restricted = (**st).clone();
            restricted.engine = std::sync::Arc::new(st.engine.for_visitor(tools, p.cancel));
            Ok(
                core::create_turn(State(std::sync::Arc::new(restricted)), path, Json(turn))
                    .await?
                    .into_response(),
            )
        }
        ("PATCH", []) => {
            let r: pb::UpdateSessionRequest = body(st, req).await?;
            if r.permission_mode.is_some()
                || r.instructions.is_some()
                || r.additional_roots.is_some()
                || r.background.is_some()
            {
                return Err(denied());
            }
            let Json(mut s) = core::update_session(state, path, Json(r)).await?;
            scope.redact(&mut s);
            Ok(Json(s).into_response())
        }
        ("POST", ["fork"]) => {
            let r = body(st, req).await?;
            let Json(mut out) = core::fork_session(state, path, Json(r)).await?;
            let target = out.session.as_mut().ok_or_else(missing)?;
            if matches!(scope, Scope::Sessions(_)) {
                manager(st)?
                    .include_fork(&p, target.id.clone())
                    .await
                    .map_err(failure)?;
            }
            scope.redact(target);
            Ok(Json(out).into_response())
        }
        ("GET", ["events"]) => {
            let r: pb::ListEventsRequest = query_request(&[("session", id)], &query(&req)?)?;
            if r.include_raw {
                return Err(denied());
            }
            let mut result = convert::list_events_resp(st, r).await?;
            result.events.retain_mut(events::sanitize);
            Ok(Json(result).into_response())
        }
        ("GET", ["events", "stream"]) => {
            let r: pb::StreamSessionEventsRequest =
                query_request(&[("session", id)], &query(&req)?)?;
            if r.include_descendants {
                return Err(denied());
            }
            events::sse(st, p, Some(id.into()), r.since_seq, false).await
        }
        _ => Err(denied()),
    }
}
