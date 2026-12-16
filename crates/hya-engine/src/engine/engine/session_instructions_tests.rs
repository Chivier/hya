#![allow(clippy::unwrap_used)]

use crate::fixtures::TestTurn as _;
use std::sync::Arc;

use hya_domain::domain::{AgentName, Event, ModelRef, Projection, SessionId};
use sha2::{Digest as _, Sha256};

use crate::engine::{
    AgentSpec, CreateSession, EventBus, MAX_SESSION_INSTRUCTIONS_BYTES, SessionEngine,
};
use crate::provider::ProviderRouter;
use crate::provider_test_support::FakeProvider;
use crate::tool::{PermissionPlane, PermissionPolicy};

const OWN: &str = "Built-in agent instructions here.";
const FIRST: &str = "First client instruction.\nKeep its exact text.";
const SECOND: &str = "Replacement client instruction.";

async fn fixture() -> (SessionEngine, Arc<FakeProvider>, AgentSpec) {
    let provider = Arc::new(FakeProvider::scripted_turns(vec![]));
    let engine = SessionEngine::new(
        crate::store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(provider.clone())),
        crate::engine::test_support::runtime(crate::engine::test_support::stand_in_registry()),
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::default(),
    )
    .with_pure_context(true);
    let agent = AgentSpec {
        name: AgentName::new("resident"),
        model: ModelRef::new("fake"),
        system_prompt: OWN.into(),
        workdir: std::env::temp_dir(),
        reasoning: None,
    };
    (engine, provider, agent)
}

fn spec(agent: &AgentSpec, parent: Option<SessionId>) -> CreateSession {
    crate::fixtures::project(
        parent,
        agent.name.clone(),
        agent.model.clone(),
        agent.workdir.to_string_lossy().into_owned(),
    )
}

async fn run(engine: &SessionEngine, session: SessionId, agent: &AgentSpec) {
    engine.admit_ok(session, "Hello".into()).await;
    engine.run_turn_ok(session, agent).await;
}

#[tokio::test]
async fn session_instructions_change_system_prompt_and_digest_without_inheriting() {
    let (engine, provider, agent) = fixture().await;
    let root = engine
        .create_with_instructions(
            None,
            spec(&agent, None),
            None,
            false,
            None,
            Some(FIRST.into()),
        )
        .await
        .unwrap();
    let baseline = engine.create(spec(&agent, None)).await.unwrap();
    run(&engine, baseline, &agent).await;
    run(&engine, root, &agent).await;
    assert!(
        !engine
            .set_session_instructions(root, Some(FIRST.into()))
            .await
            .unwrap()
    );
    assert!(
        engine
            .set_session_instructions(root, Some(SECOND.into()))
            .await
            .unwrap()
    );
    run(&engine, root, &agent).await;

    let child_agent = AgentSpec {
        name: AgentName::new("reviewer"),
        system_prompt: "Only the child agent says this.".into(),
        ..agent.clone()
    };
    let child = engine.create(spec(&child_agent, Some(root))).await.unwrap();
    run(&engine, child, &child_agent).await;
    assert_eq!(
        engine
            .store()
            .read_projection_shared(child)
            .await
            .unwrap()
            .session
            .instructions,
        None
    );

    let store = engine.store();
    let events = store.replay_page(root, 0, 0).await.unwrap();
    let projected = store.read_projection_shared(root).await.unwrap();
    assert_eq!(projected.session.instructions.as_deref(), Some(SECOND));
    assert_eq!(
        Projection::from_events(&events).session.instructions,
        projected.session.instructions
    );
    let initial = projected.session.initial_context.as_deref().unwrap();
    let digests: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::TurnBindingRecorded { system_sha256, .. } => Some(system_sha256.as_str()),
            _ => None,
        })
        .collect();
    let instruction_events: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::SessionInstructionsSet { text, .. } => Some(text.as_deref()),
            _ => None,
        })
        .collect();
    assert_eq!(instruction_events, [Some(FIRST), Some(SECOND)]);
    assert!(matches!(events[0].event, Event::SessionCreated { .. }));
    assert!(matches!(
        events[1].event,
        Event::SessionInstructionsSet { .. }
    ));

    let requests = provider.requests();
    let systems: Vec<_> = requests
        .iter()
        .map(|req| req.system.as_deref().unwrap())
        .collect();
    let [plain, first, second, child_system] = systems.as_slice() else {
        panic!(
            "expected four captured model requests, got {}",
            systems.len()
        );
    };
    let baseline_projection = store.read_projection_shared(baseline).await.unwrap();
    let baseline_initial = baseline_projection
        .session
        .initial_context
        .as_deref()
        .unwrap();
    let suffix = format!("\n\n{OWN}\n\n{baseline_initial}");
    let kernel = plain
        .strip_suffix(&suffix)
        .unwrap_or_else(|| panic!("baseline system prompt {plain:?} does not end with {suffix:?}"));
    assert!(!kernel.is_empty());
    assert_eq!(*first, format!("{kernel}\n\n{OWN}\n\n{FIRST}\n\n{initial}"));
    assert_eq!(
        *second,
        format!("{kernel}\n\n{OWN}\n\n{SECOND}\n\n{initial}")
    );
    assert_eq!(
        digests,
        [first, second].map(|text| format!("{:x}", Sha256::digest(text.as_bytes())))
    );
    assert_ne!(digests[0], digests[1]);
    assert!(child_system.contains(&child_agent.system_prompt));
    assert!(!child_system.contains(FIRST) && !child_system.contains(SECOND));

    assert!(engine.set_session_instructions(root, None).await.unwrap());
    assert!(!engine.set_session_instructions(root, None).await.unwrap());
    run(&engine, root, &agent).await;
    let requests = provider.requests();
    let cleared = requests.last().unwrap().system.as_deref().unwrap();
    assert_eq!(cleared, format!("{kernel}\n\n{OWN}\n\n{initial}"));
    let events = store.replay_page(root, 0, 0).await.unwrap();
    assert_eq!(Projection::from_events(&events).session.instructions, None);
    assert_eq!(
        store
            .read_projection_shared(root)
            .await
            .unwrap()
            .session
            .instructions,
        None
    );
}

#[tokio::test]
async fn session_instructions_validate_utf8_bytes_before_writing() {
    let (engine, _, agent) = fixture().await;
    let exact = "é".repeat(MAX_SESSION_INSTRUCTIONS_BYTES / 2);
    let over = format!("{exact}a");
    let session = SessionId::new();
    for invalid in [String::new(), over.clone()] {
        assert!(
            engine
                .create_with_instructions(
                    Some(session),
                    spec(&agent, None),
                    None,
                    false,
                    None,
                    Some(invalid)
                )
                .await
                .is_err()
        );
        assert!(!engine.store().session_exists(session).await.unwrap());
    }
    engine
        .create_with_instructions(
            Some(session),
            spec(&agent, None),
            None,
            false,
            None,
            Some(exact.clone()),
        )
        .await
        .unwrap();
    for invalid in [String::new(), over] {
        assert!(
            engine
                .set_session_instructions(session, Some(invalid))
                .await
                .is_err()
        );
    }
    assert_eq!(
        engine
            .store()
            .read_projection_shared(session)
            .await
            .unwrap()
            .session
            .instructions,
        Some(exact)
    );
}

#[tokio::test]
async fn turn_templates_are_scoped_to_the_lifetime_of_one_engine_family() {
    let (engine, _, agent) = fixture().await;
    let (other, _, _) = fixture().await;
    let caches = Arc::downgrade(&engine.turn_caches);
    let clone = engine.clone();
    let s = engine.create(spec(&agent, None)).await.unwrap();
    run(&engine, s, &agent).await;
    let (agents, tools, prompts) = clone.turn_caches.counts();
    assert!(agents > 0 && tools > 0 && prompts > 0);
    assert_eq!(other.turn_caches.counts(), (0, 0, 0));
    drop(engine);
    assert!(caches.upgrade().is_some());
    drop(clone);
    assert!(caches.upgrade().is_none());
}
