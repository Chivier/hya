use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

pub use crate::bundle::{ApiMethod, ApiPathTemplate, ApiScope};
use crate::core_kernel::CoreError;
use crate::storage::UsageReader;
use futures::future::BoxFuture;
use hya_domain::domain::{
    AgentName, Event, ModelRef, OutputSplit, SessionId, SessionUsage, UsagePurpose, UsageTotals,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const MAX_USAGE_REPORT_SESSIONS: usize = 512;
pub const MAX_BUNDLE_API_BODY_BYTES: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageScope {
    Session,
    #[default]
    Tree,
    Root,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct UsageTotalsReport {
    #[serde(flatten)]
    pub totals: UsageTotals,
    pub split: OutputSplit,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct UsageReport {
    pub by_model: BTreeMap<ModelRef, UsageTotalsReport>,
    pub by_purpose: BTreeMap<UsagePurpose, UsageTotalsReport>,
    pub total: UsageTotalsReport,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionUsageRow {
    pub session: SessionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentName>,
    pub usage: UsageReport,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionUsageReport {
    pub session: SessionId,
    pub scope: UsageScope,
    pub root: SessionId,
    pub sessions: Vec<SessionUsageRow>,
    pub total: UsageReport,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct SourceApi {
    pub id: String,
    pub method: ApiMethod,
    pub scope: ApiScope,
    pub path: ApiPathTemplate,
    pub description: String,
    pub request_schema: Option<Value>,
    pub response_schema: Option<Value>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct BundleApiCall {
    pub bundle: String,
    pub method: ApiMethod,
    pub session: Option<SessionId>,
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub body: Value,
}
#[derive(Clone, Debug, PartialEq)]
pub struct BundleApiRequest {
    pub api: String,
    pub method: ApiMethod,
    pub path: String,
    pub path_params: BTreeMap<String, String>,
    pub query: BTreeMap<String, String>,
    pub body: Value,
    pub session: Option<SessionId>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct BundleApiReply {
    pub status: u16,
    pub body: Value,
}
#[derive(Clone, Debug, PartialEq)]
pub struct BundleApiOutcome {
    pub api: String,
    pub status: u16,
    pub body: Value,
    pub prepared_events: Vec<Event>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct PublishedBundleApis {
    pub bundle: String,
    pub apis: Vec<SourceApi>,
}

impl From<UsageTotals> for UsageTotalsReport {
    fn from(totals: UsageTotals) -> Self {
        Self {
            totals,
            split: totals.output_split(),
        }
    }
}

impl From<&SessionUsage> for UsageReport {
    fn from(u: &SessionUsage) -> Self {
        let by_model = u.by_model.iter().map(|(m, t)| (m.clone(), (*t).into()));
        let by_purpose = u.by_purpose.iter().map(|(p, t)| (*p, (*t).into()));
        Self {
            by_model: by_model.collect(),
            by_purpose: by_purpose.collect(),
            total: u.total().into(),
        }
    }
}

pub trait HostSessionReads: Send + Sync {
    fn session_usage<'a>(
        &'a self,
        session: SessionId,
        scope: UsageScope,
    ) -> BoxFuture<'a, Result<SessionUsageReport, CoreError>>;
}

#[derive(Clone)]
pub struct StoreSessionReads(Arc<dyn UsageReader>);

impl StoreSessionReads {
    pub fn new(store: impl UsageReader + 'static) -> Self {
        Self(Arc::new(store))
    }
}

impl HostSessionReads for StoreSessionReads {
    fn session_usage<'a>(
        &'a self,
        s: SessionId,
        sc: UsageScope,
    ) -> BoxFuture<'a, Result<SessionUsageReport, CoreError>> {
        Box::pin(async move { session_usage_report(self.0.as_ref(), s, sc).await })
    }
}

pub async fn session_usage_report(
    store: &dyn UsageReader,
    session: SessionId,
    scope: UsageScope,
) -> Result<SessionUsageReport, CoreError> {
    if !store.session_exists(session).await? {
        return Err(CoreError::Invalid(format!("unknown session {session}")));
    }
    let mut root = session;
    if scope == UsageScope::Root {
        let mut seen = BTreeSet::from([session]);
        for _ in 0..MAX_USAGE_REPORT_SESSIONS {
            match store.read_projection_shared(root).await?.session.parent {
                Some(p) if seen.insert(p) => root = p,
                _ => break,
            }
        }
    }
    let mut children: HashMap<SessionId, Vec<SessionId>> = HashMap::new();
    if scope != UsageScope::Session {
        for env in store.replay_tree(root).await? {
            if let Event::SessionCreated {
                session: s,
                parent: Some(p),
                ..
            } = env.event
            {
                children.entry(p).or_default().push(s);
            }
        }
    }
    let mut q = VecDeque::from([root]);
    let mut seen = BTreeSet::from([root]);
    let (mut sessions, mut merged, mut truncated) = (Vec::new(), SessionUsage::default(), false);
    while let Some(cur) = q.pop_front() {
        if sessions.len() >= MAX_USAGE_REPORT_SESSIONS {
            truncated = true;
            break;
        }
        let proj = store.read_projection_shared(cur).await?;
        let st = &proj.session;
        for &c in children.get(&cur).into_iter().flatten() {
            if seen.insert(c) {
                q.push_back(c);
            }
        }
        merged.merge(&st.usage);
        sessions.push(SessionUsageRow {
            session: cur,
            parent: st.parent,
            agent: st.agent.clone(),
            usage: (&st.usage).into(),
        });
    }
    Ok(SessionUsageReport {
        session,
        scope,
        root,
        sessions,
        total: (&merged).into(),
        truncated,
    })
}

impl BundleApiCall {
    pub(crate) fn scope(&self) -> ApiScope {
        if self.session.is_some() {
            ApiScope::Session
        } else {
            ApiScope::Global
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BundleApiError {
    #[error("session not found: {0}")]
    SessionNotFound(SessionId),
    #[error("bundle `{bundle}` serves no {scope} API endpoint at `{path}`")]
    NotFound {
        bundle: String,
        scope: ApiScope,
        path: String,
    },
    #[error("bundle `{bundle}` endpoint `{path}` does not allow {method} (allowed: {})", allow.iter().map(|m| m.as_str()).collect::<Vec<_>>().join(", "))]
    MethodNotAllowed {
        bundle: String,
        path: String,
        method: ApiMethod,
        allow: Vec<ApiMethod>,
    },
    #[error("bad bundle API request: {0}")]
    BadRequest(String),
    #[error("API endpoint `{api}` of bundle `{bundle}` failed: {detail}")]
    Failed {
        bundle: String,
        api: String,
        detail: String,
    },
    #[error(transparent)]
    Core(#[from] CoreError),
}

pub trait BundleApiProvider: Send + Sync {
    fn request<'a>(
        &'a self,
        req: BundleApiRequest,
    ) -> BoxFuture<'a, Result<BundleApiReply, String>>;
    fn request_with_offers<'a>(
        &'a self,
        req: BundleApiRequest,
    ) -> BoxFuture<'a, Result<(BundleApiReply, Vec<Event>), String>> {
        Box::pin(async move { Ok((self.request(req).await?, Vec::new())) })
    }
}

#[derive(Clone)]
pub struct SourceApis {
    pub(crate) apis: Vec<SourceApi>,
    pub(crate) provider: Arc<dyn BundleApiProvider>,
    pub(crate) _owner: Option<Arc<dyn crate::engine::RuntimeSourceOwner>>,
}

impl SourceApis {
    pub fn from_provider(apis: Vec<SourceApi>, provider: Arc<dyn BundleApiProvider>) -> Self {
        Self {
            apis,
            provider,
            _owner: None,
        }
    }
    pub fn apis(&self) -> &[SourceApi] {
        &self.apis
    }
    pub(crate) fn route(
        &self,
        bundle: &str,
        method: ApiMethod,
        scope: ApiScope,
        path: &str,
        segs: &[String],
    ) -> Result<(&SourceApi, BTreeMap<String, String>), BundleApiError> {
        let mut allow = BTreeSet::new();
        for api in self.apis.iter().filter(|a| a.scope == scope) {
            if let Some(params) = api.path.match_segments(segs) {
                if api.method == method {
                    return Ok((api, params));
                }
                allow.insert(api.method);
            }
        }
        let (bundle, path) = (bundle.into(), path.into());
        Err(if allow.is_empty() {
            BundleApiError::NotFound {
                bundle,
                scope,
                path,
            }
        } else {
            let allow = allow.into_iter().collect();
            BundleApiError::MethodNotAllowed {
                bundle,
                path,
                method,
                allow,
            }
        })
    }
    pub async fn invoke(&self, call: BundleApiCall) -> Result<BundleApiOutcome, BundleApiError> {
        let segs =
            crate::bundle::split_request_path(&call.path).map_err(BundleApiError::BadRequest)?;
        if !call.body.is_null() {
            let sz = serde_json::to_vec(&call.body)
                .map_err(|e| BundleApiError::BadRequest(e.to_string()))?
                .len();
            if sz > MAX_BUNDLE_API_BODY_BYTES {
                return Err(BundleApiError::BadRequest(format!(
                    "request body is {sz} bytes; at most {MAX_BUNDLE_API_BODY_BYTES} are accepted"
                )));
            }
        }
        let (api, path_params) =
            self.route(&call.bundle, call.method, call.scope(), &call.path, &segs)?;
        let api_id = api.id.clone();
        let fail = |detail| BundleApiError::Failed {
            bundle: call.bundle.clone(),
            api: api_id.clone(),
            detail,
        };
        let req = BundleApiRequest {
            api: api_id.clone(),
            method: call.method,
            path: call.path,
            path_params,
            query: call.query,
            body: call.body,
            session: call.session,
        };
        let (reply, prepared_events) =
            self.provider.request_with_offers(req).await.map_err(fail)?;
        let st = reply.status;
        if !(200..=599).contains(&st) {
            return Err(fail(format!("status {st} is outside 200..=599")));
        }
        if matches!(st, 204 | 205 | 304) && !reply.body.is_null() {
            return Err(fail(format!("status {st} must not carry a body")));
        }
        Ok(BundleApiOutcome {
            api: api_id,
            status: st,
            body: reply.body,
            prepared_events,
        })
    }
}
