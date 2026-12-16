use super::*;

wire_conv! {
    encode_entry<M>(out: &mut Request<M>, e: abi::BundleStateEntry) -> Result<h::StateEntry> => Ok(h::StateEntry {
        key: Some(h::StateKey { bundle: e.bundle, scope: e.scope, key: e.key }), value: Some(json(out, &e.value)?), version: e.version, updated_at_millis: e.updated_at_millis,
    });
}

rpc_impl! { bundle_storage for BundleStorage {
    get_transient_state(self, _c, r: h::TransientStateKey) -> h::GetTransientStateResponse => {
        let v = self.transient.get_transient_state(&r.message.bundle, parse(&r.message.session)?, &r.message.key).he()?;
        ok_with(|out| { out.message.value = v.as_ref().map(|v| json(out, v)).transpose()?; Ok(()) })
    },
    set_transient_state(self, _c, r: h::SetTransientStateRequest) -> w::Empty => {
        let k = required(r.message.key.as_ref(), "transient state key")?;
        let (sess, val) = (parse(&k.session)?, decode_body(&r, &r.message.value)?);
        own(&self.fences.bundle, &k.bundle, "set_transient_state")?;
        self.transient.set_transient_state(&k.bundle, sess, &k.key, val).he()?;
        Ok(Packet::default())
    },
    subscribe_transient_state(self, c, r: h::TransientStateKey) -> h::SubscribeTransientStateResponse => {
        c.require_counted()?;
        let h::TransientStateKey { bundle, session, key } = r.message;
        let mut rx = self.transient.subscribe_transient_state(&bundle, parse(&session)?, &key).he()?;
        for rev in 0u64.. {
            c.wait_for_frame_credit().await?;
            let val = rx.borrow_and_update().clone();
            let mut pkt = Packet::new(stream::TransientState { bundle: bundle.clone(), session: session.clone(), key: key.clone(), value: None, revision: rev });
            pkt.message.value = val.as_ref().map(|v| json(&mut pkt, v)).transpose()?;
            frame(c, pkt).await?;
            tokio::select! { _ = c.cancelled() => return Err(STATUS_CANCELLED.into()), ch = rx.changed() => if ch.is_err() { return Ok(Packet::default()); } }
        }
        Ok(Packet::default())
    },
    get_state(self, _c, r: h::StateKey) -> h::GetStateResponse => {
        let e = self.state.get_state(&r.message.bundle, &r.message.scope, &r.message.key).await.he()?;
        ok_with(|out| { out.message.entry = e.map(|e| encode_entry(out, e)).transpose()?; Ok(()) })
    },
    put_state(self, _c, r: h::PutStateRequest) -> h::PutStateResponse => {
        let k = required(r.message.key.as_ref(), "state key")?;
        let val = body(&r, &r.message.value)?;
        own(&self.fences.bundle, &k.bundle, "put_state")?;
        let e = self.state.put_state(&k.bundle, &k.scope, &k.key, val, r.message.expected_version).await.he()?;
        ok_with(|out| { out.message.entry = Some(encode_entry(out, e)?); Ok(()) })
    },
    acquire_claim(self, _c, r: h::ClaimRequest) -> h::ClaimLease => {
        let cl = decode_claim(&r, &r.message)?; self.fences.check_claim_req(&cl)?;
        let l = self.fences.claims.acquire_claim(cl).await.he()?;
        ok_with(|out| { out.message = encode_lease(out, l)?; Ok(()) })
    },
    renew_claim(self, _c, r: h::RenewClaimRequest) -> h::ClaimLease => {
        let l = decode_lease(&r, required(r.message.lease.as_ref(), "lease")?)?; self.fences.check_claim_lease(&l).await?;
        let res = self.fences.claims.renew_claim(&l, r.message.ttl_millis).await.he()?;
        ok_with(|out| { out.message = encode_lease(out, res)?; Ok(()) })
    },
    release_claim(self, _c, r: h::ClaimLease) -> w::Empty => {
        let l = decode_lease(&r, &r.message)?; self.fences.check_claim_lease(&l).await?;
        self.fences.claims.release_claim(&l).await.he()?;
        Ok(Packet::default())
    },
    read_claim(self, _c, r: h::ReadClaimRequest) -> h::ReadClaimResponse => {
        let l = self.fences.claims.read_claim(claim_ns(&r.message.bundle), &r.message.resource_key).await.he()?;
        ok_with(|out| { out.message.lease = l.map(|l| encode_lease(out, l)).transpose()?; Ok(()) })
    },
    list_claims(self, _c, r: h::ListClaimsRequest) -> h::ListClaimsResponse => {
        let b = claim_ns(&r.message.bundle);
        let mut ls = self.fences.claims.list_claims(b).await.he()?;
        ls.sort_unstable_by(|a, b| a.resource_key.cmp(&b.resource_key));
        let (off, max, key) = cursor(r.message.page.as_ref(), &(&self.fences.bundle, b))?;
        ok_with(|out| {
            out.message.next_cursor = next_cursor(key, off.saturating_add(max), ls.len());
            for l in ls.into_iter().skip(off).take(max) { let w = encode_lease(out, l)?; out.message.leases.push(w); }
            Ok(())
        })
    },
}}
