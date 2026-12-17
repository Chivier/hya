//! One turn's route choices and failure policy. Policy is independent of the kernel loop.
//! A final outcome is published once, after all attempts in one step have finished.
use super::super::locks::lock;
use crate::core_kernel::CoreError;
use crate::engine::hooks::NativeProviderAttemptError;
use crate::provider::{ModelRouting, ProviderError, ReasoningEffort, router::ResolvedRoute};
use crate::tool::host_runtime::{TurnRouteFailureClass, TurnRouteOutcome};
use hya_domain::domain::ModelRef;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExplicitModelRouteCandidate {
    pub model: ModelRef,
    pub reasoning: ReasoningEffort,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExplicitModelRoute {
    pub candidates: Arc<[ExplicitModelRouteCandidate]>,
    pub selected_index: usize,
}

#[derive(Default)]
struct ExplicitRouteState {
    step: u32,
    candidate_index: Option<usize>,
    pending_failure: Option<TurnRouteFailureClass>,
    outcomes: Vec<TurnRouteOutcome>,
}

#[derive(Clone)]
pub struct ExplicitTurnRoute {
    route: ExplicitModelRoute,
    state: Arc<Mutex<ExplicitRouteState>>,
}

impl ExplicitTurnRoute {
    pub fn new(route: ExplicitModelRoute) -> Self {
        Self {
            route,
            state: Arc::default(),
        }
    }

    pub fn outcomes(&self) -> Vec<TurnRouteOutcome> {
        lock(&self.state).outcomes.clone()
    }

    pub(super) fn plan(&self) -> &ExplicitModelRoute {
        &self.route
    }

    pub(super) fn begin_attempt(&self, idx: usize) {
        let mut st = lock(&self.state);
        if st.candidate_index.is_none() {
            st.pending_failure = None;
        }
        st.candidate_index = Some(idx);
    }

    pub(super) fn set_selected(&self, idx: usize, pending: Option<TurnRouteFailureClass>) {
        let mut st = lock(&self.state);
        (st.candidate_index, st.pending_failure) = (Some(idx), pending);
    }

    pub(super) fn finalize(&self, failure: Option<TurnRouteFailureClass>) -> Result<(), CoreError> {
        let mut st = lock(&self.state);
        let Some(idx) = st.candidate_index.take() else {
            return Ok(());
        };
        let (step, pending) = (st.step, st.pending_failure.take());
        st.step = st.step.saturating_add(1);
        let cand = self.route.candidates.get(idx).ok_or_else(|| {
            CoreError::Invalid("explicit route selected candidate is out of bounds".into())
        })?;
        st.outcomes.push(TurnRouteOutcome {
            step,
            candidate_index: u32::try_from(idx).unwrap_or(u32::MAX),
            model: cand.model.clone(),
            reasoning: cand.reasoning.as_str().to_string(),
            failure_class: failure.or(pending).unwrap_or(TurnRouteFailureClass::None),
        });
        Ok(())
    }
}

pub(super) fn provider_route_failure_class(e: &ProviderError) -> TurnRouteFailureClass {
    use TurnRouteFailureClass as C;
    match e {
        ProviderError::Transport(_) => C::Transport,
        ProviderError::HttpStatus { status: 429, .. } => C::RateLimited,
        ProviderError::HttpStatus {
            status: 500..=599, ..
        } => C::Server,
        ProviderError::HttpStatus { .. }
        | ProviderError::Json(_)
        | ProviderError::Http(_)
        | ProviderError::StreamInterrupted(_) => C::Http,
        ProviderError::UnknownModel(_) => C::UnknownModel,
        ProviderError::AuthExpired { .. } => C::Auth,
        ProviderError::Incompatible(_) => C::Incompatible,
        ProviderError::Encode(_) => C::Internal,
        ProviderError::Decode(_) => C::Decode,
    }
}

pub(super) fn core_route_failure_class(
    e: &CoreError,
    cancel: &CancellationToken,
) -> TurnRouteFailureClass {
    match e {
        CoreError::Provider(e) => provider_route_failure_class(e),
        CoreError::Cancelled if cancel.is_cancelled() => TurnRouteFailureClass::Cancelled,
        CoreError::Cancelled => TurnRouteFailureClass::Aborted,
        _ => TurnRouteFailureClass::Internal,
    }
}

pub(super) fn can_advance(e: &ProviderError) -> bool {
    e.is_retryable_before_stream() || matches!(e, ProviderError::UnknownModel(_))
}

pub(super) fn can_failover_account(e: &ProviderError) -> bool {
    matches!(
        e,
        ProviderError::HttpStatus { status, .. } if matches!(*status, 401 | 403 | 429 | 500..=599)
    ) || matches!(
        e,
        ProviderError::AuthExpired { .. } | ProviderError::Transport(_) | ProviderError::Http(_)
    )
}

fn provider_error_class(e: &ProviderError) -> &'static str {
    match e {
        ProviderError::HttpStatus { status: 429, .. } => "rate_limited",
        ProviderError::AuthExpired { .. }
        | ProviderError::HttpStatus {
            status: 401 | 403, ..
        } => "auth",
        ProviderError::HttpStatus { status, .. } if (500..=599).contains(status) => "server",
        ProviderError::HttpStatus { status, .. } if (400..500).contains(status) => {
            "invalid_request"
        }
        ProviderError::Transport(_) => "transport",
        ProviderError::UnknownModel(_) => "unknown_model",
        ProviderError::Incompatible(_) => "incompatible",
        ProviderError::Encode(_) => "encode",
        ProviderError::Decode(_) => "decode",
        ProviderError::StreamInterrupted(_) => "stream_interrupted",
        ProviderError::Http(_) | ProviderError::Json(_) | ProviderError::HttpStatus { .. } => {
            "http"
        }
    }
}

/// Host-generated sanitized provider error summary for hook ABI payloads.
/// Never copies raw upstream HTTP error bodies or raw transport/auth diagnostics.
pub(super) fn sanitized_provider_error_summary(e: &ProviderError) -> String {
    let class = provider_error_class(e);
    match e {
        ProviderError::HttpStatus {
            status,
            retry_after,
            ..
        } => match retry_after {
            Some(d) => format!("HTTP {status} ({class}, retry_after={}s)", d.as_secs()),
            None => format!("HTTP {status} ({class})"),
        },
        ProviderError::AuthExpired { .. } => {
            format!("authentication expired or rejected ({class})")
        }
        ProviderError::Transport(_) => format!("provider transport error ({class})"),
        ProviderError::UnknownModel(_) => format!("unknown model ({class})"),
        ProviderError::Incompatible(_) => format!("incompatible provider request ({class})"),
        ProviderError::Encode(_) => format!("request encoding failed ({class})"),
        ProviderError::Decode(_) => format!("provider response decode failed ({class})"),
        ProviderError::StreamInterrupted(_) => format!("provider stream interrupted ({class})"),
        ProviderError::Http(_) => format!("provider HTTP error ({class})"),
        ProviderError::Json(_) => format!("provider JSON error ({class})"),
    }
}

pub(super) fn classify_attempt_error(
    e: &ProviderError,
    attempt_id: String,
) -> NativeProviderAttemptError {
    let error_class = provider_error_class(e);
    let http_status = match e {
        ProviderError::HttpStatus { status, .. } => Some(u32::from(*status)),
        _ => None,
    };
    let retry_after_secs = e.retry_after().map(|d| d.as_secs());
    let message = sanitized_provider_error_summary(e);
    NativeProviderAttemptError {
        error_class: error_class.to_owned(),
        http_status,
        retry_after_secs,
        message,
        attempt_id,
    }
}

pub(super) struct TurnRoutes {
    router: Arc<dyn ModelRouting>,
    resolved: HashMap<ModelRef, Option<Arc<ResolvedRoute>>>,
}

impl TurnRoutes {
    pub(super) fn new(router: Arc<dyn ModelRouting>) -> Self {
        Self {
            router,
            resolved: HashMap::new(),
        }
    }
    pub(super) fn router(&self) -> &dyn ModelRouting {
        self.router.as_ref()
    }
    pub(super) fn cached(&self, model: &ModelRef) -> Option<&ResolvedRoute> {
        self.resolved.get(model)?.as_deref()
    }

    pub(super) fn resolve(&mut self, model: &ModelRef) -> Option<Arc<ResolvedRoute>> {
        if let Some(r) = self.resolved.get(model) {
            return r.clone();
        }
        let r = self.router.route(model);
        self.resolved.insert(model.clone(), r.clone());
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallbacks_report_one_outcome_per_step_across_route_clones() -> Result<(), CoreError> {
        use TurnRouteFailureClass::{Cancelled, RateLimited, Server};
        let route = ExplicitTurnRoute::new(ExplicitModelRoute {
            candidates: Arc::from([
                ExplicitModelRouteCandidate {
                    model: ModelRef::new("one/model"),
                    reasoning: ReasoningEffort::Low,
                },
                ExplicitModelRouteCandidate {
                    model: ModelRef::new("two/model"),
                    reasoning: ReasoningEffort::High,
                },
            ]),
            selected_index: 0,
        });
        let observed = route.clone();
        route.begin_attempt(0);
        route.set_selected(0, Some(RateLimited));
        route.begin_attempt(1);
        route.set_selected(1, Some(RateLimited));
        route.finalize(None)?;
        observed.finalize(Some(Cancelled))?;
        route.begin_attempt(1);
        route.set_selected(1, Some(Server));
        route.finalize(Some(Cancelled))?;
        route.begin_attempt(1);
        route.finalize(None)?;
        let entries = observed.outcomes();
        assert_eq!(entries.len(), 3);
        for (i, entry) in entries.iter().enumerate() {
            assert_eq!(entry.step as usize, i);
            assert_eq!(entry.candidate_index, 1);
            assert_eq!(entry.model, route.plan().candidates[1].model);
            assert_eq!(entry.reasoning, ReasoningEffort::High.as_str());
        }
        assert_eq!(entries[0].failure_class, RateLimited);
        assert_eq!(entries[1].failure_class, Cancelled);
        assert_eq!(entries[2].failure_class, TurnRouteFailureClass::None);
        Ok(())
    }

    #[test]
    fn account_failover_and_model_selection_use_distinct_failure_classes() {
        let model = ProviderError::UnknownModel("unavailable".into());
        assert!(can_advance(&model));
        assert!(!can_failover_account(&model));
        let limited = ProviderError::HttpStatus {
            status: 429,
            message: "raw provider diagnostic".into(),
            retry_after: Some(std::time::Duration::from_secs(6)),
        };
        assert!(can_failover_account(&limited));
        assert_eq!(
            provider_route_failure_class(&limited),
            TurnRouteFailureClass::RateLimited
        );
        let info = classify_attempt_error(&limited, "attempt".into());
        assert_eq!(info.http_status, Some(429));
        assert_eq!(info.retry_after_secs, Some(6));
        assert_eq!(info.message, "HTTP 429 (rate_limited, retry_after=6s)");
    }
}
