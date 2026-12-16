//! Stream admission policy and ownership across native bundle generations.
use super::lock_unpoison as lock;
use crate::core_kernel::CoreError;
use crate::engine::{SessionEngine, StreamGovernorPolicy};
use hya_native_v3_wire::{
    ffi::{STATUS_ALREADY_EXISTS, STATUS_FAILED_PRECONDITION, STATUS_INVALID_ARGUMENT},
    rpc::CallError,
    wire::host as h,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

#[derive(Clone, Default)]
pub(crate) struct Control {
    host_override: bool,
    default_policy: StreamGovernorPolicy,
    state: Arc<Mutex<State>>,
}
#[derive(Default)]
struct State {
    engine: Weak<SessionEngine>,
    owner: Option<Arc<Instance>>,
    candidate: Weak<Instance>,
    releasing_owner: bool,
}
pub(crate) struct Instance {
    id: String,
    policy: OnceLock<StreamGovernorPolicy>,
    retired: AtomicBool,
    published: AtomicBool,
}
impl Instance {
    pub(super) fn for_bundle(id: &str) -> Arc<Self> {
        Arc::new(Self {
            id: id.to_owned(),
            policy: OnceLock::new(),
            retired: AtomicBool::new(false),
            published: AtomicBool::new(false),
        })
    }
    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
    }
}

impl Control {
    pub fn new(default_policy: StreamGovernorPolicy, host_override: bool) -> Self {
        Self {
            host_override,
            default_policy,
            state: Default::default(),
        }
    }
    pub(crate) fn attach(&self, engine: &Arc<SessionEngine>) -> Result<(), CoreError> {
        let mut s = lock(&self.state);
        engine.configure_stream_governor(self.default_policy)?;
        s.engine = Arc::downgrade(engine);
        Ok(())
    }
    pub(crate) fn publish(&self, inst: &Arc<Instance>) -> Result<(), CoreError> {
        let mut s = lock(&self.state);
        if inst.published.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(&pol) = inst.policy.get()
            && s.candidate.upgrade().is_some_and(|p| Arc::ptr_eq(&p, inst))
        {
            Self::apply(&mut s, inst, pol)?;
            s.candidate = Weak::new();
        }
        inst.published.store(true, Ordering::Release);
        Ok(())
    }
    fn apply(
        s: &mut State,
        inst: &Arc<Instance>,
        policy: StreamGovernorPolicy,
    ) -> Result<(), CoreError> {
        if let Some(e) = s.engine.upgrade() {
            e.configure_stream_governor(policy)?;
        }
        if let Some(old) = s.owner.replace(Arc::clone(inst)) {
            old.retire();
        }
        Ok(())
    }
    pub(crate) fn stage_owner_transfer(&self, remains: impl FnOnce(&str) -> bool) -> OwnerTransfer {
        let mut s = lock(&self.state);
        s.releasing_owner = s.owner.as_ref().is_some_and(|o| !remains(&o.id));
        OwnerTransfer(self.clone())
    }
    pub(crate) fn retain_owner(
        &self,
        bundles: &crate::bundle::BundleCatalog,
    ) -> Result<(), CoreError> {
        let mut s = lock(&self.state);
        // A retired owner's limits end with it; a successor that configured applies its own.
        if s.owner
            .as_ref()
            .is_some_and(|o| !bundles.is_official(&o.id) || o.retired.load(Ordering::Acquire))
            && let Some(o) = s.owner.take()
        {
            o.retire();
            if let Some(e) = s.engine.upgrade() {
                e.configure_stream_governor(self.default_policy)?;
            }
        }
        Ok(())
    }
    pub(super) fn configure(
        &self,
        inst: &Arc<Instance>,
        req: h::ConfigureRequest,
    ) -> Result<(), CallError> {
        let inv = || {
            CallError { code: STATUS_INVALID_ARGUMENT, message: "expected fixed positive capacities for depths 0, 1 and 2+, with total_capacity equal to their sum".into(), detail: vec![] }
        };
        let mut limits = [0; 3];
        for t in req.tiers {
            let d = t.min_depth as usize;
            if d >= 3
                || limits[d] != 0
                || t.capacity == 0
                || t.reserved != t.capacity
                || t.max_depth != (d < 2).then_some(t.min_depth)
            {
                return Err(inv());
            }
            limits[d] = t.capacity;
        }
        if limits.contains(&0)
            || limits.iter().copied().try_fold(0_u32, u32::checked_add) != Some(req.total_capacity)
        {
            return Err(inv());
        }
        let mut s = lock(&self.state);
        if inst.retired.load(Ordering::Acquire) {
            return Err(STATUS_FAILED_PRECONDITION.into());
        }
        let pending = s
            .candidate
            .upgrade()
            .filter(|p| !p.retired.load(Ordering::Acquire));
        let owner = s
            .owner
            .as_ref()
            .filter(|o| !s.releasing_owner && !o.retired.load(Ordering::Acquire));
        if let Some(cur) = pending.as_ref().or(owner.filter(|o| o.id != inst.id)) {
            return Err(CallError {
                code: STATUS_ALREADY_EXISTS,
                message: format!("stream governor already configured by {}", cur.id),
                detail: vec![],
            });
        }
        let mut policy = self.default_policy;
        if !self.host_override {
            for (t, l) in policy.depths.iter_mut().zip(limits) {
                t.streams = l;
            }
        }
        inst.policy
            .set(policy)
            .map_err(|_| CallError::from(STATUS_ALREADY_EXISTS))?;
        if inst.published.load(Ordering::Acquire) {
            Self::apply(&mut s, inst, policy).map_err(|e| CallError {
                code: STATUS_INVALID_ARGUMENT,
                message: e.to_string(),
                detail: vec![],
            })?;
        } else {
            s.candidate = Arc::downgrade(inst);
        }
        Ok(())
    }
}

pub(crate) struct OwnerTransfer(Control);
impl Drop for OwnerTransfer {
    fn drop(&mut self) {
        lock(&self.0.state).releasing_owner = false;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    fn request() -> h::ConfigureRequest {
        h::ConfigureRequest {
            tiers: (0..3)
                .map(|d| h::StreamTier {
                    min_depth: d,
                    max_depth: (d < 2).then_some(d),
                    capacity: 1,
                    reserved: 1,
                })
                .collect(),
            total_capacity: 3,
        }
    }
    #[test]
    fn only_the_owner_can_configure_until_removed() {
        let control = Control::default();
        let req = request();
        let (owner, other) = (
            Instance::for_bundle("test/owner"),
            Instance::for_bundle("test/other"),
        );
        control.configure(&owner, req.clone()).unwrap();
        assert_eq!(
            control.configure(&other, req.clone()).unwrap_err().code,
            STATUS_ALREADY_EXISTS
        );
        control.publish(&owner).unwrap();
        let empty = crate::bundle::BundleCatalog::from_verified_catalogs(&[]).unwrap();
        control.retain_owner(&empty).unwrap();
        assert_eq!(
            control.configure(&owner, req.clone()).unwrap_err().code,
            STATUS_FAILED_PRECONDITION
        );
        control.configure(&other, req).unwrap();
    }

    #[test]
    fn retired_owner_neither_blocks_others_nor_stays_owner() {
        let control = Control::default();
        let req = request();
        let x_v1 = Instance::for_bundle("official/x");
        control.configure(&x_v1, req.clone()).unwrap();
        control.publish(&x_v1).unwrap();
        // An upgrade publishes X v2, which does not configure, and retires v1.
        control
            .publish(&Instance::for_bundle("official/x"))
            .unwrap();
        x_v1.retire();
        control
            .configure(&Instance::for_bundle("official/y"), req)
            .unwrap();

        let mut x = crate::bundle::prepare::prepare_package(crate::bundle::BundleSource::new(
            "x",
            vec![crate::bundle::SourceFile::new(
                "bundle.yaml",
                b"kind: Bundle\nschema_version: 2\nidentity: { id: official/x, version: 1.0.0, publisher: official }\n".as_slice(),
            )],
        ))
        .unwrap();
        x.set_verified_trust(crate::bundle::TrustTier::Official);
        let catalog = crate::bundle::BundleCatalog::from_verified_catalogs(&[&x]).unwrap();
        assert!(catalog.is_official("official/x"));
        control.retain_owner(&catalog).unwrap();
        assert!(lock(&control.state).owner.is_none());
    }
}
