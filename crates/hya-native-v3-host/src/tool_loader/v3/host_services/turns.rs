use super::*;

helpers! {
    decode_route(r: &h::ResolvedModelRoute) -> Result<abi::ResolvedModelRoute> => {
        let idx = usize::try_from(r.selected_index).map_err(|_| invalid("invalid route index"))?;
        if idx >= r.candidates.len() { return Err(invalid("invalid route index")); }
        Ok(abi::ResolvedModelRoute {
            selected_index: idx,
            candidates: r.candidates.iter().map(|e| Ok(abi::ResolvedModelRouteCandidate { model: model_ref(required(e.model.as_ref(), "model")?), reasoning: required(e.reasoning.clone(), "resolved reasoning")? })).collect::<Result<_>>()?,
        })
    };
    turn_outcome(v: abi::TurnOutcome) -> Response<h::TurnOutcome> => {
        use {abi::TurnRouteFailureClass as F, h::RouteFailureClass as W};
        ok_with(|r| {
            let (output_text, output_body) = text(r, &v.output_text)?;
            r.message = h::TurnOutcome {
                session: v.session.to_string(), turn_id: v.turn_id.map(|id| id.to_string()), message_id: v.message_id.map(|i| i.to_string()),
                finish_reason: v.finish_reason.map_or(0, finish), output_text, output_body, error: v.error,
                route_outcomes: v.route_outcomes.into_iter().map(|o| h::RouteOutcome {
                    step: o.step, candidate_index: o.candidate_index, model: Some(model(&o.model)), reasoning: o.reasoning,
                    failure_class: match o.failure_class {
                        F::None => W::None, F::Transport => W::Transport, F::RateLimited => W::RateLimited, F::Server => W::Server,
                        F::UnknownModel => W::UnknownModel, F::Auth => W::Auth, F::Incompatible => W::Incompatible, F::Http => W::Http,
                        F::Decode => W::Decode, F::Internal => W::Internal, F::Aborted => W::Aborted, F::Cancelled => W::Cancelled,
                    } as i32,
                }).collect(),
            };
            Ok(())
        })
    };
}

impl Fences {
    async fn turn_req(
        &self,
        i: &h::TurnStartInput,
        metadata: Option<Value>,
    ) -> Result<abi::TurnStartRequest> {
        let session = parse(&i.session)?;
        let actor_claim = self.fence(i.actor_claim.as_ref()).await?;
        if actor_claim.is_some_and(|c| c.actor_id != session) {
            return Err(invalid("fence belongs to a different turn session"));
        }
        let start = match h::TurnStart::try_from(i.start) {
            Ok(h::TurnStart::Always | h::TurnStart::Unspecified) => abi::TurnStart::Always,
            Ok(h::TurnStart::IfIdle) => abi::TurnStart::IfIdle,
            _ => return Err(invalid("invalid turn start mode")),
        };
        Ok(abi::TurnStartRequest {
            session,
            actor_claim,
            prompt: i.prompt.clone(),
            agent: i.agent.clone().map(Into::into),
            model: i.model.as_ref().map(model_ref),
            system_override: i.system_override.clone(),
            metadata,
            guidance: i.guidance.clone(),
            route: i.route.as_ref().map(decode_route).transpose()?,
            start,
        })
    }
}

struct Admission {
    call: Incoming,
    request: bundle::AdmitRequest,
    session: SessionId,
}
impl abi::TurnAdmission for Admission {
    fn admit(
        &self,
        turn_id: Option<TurnId>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, std::result::Result<Option<MessageId>, abi::HostError>> {
        Box::pin(async move {
            let res: Result<_> = async {
                if cancel.is_cancelled() {
                    return Err(STATUS_CANCELLED.into());
                }
                let peer = self.call.peer(admission::ID, self.request.handle)?;
                let request = bundle::AdmitRequest {
                    turn_id: turn_id.map(|id| id.to_string()),
                    ..self.request.clone()
                };
                let (out, run) = peer.invoke(admission::ADMIT, self.call.options, Packet::new(request), Some(self.session))?;
                let id = run.id();
                let rep = tokio::select! { r = run.wait() => r, _ = cancel.cancelled() => { out.cancel(id); return Err(STATUS_CANCELLED.into()); } };
                bounded(Result::<Encoded<Attachment>>::from(rep)?)?.decode::<bundle::AdmitResponse>(self.call.options.encoding)?.message.message_id.as_deref().map(parse).transpose()
            }.await;
            res.map_err(|e| match e.code {
                STATUS_CANCELLED => abi::HostError::Cancelled,
                STATUS_INVALID_ARGUMENT => abi::HostError::InvalidInput(e.to_string()),
                STATUS_ABORTED => abi::HostError::Conflict(e.to_string()),
                STATUS_PERMISSION_DENIED => abi::HostError::PermissionDenied(e.to_string()),
                _ => abi::HostError::Unavailable(e.to_string()),
            })
        })
    }
}

async fn turn_started(call: &Incoming) -> Result<Option<abi::TurnStarted>> {
    if call.require_counted().is_err() {
        return Ok(None);
    }
    // Wait for credit before acquiring a turn lease.
    call.wait_for_frame_credit().await?;
    let call = call.clone();
    Ok(Some(Box::new(move |session, turn_id| {
        Box::pin(async move {
            frame(
                &call,
                Packet::new(stream::TurnStarted {
                    session: session.to_string(),
                    turn_id: turn_id.to_string(),
                }),
            )
            .await
            .map_err(|e| match e.code {
                STATUS_CANCELLED => abi::HostError::Cancelled,
                _ => abi::HostError::Internal(e.to_string()),
            })
        })
    })))
}

rpc_impl! { turn_runner for TurnRunner {
    run_turn(self, c, r: h::TurnStartInput) -> h::TurnOutcome => {
        let req = self.fences.turn_req(&r.message, decode_body(&r, &r.message.metadata)?).await?;
        let started = turn_started(c).await?;
        turn_outcome(cancellable(c, |cx| self.turns.run_bundle_turn(&self.fences.bundle, req, None, started, cx)).await?)
    },
    run_turn_with_admission(self, c, r: h::RunTurnWithAdmissionRequest) -> h::TurnOutcome => {
        let handle = r.message.admission_handle; c.peer(admission::ID, handle)?;
        let inp = required(r.message.turn.as_ref(), "turn")?;
        let req = self.fences.turn_req(inp, decode_body(&r, &inp.metadata)?).await?;
        let adm = Arc::new(Admission { call: c.clone(), session: req.session, request: bundle::AdmitRequest { handle, session: inp.session.clone(), fence: inp.actor_claim.clone(), turn_id: None } });
        let started = turn_started(c).await?;
        turn_outcome(cancellable(c, |cx| self.turns.run_bundle_turn(&self.fences.bundle, req, Some(adm), started, cx)).await?)
    },
    stop_fenced_sidecar(self, _c, r: w::SessionFence) -> w::Empty => {
        let cl = required(self.fences.fence(Some(&r.message)).await?, "session fence")?;
        self.turns.stop_fenced_sidecar(cl).await.he()?;
        Ok(Packet::default())
    },
    spawn_session_and_run(self, c, r: h::SpawnSessionAndRunRequest) -> h::TurnOutcome => {
        let i = &r.message;
        let metadata = decode_body(&r, &i.metadata)?;
        check_session_metadata(metadata.as_ref())?;
        let req = abi::TurnSpawnRequest { parent: i.parent.as_deref().map(parse).transpose()?, agent: i.agent.clone().into(), model: i.model.as_ref().map(model_ref), workdir: i.workdir.clone().map(path), title: i.title.clone(), prompt: i.prompt.clone(), metadata };
        let started = turn_started(c).await?;
        turn_outcome(cancellable(c, |cx| self.turns.spawn_bundle_session_and_run(&self.fences.bundle, req, started, cx)).await?)
    },
    cancel_turn(self, _c, r: h::CancelTurnRequest) -> h::CancelTurnResponse => ok(h::CancelTurnResponse { signalled: self.turns.cancel_turn(parse(&r.message.session)?, r.message.reason, r.message.turn_id).await.he()? }),
    turn_status(self, _c, r: w::SessionRef) -> h::TurnStatusResponse => {
        let (st, diagnostic, turn_id) = match self.turns.turn_status(parse(&r.message.session)?).await.he()? {
            abi::TurnStatus::Idle => (h::TurnState::Idle, None, None),
            abi::TurnStatus::Running(id) => (h::TurnState::Running, None, Some(id.to_string())),
            abi::TurnStatus::Completed => (h::TurnState::Completed, None, None),
            abi::TurnStatus::Cancelled => (h::TurnState::Cancelled, None, None),
            abi::TurnStatus::Failed(e) => (h::TurnState::Failed, Some(e), None),
        };
        ok(h::TurnStatusResponse { state: st as i32, diagnostic, turn_id })
    },
    user_text(self, _c, r: h::UserTextRequest) -> h::UserTextResponse => {
        let v = self.turns.user_text(parse(&r.message.session)?, r.message.text).await.he()?;
        ok_with(|out| { (out.message.text, out.message.text_body) = text(out, &v)?; Ok(()) })
    },
    drain_cause(self, _c, _r: w::Empty) -> h::DrainCauseResponse => ok(h::DrainCauseResponse { cause: self.status.drain_cause().map(cause) }),
}}
