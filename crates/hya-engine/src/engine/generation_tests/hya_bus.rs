//! Real catalog composition, session bindings and dispatch; no transport involved.
use super::{create_spec, empty_bundle_source, make_engine};
use crate::bundle::{AgentRole, BundleCatalog};
use crate::engine::hya_bus::{CallContext, Endpoint, Error, Offer, Spec};
use crate::engine::{AgentCatalog, RuntimeRegistry, RuntimeSource, TurnBinding};
use crate::provider::ProviderRouter;
use crate::tool::ToolRegistry;
use futures::future::BoxFuture;
use hya_domain::domain::SessionId;
use std::cell::Cell;
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const USER: &str = "test/consumer";
const A: &str = "test/a";
const B: &str = "test/b";

#[derive(Default)]
struct Probe {
    calls: AtomicUsize,
    started: Notify,
    echo: bool,
}

impl Endpoint for Probe {
    fn execute<'a>(
        &'a self,
        ctx: CallContext,
        spec: &'a Spec,
        mut body: Vec<u8>,
    ) -> BoxFuture<'a, Result<Vec<u8>, Error>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            if body == b"wait" {
                ctx.cancel.cancelled().await;
                return Err(Error::Cancelled);
            }
            if !self.echo {
                body.insert(0, spec.revision as u8);
            }
            Ok(body)
        })
    }
}

fn contract(revision: u32) -> Spec {
    Spec {
        namespace: "demo/text".into(),
        operation: "normalize".into(),
        major: 1,
        revision,
        schema_sha256: [revision as u8; 32],
    }
}

fn source(id: &str, probe: &Arc<Probe>, revisions: &[u32]) -> RuntimeSource {
    empty_bundle_source(id, [1; 32], Arc::new(()))
        .with_bus_instance(match id {
            USER => 7,
            A => 8,
            _ => 9,
        })
        .with_bus(
            revisions
                .iter()
                .map(|&r| Offer {
                    spec: contract(r),
                    endpoint: probe.clone(),
                })
                .collect(),
        )
}

fn catalog(ids: &[&str]) -> Arc<AgentCatalog> {
    let bundles: Vec<_> = ids
        .iter()
        .map(|id| {
            let mut b = crate::engine::test_support::agents::agent_bundle(
                (*id).into(),
                "1.0.0",
                "v1".into(),
                crate::engine::test_support::agents::prepared_agent("consumer", AgentRole::Main),
            );
            if *id != USER {
                b.agents.clear();
            }
            b
        })
        .collect();
    Arc::new(AgentCatalog::new(Arc::new(BundleCatalog::from_prepared(&bundles).unwrap())).unwrap())
}

fn publish(runtime: &RuntimeRegistry, a: &Arc<Probe>, b: &Arc<Probe>) {
    runtime
        .refresh(|cand| {
            cand.replace_catalog(catalog(&[USER, A, B]));
            cand.upsert_sources(vec![
                source(USER, a, &[]),
                source(A, a, &[1, 3]),
                source(B, b, &[2, 4]),
            ])
        })
        .unwrap();
}

fn choose(binding: &TurnBinding, want: &[Spec]) -> Result<String, Error> {
    binding
        .resolve_bus(USER, 7, want, None, |_, _| true)?
        .single()
        .map(|(row, _)| row.provider)
}

fn context(session: SessionId) -> CallContext {
    CallContext {
        session,
        caller: USER.into(),
        caller_instance: 7,
        deadline_mono_ns: 0,
        cancel: CancellationToken::new(),
    }
}

#[test]
fn catalog_only_and_composed_snapshots_have_independent_directories() {
    let runtime = RuntimeRegistry::new(ToolRegistry::default(), catalog(&[]));
    let (a, b) = (Arc::new(Probe::default()), Arc::new(Probe::default()));
    publish(&runtime, &a, &b);
    let bind = || runtime.bind_turn(Path::new(".")).unwrap();
    let first = bind();
    let want = [contract(1), contract(2)];
    assert_eq!(choose(&first, &want).unwrap(), B);
    runtime.publish_catalog(catalog(&[USER, A])).unwrap();
    let second = bind();
    assert_eq!(choose(&second, &want).unwrap(), A);
    assert_eq!(choose(&first, &want).unwrap(), B);
    assert_eq!(choose(&second, &[contract(2)]), Err(Error::Incompatible));
    let session = SessionId::new();
    runtime.set_session_sources(session, vec![source(A, &a, &[4])]);
    let third = runtime.bind_session_sources(session, bind()).unwrap();
    assert_eq!(choose(&third, &want), Err(Error::Incompatible));
    assert_eq!(choose(&third, &[contract(4)]).unwrap(), A);
    assert_eq!(choose(&bind(), &want).unwrap(), A);
    assert_eq!(
        a.calls.load(Ordering::SeqCst) + b.calls.load(Ordering::SeqCst),
        0
    );
}

#[test]
fn invalid_publication_does_not_replace_view_and_equal_digest_replacement_is_distinct() {
    let runtime = RuntimeRegistry::new(ToolRegistry::default(), catalog(&[]));
    let probe = Arc::new(Probe::default());
    publish(&runtime, &probe, &probe);
    let bind = || runtime.bind_turn(Path::new(".")).unwrap();
    let first = bind();
    let owned = runtime
        .published_bundle_sources()
        .into_iter()
        .find(|s| s.id().configured_id() == A)
        .unwrap();
    assert_eq!(
        runtime
            .refresh(|cand| cand.upsert_sources(vec![owned.clone()]))
            .unwrap(),
        first.generation()
    );
    for revs in [vec![1, 1], vec![0]] {
        assert!(
            runtime
                .refresh(|cand| cand.upsert_sources(vec![source(A, &probe, &revs)]))
                .is_err()
        );
        assert_eq!(bind().generation(), first.generation());
    }
    let caller = runtime
        .published_bundle_sources()
        .into_iter()
        .find(|s| s.id().configured_id() == USER)
        .unwrap();
    let previous = caller.clone();
    let rotated = runtime
        .refresh(|c| c.upsert_sources(vec![caller.with_bus_instance(10)]))
        .unwrap();
    assert_ne!(rotated, first.generation());
    assert_eq!(choose(&first, &[contract(1)]).unwrap(), A);
    assert_eq!(choose(&bind(), &[contract(1)]), Err(Error::Denied));
    assert!(
        bind()
            .resolve_bus(USER, 10, &[contract(1)], None, |_, _| true)
            .is_ok()
    );
    runtime
        .refresh(|c| c.upsert_sources(vec![previous]))
        .unwrap();
    let new = Arc::new(Probe::default());
    let replacement = owned.with_bus(vec![Offer {
        spec: contract(1),
        endpoint: new,
    }]);
    assert_ne!(
        runtime
            .refresh(|cand| cand.upsert_sources(vec![replacement]))
            .unwrap(),
        first.generation()
    );
    assert_eq!(choose(&first, &[contract(3)]).unwrap(), A);
    assert_eq!(choose(&bind(), &[contract(3)]), Err(Error::Incompatible));
}

#[test]
fn offer_and_accept_limits_are_inclusive() {
    let runtime = RuntimeRegistry::new(ToolRegistry::default(), catalog(&[USER, A]));
    let probe = Arc::new(Probe::default());
    let revisions: Vec<_> = (1..=65).collect();
    let generation = runtime
        .refresh(|c| {
            c.upsert_sources(vec![
                source(USER, &probe, &[]),
                source(A, &probe, &revisions[..64]),
            ])
        })
        .unwrap();
    assert!(
        runtime
            .refresh(|c| c.upsert_sources(vec![source(A, &probe, &revisions)]))
            .is_err()
    );
    let binding = runtime.bind_turn(Path::new(".")).unwrap();
    assert_eq!(binding.generation(), generation);
    let discover = |accept: &[Spec]| {
        binding
            .resolve_bus(USER, 7, accept, None, |_, _| true)
            .map(|r| r.discovery())
    };
    let accept: Vec<_> = (56..=64).map(contract).collect();
    let d = discover(&accept[1..]).unwrap();
    assert_eq!(d.matches.len(), 8);
    assert_eq!(d.matches[d.selected_index.unwrap()].spec.revision, 64);
    assert_eq!(discover(&accept), Err(Error::Limit));
    assert_eq!(discover(&[]), Err(Error::Invalid));
}

#[test]
fn names_are_checked_on_publication_and_discovery() {
    let runtime = RuntimeRegistry::new(ToolRegistry::default(), catalog(&[USER, A]));
    let probe = Arc::new(Probe::default());
    let provider = |spec: Spec| {
        source(A, &probe, &[]).with_bus(vec![Offer {
            spec,
            endpoint: probe.clone(),
        }])
    };
    let longest = Spec {
        namespace: "a".repeat(64),
        operation: "b".repeat(64),
        ..contract(1)
    };
    let generation = runtime
        .refresh(|c| c.upsert_sources(vec![source(USER, &probe, &[]), provider(longest.clone())]))
        .unwrap();
    let bind = || runtime.bind_turn(Path::new(".")).unwrap();
    assert_eq!(choose(&bind(), std::slice::from_ref(&longest)).unwrap(), A);
    let invalid = ["host", "hya", "host/ops", "hya/core"].map(|root| Spec {
        namespace: root.into(),
        ..contract(1)
    });
    for spec in invalid.into_iter().chain([
        Spec {
            namespace: "a".repeat(65),
            ..longest.clone()
        },
        Spec {
            operation: "b".repeat(65),
            ..longest.clone()
        },
    ]) {
        assert_eq!(
            choose(&bind(), std::slice::from_ref(&spec)),
            Err(Error::Invalid)
        );
        assert!(
            runtime
                .refresh(|c| c.upsert_sources(vec![provider(spec)]))
                .is_err()
        );
        assert_eq!(bind().generation(), generation);
    }
    for namespace in ["hosted", "hya-tools", "demo/hya", "demo/host"] {
        let spec = Spec {
            namespace: namespace.into(),
            operation: "host".into(),
            ..contract(1)
        };
        runtime
            .refresh(|c| c.upsert_sources(vec![provider(spec.clone())]))
            .unwrap();
        assert_eq!(choose(&bind(), &[spec]).unwrap(), A);
    }
}

#[test]
fn visibility_before_version_and_no_order_based_tie_break() {
    let runtime = RuntimeRegistry::new(ToolRegistry::default(), catalog(&[]));
    let probe = Arc::new(Probe::default());
    publish(&runtime, &probe, &probe);
    runtime
        .refresh(|c| c.upsert_sources(vec![source(B, &probe, &[1, 2])]))
        .unwrap();
    let b = runtime.bind_turn(Path::new(".")).unwrap();
    let discover = |want: &[Spec], pref: Option<&str>, visible: bool| {
        b.resolve_bus(USER, 7, want, pref, |_, _| visible)
            .map(|r| r.discovery())
    };
    let mut bad = contract(1);
    bad.major = 2;
    assert_eq!(discover(&[bad.clone()], None, false), Err(Error::Missing));
    assert_eq!(discover(&[bad], None, true), Err(Error::Incompatible));
    let mut mismatch = contract(1);
    mismatch.schema_sha256 = [0; 32];
    assert_eq!(discover(&[mismatch], None, true), Err(Error::Incompatible));
    assert_eq!(
        discover(&[contract(1)], Some("test/no"), true),
        Err(Error::Missing)
    );
    assert_eq!(
        discover(&[contract(1), contract(1)], None, true),
        Err(Error::Invalid)
    );
    let d = discover(&[contract(1)], None, true).unwrap();
    assert_eq!(d.matches.len(), 2);
    assert_eq!(d.selected_index, None);
    assert_eq!(choose(&b, &[contract(1)]), Err(Error::Ambiguous));
    let visible = b
        .resolve_bus(USER, 7, &[contract(1)], None, |id, _| id == A)
        .unwrap()
        .discovery();
    assert_eq!(visible.matches.len(), 1);
    assert_eq!(visible.matches[visible.selected_index.unwrap()].provider, A);
    assert_eq!(choose(&b, &[contract(1), contract(2)]).unwrap(), B);
    assert_eq!(
        discover(&[contract(1)], Some(B), true)
            .unwrap()
            .selected_index,
        Some(0)
    );
    assert!(matches!(
        b.resolve_bus("test/no", 7, &[contract(1)], None, |_, _| true),
        Err(Error::Denied)
    ));
    assert!(matches!(
        b.resolve_bus(A, 8, &[contract(1)], Some(A), |_, _| true),
        Err(Error::Missing)
    ));
}

#[test]
fn index_only_visits_requested_operation_and_does_not_truncate() {
    let probe = Arc::new(Probe::default());
    let ids: Vec<_> = (0..64).map(|i| format!("test/p{i}")).collect();
    let all: Vec<_> = std::iter::once(USER)
        .chain(ids.iter().map(String::as_str))
        .collect();
    let runtime = RuntimeRegistry::new(ToolRegistry::default(), catalog(&all));
    let spec = |i: usize| Spec {
        operation: format!("op{i}"),
        ..contract(1)
    };
    let mut sources = vec![source(USER, &probe, &[])];
    for (i, id) in ids.iter().enumerate() {
        let mut rows: Vec<_> = (i * 16..(i + 1) * 16)
            .map(|j| Offer {
                spec: spec(j),
                endpoint: probe.clone(),
            })
            .collect();
        rows.push(Offer {
            spec: contract(1),
            endpoint: probe.clone(),
        });
        sources.push(source(id, &probe, &[]).with_bus(rows));
    }
    runtime.refresh(|c| c.upsert_sources(sources)).unwrap();
    let b = runtime.bind_turn(Path::new(".")).unwrap();
    let count = Cell::new(0);
    for i in 0..1024 {
        let selected = b
            .resolve_bus(USER, 7, &[spec(i)], None, |_, _| {
                count.set(count.get() + 1);
                true
            })
            .unwrap()
            .single()
            .unwrap()
            .0;
        assert_eq!(selected.provider, ids[i / 16]);
    }
    assert_eq!(count.get(), 1024);
    assert!(matches!(
        b.resolve_bus(USER, 7, &[contract(1)], None, |_, _| true),
        Err(Error::Limit)
    ));
    let discover = |visible: usize| {
        b.resolve_bus(USER, 7, &[contract(1)], None, |id, _| {
            ids[..visible].iter().any(|x| x == id)
        })
        .map(|r| r.discovery())
    };
    let d = discover(32).unwrap();
    assert_eq!(d.matches.len(), 32);
    assert_eq!(d.selected_index, None);
    assert_eq!(discover(33), Err(Error::Limit));
}

#[tokio::test]
async fn payload_limit_applies_before_dispatch_and_after_response() {
    let (engine, runtime, _store) = make_engine(Arc::new(ProviderRouter::new())).await;
    let echo = Arc::new(Probe {
        echo: true,
        ..Probe::default()
    });
    let prepend = Arc::new(Probe::default());
    publish(&runtime, &echo, &prepend);
    let dir = tempfile::tempdir().unwrap();
    let id = engine.create(create_spec(None, dir.path())).await.unwrap();
    let body = vec![0; crate::engine::hya_bus::MAX_PAYLOAD];
    let (_, reply) = engine
        .invoke_bus(context(id), &contract(1), None, body.clone(), |_, _| true)
        .await
        .unwrap();
    assert_eq!(reply, body);
    assert_eq!(
        engine
            .invoke_bus(
                context(id),
                &contract(1),
                None,
                vec![0; body.len() + 1],
                |_, _| true
            )
            .await,
        Err(Error::Limit)
    );
    assert_eq!(echo.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        engine
            .invoke_bus(context(id), &contract(2), None, body, |_, _| true)
            .await,
        Err(Error::Limit)
    );
    assert_eq!(prepend.calls.load(Ordering::SeqCst), 1);
    assert!(!engine.has_active_service_work(id));
}

#[tokio::test]
async fn exact_dispatch_after_discovery_and_session_cancellation() {
    let (engine, runtime, _store) = make_engine(Arc::new(ProviderRouter::new())).await;
    let (a, b) = (Arc::new(Probe::default()), Arc::new(Probe::default()));
    publish(&runtime, &a, &b);
    let dir = tempfile::tempdir().unwrap();
    let id = engine.create(create_spec(None, dir.path())).await.unwrap();
    let want = [contract(1), contract(2)];
    let d = engine
        .discover_bus(id, USER, 7, &want, None, |_, _| true)
        .await
        .unwrap();
    assert_eq!(d.matches[d.selected_index.unwrap()].provider, B);
    assert!(!engine.has_active_service_work(id));
    assert_eq!(
        engine
            .invoke_bus(context(id), &want[0], None, vec![42], |_, _| false)
            .await,
        Err(Error::Missing)
    );
    let (selected, result) = engine
        .invoke_bus(context(id), &want[0], None, vec![42], |_, _| true)
        .await
        .unwrap();
    assert_eq!(selected.provider, A);
    assert_eq!(result, [1, 42]);
    assert_eq!(a.calls.load(Ordering::SeqCst), 1);
    assert_eq!(b.calls.load(Ordering::SeqCst), 0);
    let ctx = context(id);
    let parent = ctx.cancel.clone();
    let work = engine.invoke_bus(ctx, &want[1], None, b"wait".to_vec(), |_, _| true);
    let abort = async {
        b.started.notified().await;
        assert!(engine.has_active_service_work(id));
        assert!(engine.cancel_service_work(id).await);
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(work, abort)
    })
    .await
    .unwrap();
    assert_eq!(result, Err(Error::Cancelled));
    assert!(!parent.is_cancelled());
    assert_eq!(b.calls.load(Ordering::SeqCst), 1);
    assert!(!engine.has_active_service_work(id));
}

#[test]
fn catalog_only_refresh_hides_old_api_and_hooks_on_new_binding_only() {
    use crate::engine::{
        ApiMethod, ApiPathTemplate, ApiScope, BundleApiProvider, BundleApiReply, BundleApiRequest,
        HookChain, HookPoint, NativeHook, SourceApi,
    };

    struct Legacy;

    impl NativeHook for Legacy {
        fn id(&self) -> &str {
            A
        }
        fn hook_points(&self) -> &[HookPoint] {
            &[]
        }
    }

    impl BundleApiProvider for Legacy {
        fn request<'a>(
            &'a self,
            _: BundleApiRequest,
        ) -> BoxFuture<'a, Result<BundleApiReply, String>> {
            Box::pin(async { Err("discovery must not dispatch".into()) })
        }
    }

    let api = SourceApi {
        id: "lookup".into(),
        method: ApiMethod::Get,
        scope: ApiScope::Session,
        path: ApiPathTemplate::parse("/lookup").unwrap(),
        description: "test".into(),
        request_schema: None,
        response_schema: None,
    };
    let provider = Arc::new(Legacy);
    let a = empty_bundle_source(A, [1; 32], Arc::new(()))
        .with_hooks(provider.clone())
        .with_apis(vec![api], provider);
    let runtime = RuntimeRegistry::new(ToolRegistry::default(), catalog(&[A]));
    runtime.refresh(|c| c.upsert_sources(vec![a])).unwrap();
    let original = runtime.bind_turn(Path::new(".")).unwrap();
    runtime.publish_catalog(catalog(&[])).unwrap();
    let new = runtime.bind_turn(Path::new(".")).unwrap();
    let prefix = HookChain::new(Vec::new());
    for (binding, expected) in [(&original, 1), (&new, 0)] {
        assert_eq!(binding.bundle_hook_entries(A).len(), expected);
        assert_eq!(
            binding
                .declared_hook_chain(&prefix, "main", "test/a:echo")
                .entries()
                .len(),
            expected
        );
        assert_eq!(binding.published_bundle_apis().len(), expected);
        assert_eq!(binding.bundle_apis(A).is_some(), expected == 1);
    }
}

mod shadow;
