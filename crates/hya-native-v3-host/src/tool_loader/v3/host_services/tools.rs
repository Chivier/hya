use super::*;
use crate::tool::{NextTool, NextToolError};
use hya_domain::domain::tool_error::{FailureKind, ToolFailure};

impl ToolScope {
    async fn interruptible<T>(&self, call: &Incoming, fut: impl Future<Output = T>) -> Result<T> {
        tokio::select! {
            biased;
            () = self.expired.cancelled() => Err(STATUS_CANCELLED.into()),
            () = self.ctx.cancel.cancelled() => Err(STATUS_CANCELLED.into()),
            () = call.cancelled() => Err(STATUS_CANCELLED.into()),
            res = fut => Ok(res),
        }
    }
    async fn perm(&self, call: &Incoming, act: Action, res: Resource) -> Result<()> {
        self.interruptible(call, self.ctx.permission.assert(act, res))
            .await?
            .map_err(perm_err)
    }
    async fn authorize_path(&self, call: &Incoming, p: &Path, action: Action) -> Result<()> {
        let ws = ProjectScope::for_ctx(&self.ctx);
        self.interruptible(
            call,
            ws.authorize(&self.ctx.permission, p, |w| w.outside_dir_pattern(p)),
        )
        .await?
        .map_err(perm_err)?;
        self.perm(
            call,
            action,
            Resource::Path(p.to_string_lossy().into_owned()),
        )
        .await
    }
    async fn extend_targets(
        &self,
        call: &Incoming,
        targets: Vec<String>,
        write: bool,
    ) -> Result<()> {
        let ext = self.extend.as_ref().ok_or(STATUS_FAILED_PRECONDITION)?;
        self.interruptible(call, ext(targets, write))
            .await?
            .map_err(|e| match e {
                ToolError::Cancelled => STATUS_CANCELLED.into(),
                _ => error(STATUS_FAILED_PRECONDITION, e.to_string()),
            })
    }
    async fn maybe_extend(&self, call: &Incoming, target: String, write: bool) -> Result<()> {
        if self.extend.is_some() {
            self.extend_targets(call, vec![target], write).await?;
        }
        Ok(())
    }
    /// Serve `InvokeNext` for the tool call that owns this scope.
    pub(in crate::tool_loader::v3) async fn call_next(
        &self,
        call: &Incoming,
        caller: &str,
        instance: u64,
        input: Value,
    ) -> Result<NextTool> {
        let _active = self.active()?;
        // The lower layer may need the slot that this waiting call holds.
        super::super::rpc::lock(&self.permit).take();
        self.interruptible(call, self.ctx.nested.call_next(caller, instance, input))
            .await?
            .map_err(|e| {
                let code = match &e {
                    NextToolError::NotMounted => STATUS_FAILED_PRECONDITION,
                    NextToolError::Bottom { .. } => STATUS_NOT_FOUND,
                    NextToolError::Unhandled { .. } => STATUS_UNIMPLEMENTED,
                    NextToolError::AboveCeiling { .. } => STATUS_PERMISSION_DENIED,
                    NextToolError::Tool(e) => failure_status(&e.failure()),
                };
                error(code, e.to_string())
            })
    }

    async fn nested<M, O>(
        &self,
        call: &Incoming,
        req: &mut Request<M>,
        input: w::ToolInvocation,
        reply: &mut Request<O>,
    ) -> Result<w::ToolResult> {
        if !self
            .ctx
            .nested
            .list()
            .iter()
            .any(|s| s.name.as_str() == input.tool)
        {
            return Err(err(
                STATUS_PERMISSION_DENIED,
                "nested tool is outside the calling view",
            ));
        }
        super::super::rpc::lock(&self.permit).take();
        let args = body(req, &input.arguments)?;
        let out = self
            .interruptible(call, self.ctx.nested.call(&input.tool, args))
            .await?;
        Ok(w::ToolResult {
            outcome: Some(match out {
                Ok(v) => w::tool_result::Outcome::Output(json(reply, &v)?),
                Err(e) => {
                    let failure = e.failure();
                    w::tool_result::Outcome::Error(w::OperationError {
                        code: failure_status(&failure),
                        message: failure.to_string(),
                        detail: Some(w::ErrorDetail {
                            domain: "hya.tool".into(),
                            reason: failure.code().into(),
                            data: Some(json(reply, &failure.value(&input.tool))?),
                            ..Default::default()
                        }),
                    })
                }
            }),
            ..Default::default()
        })
    }
}

fn failure_status(failure: &ToolFailure) -> StatusCode {
    match failure.kind() {
        FailureKind::Cancelled => STATUS_CANCELLED,
        FailureKind::Input => STATUS_INVALID_ARGUMENT,
        FailureKind::Permission => STATUS_PERMISSION_DENIED,
        FailureKind::Overloaded => STATUS_RESOURCE_EXHAUSTED,
        FailureKind::Conflict => STATUS_FAILED_PRECONDITION,
        FailureKind::Timeout => STATUS_DEADLINE_EXCEEDED,
        _ => STATUS_INTERNAL,
    }
}

macro_rules! effect_arms {
    ($call:ident, $scope:ident, $req:ident, $reply:ident, $ctx:ident, $eff:expr; $($pat:pat => $arm:expr),* $(,)?) => {{
        use h::{effect_completion::Outcome as O, tool_effect::Effect as E};
        Ok(match required($eff, "tool effect")? { $($pat => $arm),* })
    }};
}

async fn apply_effect(
    call: &Incoming,
    scope: &ToolScope,
    req: &mut Request<h::ApplyEffectsRequest>,
    reply: &mut Request<h::ApplyEffectsResponse>,
    effect: Option<h::tool_effect::Effect>,
) -> Result<h::effect_completion::Outcome> {
    let ctx = &scope.ctx;
    effect_arms! { call, scope, req, reply, ctx, effect;
        E::Permission(i) => {
            let (act, res) = (Action::custom(required(i.action, "permission action")?.name), decode_perm_res(i.resource)?);
            let out = if i.interactive { scope.interruptible(call, ctx.permission.assert(act, res)).await? } else { ctx.permission.check_non_interactive(act, &res, None).await };
            let (dec, feedback) = match out {
                Ok(()) => (w::PermissionDecision::AllowOnce, None),
                Err(crate::tool::PermissionError::Denied { feedback, .. }) => (w::PermissionDecision::Reject, feedback),
                Err(e) => return Err(perm_err(e)),
            };
            O::Permission(w::PermissionOutcome { decision: dec as i32, feedback, expires_after: None })
        },
        E::ReserveTargets(i) => {
            if scope.extend.is_none() { return Err(STATUS_FAILED_PRECONDITION.into()); }
            if i.targets.is_empty() { return Err(invalid("reservation requires targets")); }
            let act = if i.write { Action::Edit } else { Action::Read };
            let mut canon = Vec::with_capacity(i.targets.len());
            for t in i.targets {
                let t = if t.contains("://") {
                    scope.perm(call, act.clone(), Resource::Path(t.clone())).await?;
                    t
                } else {
                    let f = crate::tool::project_scope::resolve_path(&crate::tool::path::resolve_file(&ctx.workdir, &t)).map_err(|e| invalid(format!("{e:?}")))?;
                    scope.authorize_path(call, &f, act.clone()).await?;
                    f.into_os_string().into_string().map_err(|_| invalid("target path must be UTF-8"))?
                };
                canon.push(t);
            }
            scope.extend_targets(call, canon.clone(), i.write).await?;
            O::TargetsReserved(h::ReservedTargets { targets: canon })
        },
        E::ReserveFiles(i) => {
            let reserve = scope.reserve.as_ref().ok_or(STATUS_FAILED_PRECONDITION)?;
            if i.paths.is_empty() { return Err(invalid("reservation requires paths")); }
            let (mut res, mut sec) = (Reservation { paths: vec![], guards: vec![] }, vec![]);
            for raw in i.paths {
                let p = ctx.workdir.join(path(raw));
                let canon = crate::tool::project_scope::resolve_path(&p).map_err(|_| invalid(format!("unresolvable reservation path {}", p.display())))?;
                let guard = reserve(&canon);
                if guard.is_none() && scope.extend.is_none() { return Err(err(STATUS_PERMISSION_DENIED, "path is outside the tool's write reservation")); }
                scope.authorize_path(call, &canon, Action::Edit).await?;
                if let Some(g) = guard { res.guards.push(g); } else { sec.push(canon.to_str().ok_or_else(|| invalid("target path must be UTF-8"))?.to_owned()); }
                res.paths.push(canon);
            }
            if !sec.is_empty() { scope.extend_targets(call, sec, true).await?; }
            let mut held = scope.effects.lock().await;
            scope.check_active()?;
            held.next += 1;
            let (tok, paths) = (held.next, res.paths.iter().map(|p| path_bytes(p)).collect());
            held.held.insert(tok, res);
            O::Reservation(h::FileReservation { token: tok, paths })
        },
        E::ReleaseReservation(tok) => {
            let mut held = scope.effects.lock().await;
            scope.check_active()?;
            held.held.remove(&tok).ok_or(STATUS_NOT_FOUND)?;
            O::Released(w::Empty {})
        },
        E::PostWrite(i) => {
            let canon = tokio::fs::canonicalize(ctx.workdir.join(path(i.path))).await.map_err(|e| error(STATUS_NOT_FOUND, e.to_string()))?;
            let held = scope.effects.lock().await;
            scope.check_active()?;
            if !held.held.get(&i.reservation_token).ok_or(STATUS_FAILED_PRECONDITION)?.paths.contains(&canon) { return Err(err(STATUS_PERMISSION_DENIED, "path is outside this reservation")); }
            if !tokio::fs::metadata(&canon).await.is_ok_and(|m| m.is_file()) { return Err(invalid("post-write requires a regular file")); }
            let plane = ctx.post_write.as_ref().ok_or(STATUS_UNAVAILABLE)?;
            let out = crate::tool::tool_host::with_post_write_cancel(&ctx.cancel, plane.normalize(&ctx.workdir, &canon)).await;
            O::PostWrite(h::PostWriteOutcome { modified: out.modified, warnings: out.warnings })
        },
        E::CallNested(i) => O::Nested(scope.nested(call, req, i, reply).await?),
        E::Ask(i) => {
            let qs = i.questions.into_iter().map(|q| {
                let kind = if q.options.is_empty() { QuestionKind::FreeText { default: q.default_text } }
                else { QuestionKind::Select { options: q.options.iter().map(|o| o.label.clone()).collect(), allow_custom: q.allow_custom.unwrap_or(false) } };
                QuestionPrompt::new(QuestionInfo { question: q.question, header: q.header, multiple: q.multiple, custom: q.allow_custom, options: q.options.into_iter().map(|o| QuestionOption { label: o.label, description: o.description }).collect() }, kind)
            }).collect();
            let ans = scope.interruptible(call, ctx.interaction.ask_many(qs)).await?.map_err(|e| error(STATUS_UNAVAILABLE, e.to_string()))?;
            use h::question_answer::Answer as A;
            O::Answers(h::Answers { answers: ans.into_iter().map(|a| h::QuestionAnswer { answer: Some(match a {
                QuestionAnswer::Selected(i) => A::Selected(h::SelectedOptions { indices: vec![i as u32] }),
                QuestionAnswer::SelectedMany(v) => A::Selected(h::SelectedOptions { indices: v.into_iter().map(|i| i as u32).collect() }),
                QuestionAnswer::FreeText(t) => A::FreeText(t), QuestionAnswer::Cancelled => A::Cancelled(w::Empty {}),
            }) }).collect() })
        },
        E::ReadUri(uri) => {
            scope.perm(call, Action::Read, Resource::Path(uri.clone())).await?;
            scope.maybe_extend(call, uri.clone(), false).await?;
            let c = scope.interruptible(call, ctx.handles().resolve_uri(ctx.session, &uri)).await?.map_err(|e| error(STATUS_NOT_FOUND, e.to_string()))?;
            O::UriContent(h::UriContent { body: Some(text_att(reply, c.body)?), media_type: c.media_type, metadata: c.metadata.as_ref().map(|v| json(reply, v)).transpose()? })
        },
        E::WriteUri(i) => {
            let (media, data) = attachment(req, &required(i.content, "URI content")?)?;
            if media != MEDIA_TEXT { return Err(invalid("expected a UTF-8 text attachment")); }
            let content = std::str::from_utf8(data).map_err(|e| invalid(e.to_string()))?.to_owned();
            scope.perm(call, Action::Edit, Resource::Path(i.uri.clone())).await?;
            scope.maybe_extend(call, i.uri.clone(), true).await?;
            let val = match scope.interruptible(call, ctx.handles().write_uri(ctx.session, &i.uri, &content)).await?.map_err(|e| error(STATUS_FAILED_PRECONDITION, e.to_string()))? {
                crate::tool::handle::WriteHandleOutcome::Handled(v) => v,
                crate::tool::handle::WriteHandleOutcome::LocalPath(p) => {
                    scope.authorize_path(call, &p, Action::Edit).await?;
                    scope.maybe_extend(call, p.to_str().ok_or_else(|| invalid("target path must be UTF-8"))?.to_owned(), true).await?;
                    let parent = p.parent().ok_or_else(|| invalid("missing parent directory for local URI"))?;
                    tokio::fs::create_dir_all(parent).await.map_err(|e| error(STATUS_INTERNAL, e.to_string()))?;
                    tokio::fs::write(p, &content).await.map_err(|e| error(STATUS_INTERNAL, e.to_string()))?;
                    serde_json::json!({"ok": true, "bytes": content.len()})
                }
            };
            O::UriResult(json(reply, &val)?)
        },
    }
}

rpc_impl! { tool {
    apply_effects(c, scope, r: h::ApplyEffectsRequest) -> h::ApplyEffectsResponse => {
        let mut reply = Request::<h::ApplyEffectsResponse>::default();
        for eff in std::mem::take(&mut r.message.effects) {
            scope.check_active()?;
            let outcome = apply_effect(c, &scope, &mut r, &mut reply, eff.effect).await.unwrap_or_else(|e| h::effect_completion::Outcome::Error(w::OperationError { code: e.code, message: e.message, detail: None }));
            reply.message.completions.push(h::EffectCompletion { effect_id: eff.effect_id, outcome: Some(outcome) });
        }
        Ok(reply)
    },
    list_nested(c, scope, r: h::ListNestedRequest) -> h::ListNestedResponse => {
        let schemas = scope.ctx.nested.list();
        let (off, max, key) = cursor(r.message.page.as_ref(), &c.options.context_token)?;
        ok_with(|out| {
            for s in schemas.iter().skip(off).take(max) {
                let (i, o) = (json(out, &s.input_schema)?, s.output_schema.as_ref().map(|v| json(out, v)).transpose()?);
                out.message.tools.push(w::ToolSchema { name: s.name.to_string(), description: s.description.clone(), input_schema: Some(i), output_schema: o });
            }
            out.message.next_cursor = next_cursor(key, off.saturating_add(out.message.tools.len()), schemas.len());
            Ok(())
        })
    },
    call_nested(c, scope, r: w::ToolInvocation) -> w::ToolResult => {
        let inp = std::mem::take(&mut r.message);
        let mut out = Packet::default();
        out.message = scope.nested(c, &mut r, inp, &mut out).await?;
        Ok(out)
    },
    workspace_state(_c, scope, _r: w::Empty) -> h::WorkspaceStateResponse => ok(h::WorkspaceStateResponse { revision: scope.ctx.nested.workspace_state().await.map_err(|e| error(STATUS_FAILED_PRECONDITION, e.to_string()))? }),
    run_agent(c, scope, r: h::RunAgentRequest) -> h::RunAgentResponse => {
        super::super::rpc::lock(&scope.permit).take();
        let i = r.message;
        let res = scope.interruptible(c, scope.ctx.nested.run_agent(NestedAgentRunRequest {
            agent: i.agent, prompt: i.prompt, description: i.description,
            model: i.model.as_ref().map(|m| model_ref(m).to_string()), effort: i.model.and_then(|m| m.reasoning), timeout_secs: i.timeout_secs,
        })).await?.map_err(|e| error(STATUS_FAILED_PRECONDITION, e.to_string()))?;
        let status = match res.status.as_str() { "done" => h::AgentRunState::Done, "failed" => h::AgentRunState::Failed, "cancelled" => h::AgentRunState::Cancelled, "timeout" => h::AgentRunState::Timeout, _ => return Err(err(STATUS_INTERNAL, "unknown nested run outcome")) };
        ok(h::RunAgentResponse { handle: res.handle, session: res.session, status: status as i32, report: res.report })
    },
    read_skill(c, scope, r: h::ReadSkillRequest) -> h::ReadSkillResponse => {
        let name = r.message.name;
        scope.perm(c, Action::Skill, Resource::Skill(name.clone())).await?;
        let sk = scope.ctx.skills.require(&scope.ctx.workdir, &name).map_err(|e| error(STATUS_NOT_FOUND, e.to_string()))?;
        ok_with(|out| {
            let markdown = Some(text_att(out, sk.content)?);
            let origin = match sk.origin { SkillCatalogOrigin::Filesystem => h::SkillOrigin::Filesystem, SkillCatalogOrigin::Embedded => h::SkillOrigin::Embedded, SkillCatalogOrigin::Virtual => h::SkillOrigin::Virtual } as i32;
            out.message.skill = Some(h::Skill { name: sk.name, markdown, directory: sk.dir.as_deref().map(path_bytes), origin, ..Default::default() });
            Ok(())
        })
    },
    read_context(_c, scope, _r: w::Empty) -> bundle::ToolCallContext => ok(scope.metadata.clone()),
    store_artifact(_c, scope, r: h::StoreArtifactRequest) -> h::StoreArtifactResponse => {
        let (media, data) = attachment(&r, &required(r.message.body, "artifact body")?)?;
        if !matches!(media, MEDIA_TEXT | MEDIA_JSON) || std::str::from_utf8(data).is_err() { return Err(invalid("expected a UTF-8 artifact attachment")); }
        if r.message.media_type.is_empty() { return Err(invalid("missing artifact media type")); }
        let (data, store, name, mt) = (data.to_vec(), scope.ctx.artifacts.store(&scope.ctx.workdir), scope.name.clone(), r.message.media_type);
        let meta = tokio::task::spawn_blocking(move || store.store(&name, &mt, &data)).await.map_err(|e| error(STATUS_INTERNAL, e.to_string()))?.map_err(|e| error(STATUS_INTERNAL, e.to_string()))?;
        ok(h::StoreArtifactResponse { uri: meta.handle() })
    },
}}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
