use super::AppHostRuntime;
use crate::tool::host_runtime::{
    AppendBatch, AppendedBatch, BundleClaimLease, BundleClaimRequest, HostError, ports,
};
use hya_domain::domain::{ActorClaim, Envelope, Event, SessionId};
use serde_json::Value;

fn lease_fence(lease: &BundleClaimLease) -> Option<ActorClaim> {
    if lease.bundle != hya_domain::domain::SESSION_FENCE_CLAIMS {
        return None;
    }
    Some(ActorClaim {
        actor_id: lease.resource_key.parse().ok()?,
        epoch: hya_domain::domain::ActorEpoch::from_storage(lease.epoch),
        owner_run_id: serde_json::from_value(Value::String(lease.owner_id.clone())).ok()?,
    })
}

impl AppHostRuntime {
    // Native title/summarizer bundles report usage after a host-model call.
    // Their event names the model returned by that call. Price the side call
    // before it enters the log, not when rebuilding projections.
    fn price_side_call(router: &dyn crate::provider::ModelRouting, event: &mut Event) {
        if let Event::UsageRecorded {
            model,
            purpose:
                hya_domain::domain::UsagePurpose::Title | hya_domain::domain::UsagePurpose::Compaction,
            tokens,
            cost,
            ..
        } = event
        {
            *cost = router
                .route(model)
                .and_then(|route| route.capabilities().cost)
                .and_then(|price| price.usd_for(*tokens));
        }
    }

    async fn publish_and_close_archived(&self, appended: &[Envelope]) {
        let engine = self.engine().ok();
        if let Some(e) = &engine {
            e.publish_envelopes(appended.to_vec());
        }
        for env in appended {
            if let Event::SessionArchived { session, .. } = &env.event {
                if let Some(e) = &engine {
                    e.job_hub().stop_archived(*session);
                }
                self.fenced_sidecars.close_session(*session).await;
            }
        }
    }
}

impl ports::ClaimLease for AppHostRuntime {
    host_storage! {
        acquire_claim(r: BundleClaimRequest) -> BundleClaimLease => (r);
        renew_claim(l: &'a BundleClaimLease, t: u64) -> BundleClaimLease => (&l, t);
        read_claim(b: &'a str, k: &'a str) -> Option<BundleClaimLease> => (&b, &k);
        list_claims(b: &'a str) -> Vec<BundleClaimLease> => (&b);
    }
    host_on! { self;
        release_claim(lease: &'a BundleClaimLease) -> () {
            self.storage.release_claim(lease).await?;
            if let Some(f) = lease_fence(lease) { self.fenced_sidecars.release(&f).await; }
            Ok(())
        }
    }
}

impl ports::SessionCommit for AppHostRuntime {
    host_on! { self;
        append_events(session: SessionId, claim: Option<ActorClaim>, events: Vec<Event>) -> Vec<Envelope> {
            let _p = self.pin_proj(session);
            let mut events = events;
            if let Ok(engine) = self.engine() {
                let router = engine.provider_router_for_session(Some(session));
                for event in &mut events { Self::price_side_call(router.as_ref(), event); }
            }
            let app = self.storage.append_events(session, claim, events).await?;
            self.publish_and_close_archived(&app).await;
            Ok(app)
        }
        append_batch(batch: AppendBatch) -> AppendedBatch {
            let fences: Vec<_> = batch.release.iter().filter_map(lease_fence).collect();
            let mut batch = batch;
            if let Ok(engine) = self.engine() {
                for (sid, event) in &mut batch.events {
                    let router = engine.provider_router_for_session(Some(*sid));
                    Self::price_side_call(router.as_ref(), event);
                }
            }
            let app = self.storage.append_batch(batch).await?;
            self.publish_and_close_archived(&app.envelopes).await;
            for f in &fences { self.fenced_sidecars.release(f).await; }
            Ok(app)
        }
    }
    host_async! { self;
        append_extension_event(session: SessionId, bundle: &'a str, kind: &'a str, payload: Value, claim: Option<ActorClaim>) -> Envelope {
            let ev = Event::Extension { session, bundle: bundle.into(), kind: kind.into(), payload };
            ports::SessionCommit::append_events(self, session, claim, vec![ev]).await?.pop().ok_or_else(|| HostError::Internal("append_extension_event produced no envelope".into()))
        }
        publish_extension(session: SessionId, bundle: &'a str, kind: &'a str, payload: Value) -> () {
            let _ = ports::SessionCommit::append_extension_event(self, session, bundle, kind, payload, None).await?; Ok(())
        }
    }
}
