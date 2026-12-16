use super::*;

helpers! {
    encode_route(r: abi::ResolvedModelRoute) -> h::ResolvedModelRoute => h::ResolvedModelRoute {
        selected_index: r.selected_index as u64,
        candidates: r.candidates.into_iter().map(|e| h::ModelRouteEntry { model: Some(model(&e.model)), reasoning: Some(e.reasoning) }).collect(),
    };
    model_call(req: &Request<h::ModelCall>) -> Result<abi::ModelCallRequest> => {
        let c = &req.message;
        Ok(abi::ModelCallRequest {
            model: c.model.as_ref().map(model_ref), system: c.system.clone(),
            messages: c.messages.iter().map(|m| decode_message(req, m)).collect::<Result<_>>()?,
            tools: c.tools.iter().map(|t| Ok(p::ToolSchema { name: t.name.clone().into(), description: t.description.clone(), input_schema: body(req, &t.input_schema)?, output_schema: decode_body(req, &t.output_schema)? })).collect::<Result<_>>()?,
            temperature: c.temperature, max_tokens: c.max_tokens,
            reasoning_effort: c.reasoning_effort.clone().or_else(|| c.model.as_ref()?.reasoning.clone()),
            json_schema: decode_body(req, &c.json_schema)?,
            purpose: (c.purpose != 0).then(|| decode_purpose(c.purpose)).transpose()?,
        })
    };
}

wire_conv! {
    tool_inv<M>(p: &mut Request<M>, t: abi::ModelToolCall) -> Result<w::ToolInvocation> => Ok(w::ToolInvocation {
        call_id: t.id.to_string(), tool: t.name.0, arguments: Some(json(p, &t.arguments)?),
    });
}

rpc_impl! { model_caller for ModelCaller {
    complete(self, c, r: h::ModelCall) -> h::CompleteResponse => {
        let req = model_call(&r)?;
        let resp = cancellable(c, |cx| self.models.complete(req, cx)).await?;
        ok_with(|out| {
            let (text_v, text_body) = text(out, &resp.text)?;
            let (reasoning, reasoning_body) = match resp.reasoning { Some(rs) => { let (i, b) = text(out, &rs)?; (b.is_none().then_some(i), b) } None => (None, None) };
            out.message = h::CompleteResponse { model: Some(model(&resp.model)), text: text_v, text_body, reasoning, reasoning_body, tool_calls: resp.tool_calls.into_iter().map(|t| tool_inv(out, t)).collect::<Result<_>>()?, finish_reason: finish(resp.finish_reason), usage: resp.usage.map(usage) };
            Ok(())
        })
    },
    stream(self, c, r: h::ModelCall) -> h::StreamResponse => {
        use {abi::ModelStreamChunk::*, stream::model_chunk::Update as U};
        c.require_counted()?;
        let (req, cancel) = (model_call(&r)?, CancellationToken::new());
        let _guard = cancel.clone().drop_guard();
        let mut rx = tokio::select! { _ = c.cancelled() => return Err(STATUS_CANCELLED.into()), res = self.models.stream(req, cancel.clone()) => res.he()? };
        loop {
            c.wait_for_frame_credit().await?;
            let Some(item) = (tokio::select! { _ = c.cancelled() => return Err(STATUS_CANCELLED.into()), i = rx.recv() => i }) else { break };
            let item = item.he()?;
            let done = matches!(item, Finished(_));
            let pkt = self::ok_with(|out: &mut Request<stream::ModelChunk>| {
                out.message.update = Some(match item {
                    TextDelta(v) => { let (i, b) = text(out, &v)?; b.map_or(U::TextDelta(i), U::TextBody) }
                    ReasoningDelta(v) => { let (i, b) = text(out, &v)?; b.map_or(U::ReasoningDelta(i), U::ReasoningBody) }
                    ToolCall(t) => U::ToolCall(tool_inv(out, t)?), Usage(u) => U::Usage(usage(u)), Finished(f) => U::Finished(finish(f)),
                });
                Ok(())
            })?;
            frame(c, pkt).await?;
            if done { break; }
        }
        Ok(Packet::default())
    },
    compact_window(self, _c, r: h::CompactWindowRequest) -> h::CompactWindowResponse => {
        let m = model_ref(required(r.message.model.as_ref(), "model")?);
        let msgs: Vec<_> = r.message.messages.iter().map(|row| decode_message(&r, row)).collect::<Result<_>>()?;
        let marker = self.models.compact_window(&m, &msgs).await.he()?;
        ok_with(|out| { if let Some(mk) = marker { let (i, b) = text(out, &mk)?; out.message.marker = b.is_none().then_some(i); out.message.marker_body = b; } Ok(()) })
    },
    resolve_model_route(self, _c, r: h::ResolveModelRouteRequest) -> h::ResolvedModelRoute => {
        let entries: Vec<_> = r.message.candidates.into_iter().map(|row| Ok(abi::ModelRouteEntry { model: model_ref(&required(row.model, "model")?), reasoning: row.reasoning })).collect::<Result<_>>()?;
        ok(encode_route(self.models.resolve_model_route(&entries).await.he()?))
    },
    model_catalog(self, _c, r: h::ModelCatalogRequest) -> h::ModelCatalogResponse => {
        let fields = ["default_model", "providers", "models", "categories"];
        let sel = mask(r.message.field_mask.as_ref(), &fields, &fields)?;
        let cat = self.models.model_catalog().await.he()?;
        let (off, max, key) = cursor(r.message.page.as_ref(), &(&self.bundle, "models", &r.message.field_mask))?;
        let total = [sel.contains("models").then_some(cat.models.len()), sel.contains("categories").then_some(cat.categories.len()), sel.contains("providers").then_some(cat.providers.len())].into_iter().flatten().max().unwrap_or(0);
        ok(h::ModelCatalogResponse {
            default_model: sel.contains("default_model").then(|| model(&cat.default_model)),
            providers: if sel.contains("providers") { cat.providers.into_iter().skip(off).take(max).collect() } else { vec![] },
            models: if sel.contains("models") { cat.models.into_iter().skip(off).take(max).map(|row| h::ModelCatalogEntry { model: Some(w::ModelRef { provider: row.provider_id, model: row.model_id, reasoning: None }), servable: row.servable, reasoning_variants: row.reasoning_variants }).collect() } else { vec![] },
            categories: if sel.contains("categories") { cat.categories.into_iter().skip(off).take(max).map(|(c, ms)| h::CategoryRoute { category: c, candidates: ms.iter().map(model).collect() }).collect() } else { vec![] },
            next_cursor: next_cursor(key, off.saturating_add(max), total),
        })
    },
}}

fn wire_account_candidate(c: abi::ProviderAccountCandidate) -> bundle::AccountCandidate {
    bundle::AccountCandidate {
        account_id: c.account_id,
        label: c.label,
        auth_kind: c.auth_kind,
        email: c.email,
        base_url_host: c.base_url_host,
        active: c.active,
        signed_in: c.signed_in,
        expired: c.expired,
    }
}

rpc_impl! { provider_accounts for ProviderAccounts {
    list_accounts(self, _c, r: h::ListAccountsRequest) -> h::ListAccountsResponse => {
        let groups = self
            .accounts
            .list_provider_accounts(r.message.provider.as_deref())
            .await
            .he()?;
        ok(h::ListAccountsResponse {
            providers: groups
                .into_iter()
                .map(|(provider, accounts)| h::ProviderAccountsGroup {
                    provider,
                    accounts: accounts.into_iter().map(wire_account_candidate).collect(),
                })
                .collect(),
        })
    },
    set_active_account(self, _c, r: h::SetActiveAccountRequest) -> h::SetActiveAccountResponse => {
        let updated = self
            .accounts
            .set_active_provider_account(&r.message.provider, &r.message.account_ref)
            .await
            .he()?;
        ok(h::SetActiveAccountResponse {
            account: Some(wire_account_candidate(updated)),
        })
    },
    probe_account(self, _c, r: h::ProbeAccountRequest) -> h::ProbeAccountResponse => {
        let res = self
            .accounts
            .probe_provider_account(&r.message.provider, &r.message.account_ref)
            .await
            .he()?;
        ok(h::ProbeAccountResponse {
            ok: res.ok,
            http_status: res.http_status,
            latency_ms: res.latency_ms,
            error: res.error,
        })
    },
}}
