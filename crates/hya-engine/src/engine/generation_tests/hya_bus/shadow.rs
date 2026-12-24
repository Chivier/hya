//! Test-only linear oracles. Comparing a binding must never execute its handlers.
use super::*;
use crate::engine::{
    ApiMethod, ApiPathTemplate, ApiScope, BundleApiProvider, BundleApiReply, BundleApiRequest,
    CatalogScope, HookChain, HookPoint, NativeHook, ScopeOverlay, SourceApi,
    hya_bus::{Discovery, Match},
};
use hya_domain::domain::ProjectId;

// Declaration order is deliberately different from revision order. The same
// logical names, digest and contracts are installed in both projects.
const ROWS: [(&str, [u32; 2]); 2] = [(A, [3, 1]), (B, [3, 2])];

fn scan(accept: &[Spec], preferred: Option<&str>, visible: u8) -> Result<Discovery, Error> {
    let mut rows = Vec::new();
    for (i, (id, revisions)) in ROWS.into_iter().enumerate() {
        if visible & (1 << i) != 0 && preferred.is_none_or(|p| p == id) {
            rows.extend(revisions.map(|revision| Match {
                provider: id.to_owned(),
                spec: contract(revision),
            }));
        }
    }
    if rows.is_empty() {
        return Err(Error::Missing);
    }
    rows.retain(|row| accept.contains(&row.spec));
    let highest = rows
        .iter()
        .map(|row| row.spec.revision)
        .max()
        .ok_or(Error::Incompatible)?;
    let mut winners = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.spec.revision == highest);
    let (first, _) = winners.next().unwrap();
    let selected_index = winners.next().is_none().then_some(first);
    Ok(Discovery {
        matches: rows,
        selected_index,
    })
}

fn compare(binding: &TurnBinding, caller: u64, trusted: u8, endpoints: [&Arc<Probe>; 2]) {
    let mut wrong_schema = contract(1);
    wrong_schema.schema_sha256[0] ^= 1;
    let mut wrong_major = contract(2);
    wrong_major.major = 2;
    for accept in [
        vec![contract(1)],
        vec![contract(2)],
        vec![contract(3)],
        vec![contract(2), contract(1)],
        vec![contract(1), contract(3), contract(2)],
        vec![wrong_schema],
        vec![wrong_major],
    ] {
        for preferred in [None, Some(A), Some(B), Some("test/missing")] {
            for granted in 0..4 {
                let expected = scan(&accept, preferred, granted & trusted);
                let resolve = || {
                    binding.resolve_bus(USER, caller, &accept, preferred, |id, _| {
                        (id == A && granted & 1 != 0) || (id == B && granted & 2 != 0)
                    })
                };
                assert_eq!(resolve().map(|r| r.discovery()), expected);
                let single = resolve().and_then(|r| r.single());
                match expected {
                    Err(e) => assert_eq!(single.err(), Some(e)),
                    Ok(d) => match d.selected_index {
                        None => assert_eq!(single.err(), Some(Error::Ambiguous)),
                        Some(i) => {
                            let (selected, offer) = single.unwrap();
                            assert_eq!(selected, d.matches[i]);
                            let target: Arc<dyn Endpoint> =
                                endpoints[usize::from(selected.provider == B)].clone();
                            assert!(Arc::ptr_eq(&offer.endpoint, &target));
                        }
                    },
                }
            }
        }
    }
}

#[test]
fn scoped_lookup_matches_scan_across_policy_root_and_session_changes() {
    let runtime = RuntimeRegistry::new(ToolRegistry::default(), catalog(&[]));
    let dir = tempfile::tempdir().unwrap();
    let make_project = |name: &str, caller: u64| {
        let root = dir.path().join(name);
        let scope = CatalogScope::Project {
            id: ProjectId::new(),
            roots: vec![root.clone()],
        };
        let peers = [Arc::new(Probe::default()), Arc::new(Probe::default())];
        let mut overlay = ScopeOverlay::new(catalog(&[USER, A, B]));
        overlay.trusted_skill_roots = Some(vec![root.clone()]);
        // Insert B before A. The scan expects stable source order.
        for (i, (id, revisions)) in ROWS.into_iter().enumerate().rev() {
            overlay.project_bundle_dirs.insert(id.into(), root.join(id));
            overlay
                .bundle_sources
                .push(source(id, &peers[i], &revisions));
        }
        overlay
            .bundle_sources
            .push(source(USER, &peers[0], &[1]).with_bus_instance(caller));
        runtime.publish_scope(scope.key(), overlay).unwrap();
        (scope, peers)
    };
    let (left, [a, b]) = make_project("left", 71);
    let (right, [c, d]) = make_project("right", 72);
    let bind = |scope: &CatalogScope| {
        runtime
            .bind_for_engine(scope, &scope.roots()[0], true, None, false)
            .unwrap()
    };
    let first = bind(&left);
    let second = bind(&right);
    compare(&first, 71, 3, [&a, &b]);
    compare(&second, 72, 3, [&c, &d]);
    for (view, foreign) in [(&first, 72), (&second, 71)] {
        assert!(matches!(
            view.resolve_bus(USER, foreign, &[contract(1)], None, |_, _| true),
            Err(Error::Denied)
        ));
    }
    let session = SessionId::new();
    let override_a = Arc::new(Probe::default());
    runtime.set_session_sources(session, vec![source(A, &override_a, &ROWS[0].1)]);
    let composed = || runtime.bind_session_sources(session, bind(&left)).unwrap();
    let pinned = composed();
    compare(&pinned, 71, 3, [&override_a, &b]);
    let mut restricted = (*runtime.scope_overlay(&left.key()).unwrap()).clone();
    restricted.trusted_skill_roots = Some(vec![left.roots()[0].join(B)]);
    runtime.publish_scope(left.key(), restricted).unwrap();
    compare(&composed(), 71, 2, [&override_a, &b]);
    compare(&pinned, 71, 3, [&override_a, &b]);
    // Same project key and snapshot with an entirely different current root.
    let moved = CatalogScope::Project {
        id: left.project_id().unwrap(),
        roots: right.roots().to_vec(),
    };
    let moved_view = runtime.bind_session_sources(session, bind(&moved)).unwrap();
    compare(&moved_view, 71, 0, [&override_a, &b]);
    // The caller itself loses trust. No provider, even a trusted one, may
    // be considered, and no policy callback may reveal it to the caller.
    let mut revoked = (*runtime.scope_overlay(&left.key()).unwrap()).clone();
    revoked
        .project_bundle_dirs
        .insert(USER.into(), left.roots()[0].join(USER));
    runtime.publish_scope(left.key(), revoked).unwrap();
    assert!(matches!(
        composed().resolve_bus(USER, 71, &[contract(2)], Some(B), |_, _| unreachable!()),
        Err(Error::Denied)
    ));
    runtime.drop_scope(&left.key());
    assert!(
        runtime
            .bind_for_engine(&left, &left.roots()[0], true, None, false)
            .is_err()
    );
    compare(&bind(&right), 72, 3, [&c, &d]);
    for probe in [a, b, c, d, override_a] {
        assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn same_digest_rotations_only_retain_pinned_and_current_endpoints() {
    let runtime = RuntimeRegistry::new(ToolRegistry::default(), catalog(&[USER, A]));
    let empty = Arc::new(Probe::default());
    let template = source(A, &empty, &[]);
    let caller = source(USER, &empty, &[]);
    let mut refs = Vec::new();
    let mut pinned = None;
    for _ in 1..=6 {
        let peer = Arc::new(Probe::default());
        refs.push(Arc::downgrade(&peer));
        // All fields except the endpoint pointer are shared.
        let replacement = template.clone().with_bus(vec![Offer {
            spec: contract(1),
            endpoint: peer,
        }]);
        let publish = || {
            runtime
                .refresh(|c| c.upsert_sources(vec![caller.clone(), replacement.clone()]))
                .unwrap()
        };
        let generation = publish();
        assert_eq!(publish(), generation);
        let bound = runtime
            .bind_scoped_with_skills(&CatalogScope::Global, Path::new("."), Vec::new)
            .unwrap();
        assert_eq!(bound.generation(), generation);
        pinned.get_or_insert(bound);
    }
    let alive = || {
        refs.iter()
            .map(|p| p.upgrade().is_some())
            .collect::<Vec<_>>()
    };
    assert_eq!(alive(), [true, false, false, false, false, true]);
    let bound = pinned.unwrap();
    let (_, offer) = bound
        .resolve_bus(USER, 7, &[contract(1)], None, |_, _| true)
        .unwrap()
        .single()
        .unwrap();
    let first: Arc<dyn Endpoint> = refs[0].upgrade().unwrap();
    assert!(Arc::ptr_eq(&first, &offer.endpoint));
    drop((first, bound));
    assert_eq!(alive(), [false, false, false, false, false, true]);
    runtime
        .refresh(|c| c.upsert_sources(vec![template]))
        .unwrap();
    assert_eq!(alive(), [false; 6]);
}

// All objects deliberately declare the same ID. Only their identities distinguish
// process duplicates, different bundles and replacements with identical digests.
struct Legacy;

impl NativeHook for Legacy {
    fn id(&self) -> &str {
        "shared"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[]
    }
}

impl BundleApiProvider for Legacy {
    fn request<'a>(&'a self, _: BundleApiRequest) -> BoxFuture<'a, Result<BundleApiReply, String>> {
        panic!("shadow lookup dispatched an API");
    }
}

fn legacy_source(id: &str, handler: &Arc<Legacy>) -> RuntimeSource {
    let api = SourceApi {
        id: "lookup".into(),
        method: ApiMethod::Get,
        scope: ApiScope::Session,
        path: ApiPathTemplate::parse("/lookup").unwrap(),
        description: id.into(),
        request_schema: None,
        response_schema: None,
    };
    empty_bundle_source(id, [1; 32], Arc::new(()))
        .with_hooks(handler.clone())
        .with_apis(vec![api], handler.clone())
}

fn compare_legacy(view: &TurnBinding, a: &Arc<Legacy>, b: &Arc<Legacy>, user: &Arc<Legacy>) {
    let all = [(A, a), (B, b), (USER, user)];
    let bundles = view.bundle_catalog().bundles();
    let active = |id: &str| bundles.iter().any(|item| item.identity().id == id);
    let mut listed = Vec::new();
    for (id, handler) in all {
        if active(id) {
            listed.push(id);
            // An API snapshot holds one clone of the selected provider. Check
            // its identity without exposing the provider through the catalog.
            let refs = Arc::strong_count(handler);
            let api = view.bundle_apis(id).unwrap();
            assert_eq!(Arc::strong_count(handler), refs + 1);
            drop(api);
            assert_eq!(Arc::strong_count(handler), refs);
        } else {
            assert!(view.bundle_apis(id).is_none());
            assert!(view.bundle_hook_entries(id).is_empty());
        }
    }
    assert_eq!(
        view.published_bundle_apis()
            .iter()
            .map(|p| p.bundle.as_str())
            .collect::<Vec<_>>(),
        listed
    );

    let prefix: Arc<dyn NativeHook> = Arc::new(Legacy);
    let process = HookChain::of_hooks([prefix.clone(), prefix.clone()]);
    for agent in ["consumer", "missing"] {
        for owner in [USER, A, B, "missing"] {
            // The fixture's consumer owns no private hooks. As in the old
            // dispatcher, insert agentless bundles in catalog order, selected
            // hooks in source order, then the point owner, deduping by pointer.
            let mut expected = vec![prefix.clone(), prefix.clone()];
            let mut push = |id: &str| {
                if let Some((_, handler)) = all.iter().find(|(key, _)| *key == id && active(id)) {
                    let handler: Arc<dyn NativeHook> = (*handler).clone();
                    if !expected.iter().any(|e| Arc::ptr_eq(e, &handler)) {
                        expected.push(handler);
                    }
                }
            };
            for item in bundles {
                if item.agents().is_empty() && item.identity().id != owner {
                    push(&item.identity().id);
                }
            }
            if agent == "consumer" && active(USER) && owner != USER {
                push(A);
                push(B);
            }
            push(owner);
            let actual = view.declared_hook_chain(&process, agent, &format!("{owner}:lookup"));
            let same = |refs: &[Arc<dyn NativeHook>]| {
                actual.entries().len() == refs.len()
                    && actual
                        .entries()
                        .iter()
                        .zip(refs)
                        .all(|(l, r)| Arc::ptr_eq(l.hook(), r))
            };
            assert!(same(&expected), "{agent} {owner}");
            if expected.len() > 2 {
                expected.swap(1, 2);
                assert!(!same(&expected), "incorrect order went undetected");
            }
        }
    }
}

#[test]
fn legacy_shadow_preserves_hook_order_and_api_identity_on_republication() {
    let runtime = RuntimeRegistry::new(ToolRegistry::default(), catalog(&[USER, A, B]));
    let [a, b, user, local] = std::array::from_fn(|_| Arc::new(Legacy));
    runtime
        .refresh(|c| {
            c.upsert_sources(vec![
                legacy_source(B, &b),
                legacy_source(USER, &user),
                legacy_source(A, &a),
            ])
        })
        .unwrap();
    let bind = || {
        runtime
            .bind_scoped_with_skills(&CatalogScope::Global, Path::new("."), Vec::new)
            .unwrap()
    };
    let original = bind();
    let session = SessionId::new();
    runtime.set_session_sources(session, vec![legacy_source(A, &local)]);
    for ids in [&[USER, A, B][..], &[USER, A], &[B], &[], &[USER, B, A]] {
        runtime.publish_catalog(catalog(ids)).unwrap();
        compare_legacy(&bind(), &a, &b, &user);
        let composed = runtime.bind_session_sources(session, bind()).unwrap();
        compare_legacy(&composed, &local, &b, &user);
        compare_legacy(&original, &a, &b, &user);
    }
}

#[tokio::test]
async fn inflight_work_and_late_child_keep_their_generation_while_grants_change() {
    let (engine, runtime, _store) = make_engine(Arc::new(ProviderRouter::new())).await;
    let [old, new, other] = std::array::from_fn(|_| Arc::new(Probe::default()));
    publish(&runtime, &old, &other);
    let dir = tempfile::tempdir().unwrap();
    let parent = engine.create(create_spec(None, dir.path())).await.unwrap();
    let exact = contract(1);
    let invoke = async |session, instance, allowed: bool| {
        let mut ctx = context(session);
        ctx.caller_instance = instance;
        engine
            .invoke_bus(ctx, &exact, Some(A), vec![42], |_, _| allowed)
            .await
    };
    let pending = engine.invoke_bus(
        context(parent),
        &exact,
        Some(A),
        b"wait".to_vec(),
        |_, _| true,
    );
    let replace = async {
        old.started.notified().await;
        runtime
            .refresh(|cand| {
                cand.upsert_sources(vec![
                    source(USER, &other, &[]).with_bus_instance(70),
                    source(A, &new, &[1, 3]),
                ])
            })
            .unwrap();
        let child = engine
            .create(create_spec(Some(parent), dir.path()))
            .await
            .unwrap();
        let fresh = engine.create(create_spec(None, dir.path())).await.unwrap();
        assert_eq!(invoke(child, 70, true).await, Err(Error::Denied));
        assert_eq!(invoke(fresh, 7, true).await, Err(Error::Denied));
        let found = engine
            .discover_bus(
                child,
                USER,
                7,
                std::slice::from_ref(&exact),
                Some(A),
                |_, _| true,
            )
            .await
            .unwrap();
        assert_eq!(found.selected_index, Some(0));
        assert_eq!(invoke(child, 7, false).await, Err(Error::Missing));
        assert_eq!(old.calls.load(Ordering::SeqCst), 1);
        assert_eq!(new.calls.load(Ordering::SeqCst), 0);
        assert_eq!(invoke(child, 7, true).await.unwrap().1.payload, [1, 42]);
        assert_eq!(invoke(fresh, 70, true).await.unwrap().1.payload, [1, 42]);
        assert!(engine.cancel_service_work(parent).await);
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(pending, replace)
    })
    .await
    .unwrap();
    assert_eq!(result, Err(Error::Cancelled));
    assert_eq!(old.calls.load(Ordering::SeqCst), 2);
    assert_eq!(new.calls.load(Ordering::SeqCst), 1);
    assert_eq!(other.calls.load(Ordering::SeqCst), 0);
    assert!(!engine.has_active_service_work(parent));
}

#[tokio::test]
async fn bus_work_skips_skill_discovery_without_changing_regular_work() {
    use crate::engine::{EventBus, SessionEngine};
    use crate::tool::{
        PermissionPlane, PermissionPolicy, SkillCatalogEntry, SkillCatalogOrigin, SkillDiscovery,
    };
    use hya_store::store::SessionStore;

    // Only this registry installs the counting function. Supplying a real entry
    // also detects an accidental replacement of the ordinary workdir catalog.
    static SCANS: AtomicUsize = AtomicUsize::new(0);
    let registry = RuntimeRegistry::new(ToolRegistry::default(), catalog(&[]))
        .with_skill_discovery(
            |dir, _| {
                SCANS.fetch_add(1, Ordering::SeqCst);
                let mut found = SkillDiscovery::default();
                if let Some(dir) = dir {
                    found.skills.push(SkillCatalogEntry {
                        name: "marker".into(),
                        description: String::new(),
                        content: String::new(),
                        allowed_tools: vec![],
                        model: None,
                        path: dir.join("SKILL.md"),
                        dir: dir.into(),
                        origin: SkillCatalogOrigin::Filesystem,
                        disable_model_invocation: false,
                    });
                }
                found
            },
            Vec::new,
        );
    let runtime = Arc::new(registry);
    let (permissions, _rx) = PermissionPlane::new(PermissionPolicy::default());
    let engine = SessionEngine::new(
        SessionStore::connect(":memory:").await.unwrap(),
        Arc::new(ProviderRouter::new()),
        runtime.clone(),
        permissions,
        EventBus::new(64),
    );
    let probe = Arc::new(Probe::default());
    publish(&runtime, &probe, &probe);
    let dir = tempfile::tempdir().unwrap();
    let id = engine.create(create_spec(None, dir.path())).await.unwrap();
    let normal = engine.admit_session_scope_work(id).await.unwrap();
    assert_eq!(normal.binding().skills()[0].name, "marker");
    drop(normal);
    let generation = runtime.publication_generation();
    SCANS.store(0, Ordering::SeqCst);
    for allowed in [true, false] {
        let result = engine
            .invoke_bus(context(id), &contract(1), Some(A), vec![42], |_, _| allowed)
            .await;
        if allowed {
            assert_eq!(result.unwrap().1.payload, [1, 42]);
        } else {
            assert_eq!(result, Err(Error::Missing));
        }
        assert_eq!(SCANS.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.publication_generation(), generation);
        assert!(!engine.has_active_service_work(id));
    }
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    let normal = engine.admit_session_scope_work(id).await.unwrap();
    assert_eq!(SCANS.load(Ordering::SeqCst), 1);
    assert_eq!(normal.binding().skills()[0].name, "marker");
    assert_eq!(choose(normal.binding(), &[contract(1)]).unwrap(), A);
    assert_eq!(runtime.publication_generation(), generation);
}
