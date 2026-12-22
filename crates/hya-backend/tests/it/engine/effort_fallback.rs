//! Unsupported reasoning efforts step down per model, stay down for the
//! session, and never override what the user picked in the meantime.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use crate::engine::support;
use crate::fixtures::TestTurn as _;
use crate::provider_test_support::{FakeProvider, FakeStep};
use async_trait::async_trait;
use futures::{StreamExt as _, stream};
use hya_backend::core_kernel::CoreError;
use hya_backend::core_kernel::kernel::effort_fallback::EffortFallback;
use hya_backend::engine::{
    AgentModelConfiguration, AgentSpec, DrivenTurn, ExplicitModelRoute,
    ExplicitModelRouteCandidate, ExplicitTurnRoute, FencedSidecars, SessionEngine,
};
use hya_backend::provider::{
    Capabilities, CompletionRequest, EventStream, Provider, ProviderCatalogSnapshot, ProviderError,
    ProviderRouter, ReasoningEffort as E,
};
use hya_native_v3_wire::domain::{AgentName, Event, FinishReason, MessageId, ModelRef, SessionId};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const UP_TO_HIGH: &[E] = &[E::Low, E::Medium, E::High];
const ALL: &[E] = &[E::Minimal, E::Low, E::Medium, E::High, E::XHigh, E::Max];
const WITH_PRESETS: &[E] = &[E::Low, E::High, E::Max, E::Ultra, E::Persistent];

/// How a model refuses an effort outside `accepts`.
#[derive(Clone, Copy)]
enum Refusal {
    Status,
    InStream,
    /// `max` before the stream, any other effort in the stream.
    Mixed,
    Local,
    Parameter,
}

/// One scripted reply, used before the model starts to answer normally.
#[derive(Clone, Copy)]
enum Reply {
    Down,
    /// Accept, and have the user pick another model before the stream opens.
    PickThenOpen(&'static str),
    /// Accept, have the user pick another model, then call a tool.
    PickThenTool(&'static str),
    Tool,
}

struct Model {
    base: &'static str,
    advertises: &'static [E],
    accepts: &'static [E],
    refusal: Refusal,
    replies: Mutex<VecDeque<Reply>>,
    calls: Arc<Mutex<Vec<String>>>,
    engine: Arc<OnceLock<SessionEngine>>,
}

fn base_of(model: &ModelRef) -> &str {
    model
        .as_str()
        .split_once('#')
        .map_or(model.as_str(), |(b, _)| b)
}

#[async_trait]
impl Provider for Model {
    fn id(&self) -> &str {
        self.base
    }
    fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
        (base_of(model) == self.base).then(|| Capabilities {
            streaming_tool_calls: true,
            usage_reporting: true,
            max_context: 200_000,
            reasoning_request: !self.advertises.is_empty(),
            ..Capabilities::default()
        })
    }
    fn supports_reasoning_effort(&self, model: &ModelRef, effort: E) -> Option<bool> {
        (base_of(model) == self.base).then(|| effort == E::Off || self.advertises.contains(&effort))
    }
    async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        let label = req.reasoning.map_or("-", E::as_str);
        self.calls
            .lock()
            .unwrap()
            .push(format!("{}@{label}", self.base));
        if let Some(effort) = req.reasoning.filter(|e| !self.accepts.contains(e)) {
            let status = |message: String| ProviderError::HttpStatus {
                status: 400,
                message,
                retry_after: None,
            };
            let level = format!(
                "Invalid value: '{}'. Supported values are: 'low', 'medium', and 'high'.",
                effort.as_str()
            );
            return match self.refusal {
                Refusal::Status => Err(status(level)),
                Refusal::Mixed if effort == E::Max => Err(status(level)),
                Refusal::InStream | Refusal::Mixed => {
                    let error = ProviderError::Http(level);
                    Ok(Box::pin(stream::once(async move { Err(error) })))
                }
                Refusal::Local => Err(ProviderError::Incompatible(format!(
                    "model `{}` does not support `{}` reasoning effort (supported: low, medium, high)",
                    self.base,
                    effort.as_str()
                ))),
                Refusal::Parameter => Err(status(
                    "Unsupported parameter: 'reasoning_effort' is not supported with this model."
                        .into(),
                )),
            };
        }
        let reply = self.replies.lock().unwrap().pop_front();
        let engine = self.engine.get().unwrap().clone();
        let events = |steps: &[FakeStep]| {
            stream::iter(
                FakeProvider::materialize(steps, session, message)
                    .into_iter()
                    .map(Ok),
            )
        };
        let tool = [
            FakeStep::ToolCall {
                name: "read".into(),
                input: json!({"path": "missing.txt"}),
            },
            FakeStep::Finish(FinishReason::ToolCalls),
        ];
        match reply {
            Some(Reply::Down) => {
                return Err(ProviderError::HttpStatus {
                    status: 503,
                    message: "unavailable".into(),
                    retry_after: None,
                });
            }
            Some(Reply::PickThenOpen(pick)) => {
                engine
                    .switch_model(session, ModelRef::new(pick))
                    .await
                    .unwrap();
            }
            Some(Reply::PickThenTool(pick)) => {
                let picked = stream::once(async move {
                    engine
                        .switch_model(session, ModelRef::new(pick))
                        .await
                        .unwrap();
                })
                .filter_map(|()| async { None::<Result<Event, ProviderError>> });
                return Ok(Box::pin(picked.chain(events(&tool))));
            }
            Some(Reply::Tool) => return Ok(Box::pin(events(&tool))),
            None => {}
        }
        Ok(Box::pin(events(&[
            FakeStep::Text("ok".into()),
            FakeStep::Finish(FinishReason::Stop),
        ])))
    }
}

#[derive(Default)]
struct Rig {
    router: ProviderRouter,
    calls: Arc<Mutex<Vec<String>>>,
    engine: Arc<OnceLock<SessionEngine>>,
    fallbacks: HashMap<ModelRef, Vec<ModelRef>>,
    global: Option<E>,
}

impl Rig {
    fn model(
        mut self,
        base: &'static str,
        advertises: &'static [E],
        accepts: &'static [E],
        refusal: Refusal,
        replies: &[Reply],
    ) -> Self {
        self.router = self.router.with(Arc::new(Model {
            base,
            advertises,
            accepts,
            refusal,
            replies: Mutex::new(replies.iter().copied().collect()),
            calls: self.calls.clone(),
            engine: self.engine.clone(),
        }));
        self
    }
    fn chain(mut self, first: &str, rest: &[&str]) -> Self {
        let models = std::iter::once(&first)
            .chain(rest)
            .map(|m| ModelRef::new(*m));
        self.fallbacks
            .insert(ModelRef::new(first), models.collect());
        self
    }
    fn global(mut self, effort: E) -> Self {
        self.global = Some(effort);
        self
    }
    async fn start(self, agent: &str, model: &str) -> Fixture {
        let engine = support::engine_with_router_and_runtime(
            Arc::new(self.router),
            support::builtin_test_runtime(),
            crate::common::policy(&["Read"], &[]),
        )
        .await
        .with_global_reasoning(self.global)
        .with_model_fallbacks(self.fallbacks);
        assert!(self.engine.set(engine.clone()).is_ok());
        let dir = support::TestDir::new("effort-fallback");
        let session = support::create_root_session(&engine, agent, model, dir.path()).await;
        Fixture {
            agent: support::agent_spec(agent, model, dir.path()),
            _dir: dir,
            engine,
            session,
            calls: self.calls,
        }
    }
}

struct Fixture {
    _dir: support::TestDir,
    engine: SessionEngine,
    session: SessionId,
    agent: AgentSpec,
    calls: Arc<Mutex<Vec<String>>>,
}

impl Fixture {
    /// Run one turn and return the provider calls it made.
    async fn turn(&self) -> (Result<FinishReason, CoreError>, Vec<String>) {
        self.calls.lock().unwrap().clear();
        self.engine.admit_ok(self.session, "go".into()).await;
        let turn = self
            .engine
            .run_turn(self.session, &self.agent, CancellationToken::new());
        let end = tokio::time::timeout(Duration::from_secs(20), turn).await;
        let calls = std::mem::take(&mut *self.calls.lock().unwrap());
        let Ok(end) = end else {
            panic!("the turn never ended; it made {} calls", calls.len());
        };
        (end, calls)
    }
    async fn calls(&self) -> Vec<String> {
        let (end, calls) = self.turn().await;
        assert_eq!(end.unwrap(), FinishReason::Stop, "{calls:?}");
        calls
    }
    async fn model(&self) -> String {
        let proj = self.engine.read_projection(self.session).await.unwrap();
        proj.session.model.unwrap().to_string()
    }
    async fn warnings(&self) -> Vec<String> {
        let log = self.engine.replay(self.session).await.unwrap();
        log.iter()
            .filter_map(|env| match &env.event {
                Event::Extension {
                    bundle,
                    kind,
                    payload,
                    ..
                } => EffortFallback::parse(bundle, kind, payload),
                _ => None,
            })
            .map(|f| format!("{} {}->{}", f.model, f.requested_effort, f.effective_effort))
            .collect()
    }
}

#[tokio::test]
async fn fallback_model_steps_down_in_stream_without_touching_the_primary() {
    let fx = Rig::default()
        .model(
            "pa/a",
            ALL,
            ALL,
            Refusal::Status,
            &[Reply::Down, Reply::Down],
        )
        .model("pb/b", ALL, UP_TO_HIGH, Refusal::InStream, &[])
        .chain("pa/a#max", &["pb/b"])
        .start("build", "pa/a#max")
        .await;
    assert_eq!(
        fx.calls().await,
        ["pa/a@max", "pb/b@max", "pb/b@xhigh", "pb/b@high"]
    );
    assert_eq!(fx.warnings().await, ["pb/b max->high"]);
    assert_eq!(fx.model().await, "pa/a#max");
    // The session remembers what it learned about each model.
    assert_eq!(fx.calls().await, ["pa/a@max", "pb/b@high"]);
    assert_eq!(fx.calls().await, ["pa/a@max"]);
    assert_eq!(fx.warnings().await.len(), 1);
}

#[tokio::test]
async fn primary_effort_from_settings_survives_a_fallback_models_limit() {
    let fx = Rig::default()
        .model("pa/a", ALL, ALL, Refusal::Status, &[Reply::Down])
        .model("pb/b", ALL, UP_TO_HIGH, Refusal::Status, &[])
        .chain("pa/a", &["pb/b"])
        .global(E::Max)
        .start("build", "pa/a")
        .await;
    assert_eq!(
        fx.calls().await,
        ["pa/a@max", "pb/b@max", "pb/b@xhigh", "pb/b@high"]
    );
    assert_eq!(fx.model().await, "pa/a");
    assert_eq!(fx.warnings().await, ["pb/b max->high"]);
    assert_eq!(fx.calls().await, ["pa/a@max"]);
}

#[tokio::test]
async fn explicit_route_candidate_steps_down_in_stream() {
    let fx = Rig::default()
        .model("pa/a", ALL, ALL, Refusal::Status, &[Reply::Down])
        .model("pb/b", ALL, UP_TO_HIGH, Refusal::InStream, &[])
        .start("hya-task", "pa/a#max")
        .await;
    let prompt = fx.engine.admit_ok(fx.session, "go".into()).await;
    let binding = fx
        .engine
        .bind_session_runtime(fx.session, &fx.agent.workdir)
        .await
        .unwrap();
    let candidate = |model: &str| ExplicitModelRouteCandidate {
        model: ModelRef::new(model),
        reasoning: E::Max,
    };
    let turn = DrivenTurn {
        agent: fx.agent.clone(),
        binding,
        resolved: None,
        claim: None,
        guidance: None,
        route: Some(ExplicitTurnRoute::new(ExplicitModelRoute {
            candidates: Arc::from([candidate("pa/a"), candidate("pb/b")]),
            selected_index: 0,
        })),
        lease: None,
        admitted_prompt: Some(prompt),
    };
    let sidecars = FencedSidecars::default();
    let run = fx
        .engine
        .run_driven_turn(fx.session, turn, &sidecars, CancellationToken::new());
    tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .expect("the turn never ended")
        .unwrap();
    assert_eq!(
        *fx.calls.lock().unwrap(),
        ["pa/a@max", "pb/b@max", "pb/b@xhigh", "pb/b@high"]
    );
    assert_eq!(fx.warnings().await, ["pb/b max->high"]);
    assert_eq!(fx.model().await, "pa/a#max");
}

#[tokio::test]
async fn a_pick_during_the_turn_wins_over_the_downgrade() {
    for (reply, pick, rest) in [
        // After the downgrade was recorded, while the round streams.
        (
            Reply::PickThenTool("pb/b#low"),
            "pb/b#low",
            vec!["pb/b@low"],
        ),
        (
            Reply::PickThenTool("pa/a#low"),
            "pa/a#low",
            vec!["pa/a@low"],
        ),
        // Before the accepted request opened.
        (Reply::PickThenOpen("pb/b#low"), "pb/b#low", vec![]),
        (Reply::PickThenOpen("pa/a#low"), "pa/a#low", vec![]),
    ] {
        let fx = Rig::default()
            .model("pa/a", ALL, UP_TO_HIGH, Refusal::Status, &[reply])
            .model("pb/b", ALL, ALL, Refusal::Status, &[])
            .start("build", "pa/a#max")
            .await;
        let mut expected = vec!["pa/a@max", "pa/a@xhigh", "pa/a@high"];
        expected.extend(rest);
        assert_eq!(fx.calls().await, expected, "{pick}");
        assert_eq!(fx.model().await, pick);
        assert_eq!(fx.warnings().await, ["pa/a max->high"]);
        assert_eq!(fx.calls().await, [pick.replace('#', "@")]);
    }
}

#[tokio::test]
async fn picking_a_rejected_effort_again_tries_it_again() {
    let fx = Rig::default()
        .model("pa/a", ALL, UP_TO_HIGH, Refusal::Status, &[])
        .start("build", "pa/a#max")
        .await;
    assert_eq!(fx.calls().await, ["pa/a@max", "pa/a@xhigh", "pa/a@high"]);
    assert_eq!(fx.calls().await, ["pa/a@high"]);
    fx.engine
        .switch_model(fx.session, ModelRef::new("pa/a#max"))
        .await
        .unwrap();
    // `xhigh` is known not to work, so the retry goes straight to `high`.
    assert_eq!(fx.calls().await, ["pa/a@max", "pa/a@high"]);
    assert_eq!(fx.model().await, "pa/a#high");
    assert_eq!(fx.warnings().await, ["pa/a max->high", "pa/a max->high"]);
}

#[tokio::test]
async fn cross_model_fallbacks_survive_a_downgrade() {
    // An advertised limit applies before the first request.
    let fx = Rig::default()
        .model(
            "pa/a",
            UP_TO_HIGH,
            UP_TO_HIGH,
            Refusal::Status,
            &[Reply::Down; 3],
        )
        .model("pb/b", ALL, ALL, Refusal::Status, &[])
        .chain("pa/a#max", &["pb/b"])
        .start("build", "pa/a#max")
        .await;
    for _ in 0..2 {
        assert_eq!(fx.calls().await, ["pa/a@high", "pb/b@max"]);
    }

    // A rejection is learned on the way, whichever layer chose the effort.
    for (model, global) in [("pa/a", Some(E::Max)), ("pa/a#max", None)] {
        let mut rig = Rig::default()
            .model(
                "pa/a",
                ALL,
                UP_TO_HIGH,
                Refusal::Status,
                &[Reply::Tool, Reply::Down, Reply::Down],
            )
            .model("pb/b", ALL, ALL, Refusal::Status, &[])
            .chain(model, &["pb/b"]);
        rig.global = global;
        let fx = rig.start("build", model).await;
        let (_, first) = fx.turn().await;
        assert_eq!(
            first[..4],
            ["pa/a@max", "pa/a@xhigh", "pa/a@high", "pa/a@high"],
            "{model}"
        );
        assert!(first[4].starts_with("pb/b@"), "{model}: {first:?}");
        let later = fx.calls().await;
        assert_eq!(later[0], "pa/a@high", "{model}");
        assert!(later[1].starts_with("pb/b@"), "{model}: {later:?}");
        assert_eq!(fx.warnings().await, ["pa/a max->high"], "{model}");
    }
}

#[tokio::test]
async fn refusals_before_and_in_the_stream_rewrite_the_selector_to_what_works() {
    let fx = Rig::default()
        .model("pa/a", ALL, UP_TO_HIGH, Refusal::Mixed, &[])
        .start("build", "pa/a#max")
        .await;
    assert_eq!(fx.calls().await, ["pa/a@max", "pa/a@xhigh", "pa/a@high"]);
    assert_eq!(fx.model().await, "pa/a#high");
    let warnings = ["pa/a max->xhigh", "pa/a max->high"];
    assert_eq!(fx.warnings().await, warnings);
    assert_eq!(fx.calls().await, ["pa/a@high"]);
    assert_eq!(fx.warnings().await, warnings);
}

#[tokio::test]
async fn a_refusal_is_remembered_when_another_model_serves_the_round() {
    for (model, global, stored) in [
        ("pa/a#max", None, "pa/a#high"),
        ("pa/a", Some(E::Max), "pa/a"),
    ] {
        let mut rig = Rig::default()
            .model("pa/a", ALL, UP_TO_HIGH, Refusal::Status, &[Reply::Down; 3])
            .model("pb/b", ALL, ALL, Refusal::Status, &[Reply::Tool])
            .chain(model, &["pb/b#max"]);
        rig.global = global;
        let fx = rig.start("build", model).await;
        assert_eq!(
            fx.calls().await,
            [
                "pa/a@max",
                "pa/a@xhigh",
                "pa/a@high",
                "pb/b@max",
                "pa/a@high",
                "pb/b@max"
            ],
            "{model}"
        );
        assert_eq!(fx.calls().await, ["pa/a@high", "pb/b@max"], "{model}");
        assert_eq!(fx.model().await, stored);
        assert_eq!(fx.warnings().await, ["pa/a max->high"], "{model}");
    }
}

#[tokio::test]
async fn configured_agent_model_is_rejected_and_announced_once() {
    let fx = Rig::default()
        .model("pa/a", ALL, UP_TO_HIGH, Refusal::Status, &[])
        .model("pb/x", ALL, ALL, Refusal::Status, &[])
        .start("hya-task", "pb/x")
        .await;
    let agents = BTreeMap::from([("hya-task".into(), ModelRef::new("pa/a#max"))]);
    fx.engine
        .runtime_registry()
        .publish_agent_model_configuration(AgentModelConfiguration {
            builtin: Default::default(),
            bundles: BTreeMap::from([("hya/multi-agent".into(), agents)]),
        });
    assert_eq!(fx.calls().await, ["pa/a@max", "pa/a@xhigh", "pa/a@high"]);
    assert_eq!(fx.calls().await, ["pa/a@high"]);
    assert_eq!(fx.warnings().await, ["pa/a max->high"]);
    assert_eq!(fx.model().await, "pb/x", "an unrelated selector changed");
}

#[tokio::test]
async fn session_agent_override_is_rewritten_where_it_was_read() {
    let fx = Rig::default()
        .model("pa/a", ALL, UP_TO_HIGH, Refusal::Status, &[Reply::Tool])
        .start("hya-task", "pb/other")
        .await;
    let agent = AgentName::new("hya-task");
    fx.engine
        .set_agent_model_override(fx.session, agent, Some(ModelRef::new("pa/a#max")))
        .await
        .unwrap();
    assert_eq!(
        fx.calls().await,
        ["pa/a@max", "pa/a@xhigh", "pa/a@high", "pa/a@high"]
    );
    assert_eq!(fx.calls().await, ["pa/a@high"]);
    let proj = fx.engine.read_projection(fx.session).await.unwrap();
    assert_eq!(
        proj.session.agent_model_overrides["hya-task"],
        ModelRef::new("pa/a#high")
    );
    assert_eq!(fx.model().await, "pb/other");
    assert_eq!(fx.warnings().await, ["pa/a max->high"]);
}

#[tokio::test]
async fn minimal_steps_to_low_and_warns_once() {
    const NAMED: &[E] = &[E::Low, E::Medium, E::High, E::XHigh, E::Max];
    // Not advertised, and advertised but refused.
    for advertises in [NAMED, ALL] {
        for (model, stored) in [("pa/a#minimal", "pa/a#low"), ("pa/a", "pa/a")] {
            let fx = Rig::default()
                .model("pa/a", advertises, NAMED, Refusal::Status, &[])
                .global(E::Minimal)
                .start("build", model)
                .await;
            assert_eq!(fx.calls().await.last().unwrap(), "pa/a@low");
            assert_eq!(fx.calls().await, ["pa/a@low"]);
            assert_eq!(fx.warnings().await, ["pa/a minimal->low"]);
            assert_eq!(fx.model().await, stored);
        }
    }
}

/// The user picked the lowest level, and the model only lists higher ones.
#[tokio::test]
async fn a_pick_below_every_level_is_not_replaced_by_a_default() {
    const TOP: &[E] = &[E::Medium, E::High, E::XHigh];
    let fx = Rig::default()
        .model("pa/a", TOP, TOP, Refusal::Status, &[Reply::Tool])
        .global(E::XHigh)
        .start("build", "pa/a#low")
        .await;
    assert_eq!(fx.calls().await, ["pa/a@-", "pa/a@-"]);
    assert_eq!(fx.calls().await, ["pa/a@-"]);
    assert_eq!(fx.model().await, "pa/a#low");
    assert_eq!(fx.warnings().await, ["pa/a low->none"]);
}

#[tokio::test]
async fn an_explicit_turn_model_owned_by_the_session_is_rewritten() {
    for by_agent in [false, true] {
        let fx = Rig::default()
            .model("pa/a", ALL, UP_TO_HIGH, Refusal::Status, &[Reply::Tool])
            .start("build", "pa/a")
            .await;
        let pick = ModelRef::new("pa/a#max");
        let explicit = || async {
            // As a command turn with a `model` does.
            fx.engine
                .switch_model(fx.session, pick.clone())
                .await
                .unwrap();
            fx.calls.lock().unwrap().clear();
            fx.engine.admit_ok(fx.session, "go".into()).await;
            let turn = fx.engine.run_turn_with_external_dirs_and_guidance(
                fx.session,
                &fx.agent,
                CancellationToken::new(),
                &[],
                None,
                Some(pick.clone()),
            );
            tokio::time::timeout(Duration::from_secs(20), turn)
                .await
                .expect("the turn never ended")
                .unwrap();
            std::mem::take(&mut *fx.calls.lock().unwrap())
        };
        if by_agent {
            // A session update stores its model for the agent too.
            fx.engine
                .set_agent_model_override(fx.session, AgentName::new("build"), Some(pick.clone()))
                .await
                .unwrap();
        }
        assert_eq!(
            explicit().await,
            ["pa/a@max", "pa/a@xhigh", "pa/a@high", "pa/a@high"]
        );
        assert_eq!(fx.model().await, "pa/a#high");
        assert_eq!(fx.calls().await, ["pa/a@high"], "by_agent={by_agent}");
        assert_eq!(fx.warnings().await, ["pa/a max->high"]);
        // Naming the effort again tries it again.
        assert_eq!(explicit().await, ["pa/a@max", "pa/a@high"]);
        assert_eq!(fx.model().await, "pa/a#high");
        assert_eq!(fx.calls().await, ["pa/a@high"]);
    }
}

#[tokio::test]
async fn a_catalog_limit_ends_when_the_catalog_changes() {
    // With the newer catalog the model takes every level, or still refuses some.
    for (accepts, expected, warnings) in [
        (ALL, vec!["pa/a@max"], 1),
        (UP_TO_HIGH, vec!["pa/a@max", "pa/a@xhigh", "pa/a@high"], 2),
    ] {
        let rig = Rig::default();
        let (calls, engine) = (rig.calls.clone(), rig.engine.clone());
        let fx = rig
            .model("pa/a", UP_TO_HIGH, accepts, Refusal::Status, &[])
            .global(E::Max)
            .start("build", "pa/a")
            .await;
        for _ in 0..2 {
            assert_eq!(fx.calls().await, ["pa/a@high"]);
            assert_eq!(fx.warnings().await, ["pa/a max->high"]);
        }
        let newer = Rig {
            calls,
            engine,
            ..Rig::default()
        }
        .model("pa/a", ALL, accepts, Refusal::Status, &[]);
        fx.engine.publish_provider_catalog(
            Arc::new(newer.router),
            Arc::new(ProviderCatalogSnapshot::build([], [], None)),
        );
        fx.engine.rebind_session_generation(fx.session).unwrap();
        assert_eq!(fx.calls().await, expected);
        assert_eq!(fx.warnings().await.len(), warnings);
        // What the provider itself refused is remembered.
        assert_eq!(fx.calls().await, [*expected.last().unwrap()]);
        assert_eq!(fx.warnings().await.len(), warnings);
    }
}

#[tokio::test]
async fn a_refused_parameter_ends_the_turn_after_one_request() {
    let fx = Rig::default()
        .model("pa/a", ALL, &[], Refusal::Parameter, &[])
        .start("build", "pa/a#max")
        .await;
    let (end, calls) = fx.turn().await;
    assert!(matches!(end, Err(CoreError::Provider(_))), "{end:?}");
    assert_eq!(calls, ["pa/a@max"]);
    assert_eq!(fx.model().await, "pa/a#max");
    assert!(fx.warnings().await.is_empty());
}

#[tokio::test]
async fn a_codecs_local_refusal_steps_down() {
    let fx = Rig::default()
        .model("pa/a", ALL, UP_TO_HIGH, Refusal::Local, &[])
        .start("build", "pa/a#xhigh")
        .await;
    assert_eq!(fx.calls().await, ["pa/a@xhigh", "pa/a@high"]);
    assert_eq!(fx.model().await, "pa/a#high");
    assert_eq!(fx.warnings().await, ["pa/a xhigh->high"]);
}

/// Failover and defaults carry `ultra` and `persistent` to models without them.
#[tokio::test]
async fn ultra_and_persistent_step_to_max_on_other_models() {
    for (top, primary) in [(E::Ultra, "pa/a#ultra"), (E::Persistent, "pa/a#persistent")] {
        let label = top.as_str();
        // Not advertised, and advertised but refused by the codec.
        for (advertises, tried) in [(ALL, None), (WITH_PRESETS, Some(label))] {
            let fx = Rig::default()
                .model(
                    "pa/a",
                    WITH_PRESETS,
                    WITH_PRESETS,
                    Refusal::Local,
                    &[Reply::Down],
                )
                .model("pb/b", advertises, ALL, Refusal::Local, &[])
                .chain(primary, &["pb/b"])
                .start("build", primary)
                .await;
            let mut expected = vec![format!("pa/a@{label}")];
            expected.extend(tried.map(|e| format!("pb/b@{e}")));
            expected.push("pb/b@max".into());
            assert_eq!(fx.calls().await, expected);
            assert_eq!(fx.warnings().await, [format!("pb/b {label}->max")]);
            assert_eq!(fx.model().await, primary);
        }

        let fx = Rig::default()
            .model("pa/a", ALL, UP_TO_HIGH, Refusal::Local, &[])
            .global(top)
            .start("build", "pa/a")
            .await;
        assert_eq!(fx.calls().await, ["pa/a@max", "pa/a@xhigh", "pa/a@high"]);
        assert_eq!(fx.warnings().await, [format!("pa/a {label}->high")]);
    }
}

#[tokio::test]
async fn a_model_without_reasoning_gets_no_effort_and_a_warning() {
    let fx = Rig::default()
        .model("pa/a", &[], &[], Refusal::Local, &[Reply::Tool])
        .start("build", "pa/a#ultra")
        .await;
    assert_eq!(fx.calls().await, ["pa/a@-", "pa/a@-"]);
    assert_eq!(fx.warnings().await, ["pa/a ultra->none"]);
    assert_eq!(fx.model().await, "pa/a#ultra");
}

/// As for a Claude model without thinking, whose codec has no level to send.
#[tokio::test]
async fn an_effort_the_codec_refuses_at_every_level_is_omitted() {
    let fx = Rig::default()
        .model("pa/a", ALL, &[], Refusal::Local, &[Reply::Tool])
        .start("build", "pa/a#high")
        .await;
    assert_eq!(
        fx.calls().await,
        ["pa/a@high", "pa/a@medium", "pa/a@low", "pa/a@-", "pa/a@-"]
    );
    assert_eq!(fx.calls().await, ["pa/a@-"]);
    assert_eq!(fx.model().await, "pa/a#high");
    assert_eq!(fx.warnings().await, ["pa/a high->none"]);
}

#[tokio::test]
async fn a_refused_none_is_omitted_and_never_raised() {
    for refusal in [Refusal::Local, Refusal::Status, Refusal::InStream] {
        let fx = Rig::default()
            .model("pa/a", UP_TO_HIGH, UP_TO_HIGH, refusal, &[Reply::Tool])
            .global(E::High)
            .start("build", "pa/a#none")
            .await;
        assert_eq!(fx.calls().await, ["pa/a@none", "pa/a@-", "pa/a@-"]);
        assert_eq!(fx.calls().await, ["pa/a@-"]);
        assert_eq!(fx.model().await, "pa/a#none");
        assert_eq!(fx.warnings().await, ["pa/a none->none"]);
    }
}

#[tokio::test]
async fn exhausting_the_chain_reports_the_providers_error() {
    for refusal in [Refusal::Status, Refusal::InStream] {
        let fx = Rig::default()
            .model("pa/a", ALL, &[], refusal, &[])
            .start("build", "pa/a#high")
            .await;
        let (end, calls) = fx.turn().await;
        assert!(matches!(end, Err(CoreError::Provider(_))), "{end:?}");
        assert_eq!(calls, ["pa/a@high", "pa/a@medium", "pa/a@low"]);
        assert_eq!(fx.model().await, "pa/a#high");
        assert!(fx.warnings().await.is_empty());
    }
}
