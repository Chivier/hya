use super::{AppHostRuntime, bad, map_core};
use crate::engine::{BundleApiCall, BundleApiError, HookChain, SessionEngine, SourceApis};
use crate::tool::host_runtime::{BundleApiInvocation, BundleApiResult, HostError, ports};
#[cfg(all(unix, feature = "native-v3"))]
use futures::future::BoxFuture;
use hya_domain::domain::{Event, SessionId};
use serde_json::Value;
use std::path::PathBuf;
#[cfg(test)]
use std::sync::PoisonError;

impl AppHostRuntime {
    fn is_declared_hook(&self, engine: &SessionEngine, point: &str) -> bool {
        #[cfg(test)]
        if self
            .declared_hooks
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(point)
        {
            return true;
        }
        engine.runtime_registry().declares_native_hook(point)
    }

    async fn declared_hook_chain(
        &self,
        session: Option<SessionId>,
        point: &str,
    ) -> Result<HookChain, HostError> {
        self.on_host(async move {
            let engine = self.engine()?;
            let (wd, agent) = match session {
                Some(id) => {
                    let s = &ports::SessionRead::read_projection(self, id).await?.session;
                    let wd = s
                        .workdir
                        .as_deref()
                        .filter(|w| !w.is_empty())
                        .map_or_else(|| self.default_agent.workdir.clone(), PathBuf::from);
                    let ag = s.agent.as_ref().map_or_else(
                        || self.default_agent.name.as_str().to_owned(),
                        |a| a.as_str().to_owned(),
                    );
                    (wd, ag)
                }
                None => (
                    self.default_agent.workdir.clone(),
                    self.default_agent.name.as_str().to_owned(),
                ),
            };
            let b = match session {
                Some(s) => engine.bind_session_runtime(s, &wd).await,
                None => engine.bind_root_runtime(&wd).await,
            }
            .map_err(map_core)?;
            let hooks = b.declared_hook_chain(engine.process_hooks(), &agent, point);
            if !hooks.declares(point) && !self.is_declared_hook(&engine, point) {
                return Err(bad(format!(
                    "no loaded bundle declares hook point `{point}`"
                )));
            }
            Ok(hooks)
        })
        .await
    }

    pub(in crate::app) async fn invoke_api_with_offers(
        &self,
        c: BundleApiInvocation,
    ) -> Result<(BundleApiResult, Vec<Event>), HostError> {
        self.invoke_selected_api(c, None).await
    }

    /// Call the generation in `layer` for its session, or resolve the bundle.
    pub(in crate::app) async fn invoke_selected_api(
        &self,
        c: BundleApiInvocation,
        layer: Option<(SessionId, SourceApis)>,
    ) -> Result<(BundleApiResult, Vec<Event>), HostError> {
        self.on_host(async move {
            let engine = self.engine()?;
            // A bundle's call on a session (such as mail through
            // `hya/agent-channels`) can wake that session or its parent.
            let session = layer.as_ref().map(|(s, _)| *s).or(c.session);
            let _active = session.map(|s| engine.note_bundle_activity(s));
            let call = BundleApiCall {
                bundle: c.bundle,
                method: c.method,
                session: c.session,
                path: c.path,
                query: c.query,
                body: c.body,
            };
            let out = match &layer {
                Some((session, apis)) => engine.invoke_bundle_api_layer(call, *session, apis).await,
                None => engine.invoke_bundle_api(call).await,
            };
            let out = out.map_err(|e| match e {
                BundleApiError::NotFound { .. } | BundleApiError::SessionNotFound(_) => {
                    HostError::NotFound(e.to_string())
                }
                BundleApiError::BadRequest(m) => bad(m),
                BundleApiError::MethodNotAllowed { .. } => bad(e.to_string()),
                BundleApiError::Failed { .. } | BundleApiError::Core(_) => {
                    HostError::Internal(e.to_string())
                }
            })?;
            Ok((
                BundleApiResult {
                    status: out.status,
                    body: out.body,
                },
                out.prepared_events,
            ))
        })
        .await
    }
}

impl ports::ExtensionDispatch for AppHostRuntime {
    host_on! { self;
        invoke_hook(session: Option<SessionId>, point: &'a str, input: Value) -> Option<Value> {
            Ok(self.declared_hook_chain(session, point).await?.invoke_declared_in(session, point, input).await)
        }
    }
    host_async! { self;
        has_bundle(bundle_id: &'a str) -> bool { Ok(ports::OfflineCatalogRead::get_bundle(self, bundle_id).await?.is_some()) }
        invoke_bundle_api(call: BundleApiInvocation) -> BundleApiResult { self.invoke_api_with_offers(call).await.map(|(r, _)| r) }
        has_hook(session: Option<SessionId>, point: &'a str) -> bool { Ok(self.declared_hook_chain(session, point).await?.declares(point)) }
    }
}

#[cfg(all(unix, feature = "native-v3"))]
impl crate::tool_loader::PreparedApi for AppHostRuntime {
    fn invoke<'a>(
        &'a self,
        call: BundleApiInvocation,
    ) -> BoxFuture<'a, Result<crate::tool_loader::PreparedApiReply, HostError>> {
        Box::pin(self.invoke_api_with_offers(call))
    }
}
