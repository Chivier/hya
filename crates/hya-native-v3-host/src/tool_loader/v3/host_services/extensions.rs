use super::*;

rpc_impl! { extension_registry for ExtensionRegistry {
    has_bundle(self, _c, r: h::HasBundleRequest) -> h::HasBundleResponse => ok(h::HasBundleResponse { present: self.extensions.has_bundle(&r.message.bundle).await.he()? }),
    invoke_bundle_api(self, c, r: w::BundleApiCall) -> h::InvokeBundleApiResponse => {
        use {p::bundle::ApiMethod as D, w::HttpMethod as W};
        let target = &r.message.bundle;
        let method = match W::try_from(r.message.method) { Ok(W::Get) => D::Get, Ok(W::Post) => D::Post, Ok(W::Put) => D::Put, Ok(W::Patch) => D::Patch, Ok(W::Delete) => D::Delete, _ => return Err(invalid("unsupported HTTP method")) };
        let inv = abi::BundleApiInvocation { bundle: target.clone(), method, session: r.message.session.as_deref().map(parse).transpose()?, path: r.message.path.clone(), query: r.message.query.clone().into_iter().collect(), body: body(&r, &r.message.body)? };
        let (res, offered) = match &self.prepared_api { Some(api) => api.invoke(inv).await.he()?, None => (self.extensions.invoke_bundle_api(inv).await.he()?, vec![]) };
        ok_with(|out| {
            out.message.result = Some(w::BundleApiResult { status: res.status.into(), body: Some(json(out, &res.body)?), prepared_event_offers: vec![] });
            if !(200..300).contains(&res.status) { return Ok(()); }
            if offered.len() > MAX_BATCH_WRITES { return Err(err(STATUS_RESOURCE_EXHAUSTED, "too many prepared events")); }
            for ev in offered {
                let p::Event::Extension { bundle, session, .. } = &ev else { return Err(invalid("only extension events may be offered")); };
                if bundle != target { return Err(err(STATUS_PERMISSION_DENIED, "peer offered an event outside its namespace")); }
                let (enc, ts) = (encode_event(out, &ev)?, session.to_string());
                let grant = Prepared { issuer: Arc::downgrade(&self.prepared_commit), event: ev };
                let tok = c.export_handle(Arc::new(grant)).ok_or(STATUS_RESOURCE_EXHAUSTED)?;
                out.message.prepared_events.push(h::PreparedEvent { event: Some(enc), capability: Some(w::PreparedEventCapability { token: tok.handle_id }), session: ts });
            }
            Ok(())
        })
    },
    has_hook(self, _c, r: h::HasHookRequest) -> h::HasHookResponse => ok(h::HasHookResponse { present: self.extensions.has_hook(r.message.session.as_deref().map(parse).transpose()?, &r.message.point).await.he()? }),
    invoke_hook(self, _c, r: h::InvokeHookRequest) -> h::InvokeHookResponse => {
        let out_v = self.extensions.invoke_hook(r.message.session.as_deref().map(parse).transpose()?, &r.message.point, body(&r, &r.message.input)?).await.he()?;
        ok_with(|out| { out.message.output = out_v.as_ref().map(|v| json(out, v)).transpose()?; Ok(()) })
    },
}}
