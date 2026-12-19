//! `WorkflowCatalog::from_bundles` precedence, revision folding, multi-root
//! scope rules, and bundle Workflow asset validation over prepared bundles.

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use hya_bus::bundle::Bundle;
use hya_workflow_core::{
    WorkflowCatalog, WorkflowCatalogOwner, WorkflowCatalogRoots, WorkflowControlError,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "hya-workflow-catalog-{label}-{}-{nonce}-{seq}",
        std::process::id()
    ))
}

fn write_workflow(dir: &Path, stem: &str, name: &str, directive: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join(format!("{stem}.hya.md")),
        format!(
            "---\nkind: Workflow\nname: {name}\ndescription: {name} fixture.\ninputs:\n  request: Request.\nnodes:\n  execute:\n    agent: hya-task\n    directive: {directive} {{{{input.request}}}}\n---\nflowchart TD\n  execute\n"
        ),
    )
    .unwrap();
}

fn workflow_bundle(bundle_id: &str, workflow_id: &str, prompt: &str) -> Bundle {
    let mut bundle = asset_bundle(
        bundle_id,
        "catalog-worker",
        "",
        workflow_id,
        &format!("workflows/{workflow_id}.hya.md"),
        &format!(
            "---\nkind: Workflow\nname: {workflow_id}\ndescription: Installed.\nnodes:\n  run: {{ agent: catalog-worker, directive: Run. }}\n---\nflowchart TD\n  run\n"
        ),
    );
    bundle.agents[0].prompt = Some(prompt.into());
    bundle.agents[0].prompt_digest = Some(format!("{:x}", Sha256::digest(prompt)));
    bundle.digest = format!(
        "{:x}",
        Sha256::digest(format!("{}:{prompt}", bundle.digest))
    );
    bundle
}

fn prepared_agent(agent: &str, spawns: &[&str]) -> Value {
    json!({
        "id": agent, "role":"subagent", "model_policy": {}, "resource_view": {},
        "can_spawn": spawns, "hook_refs": [],
    })
}

fn asset_bundle(
    bundle_id: &str,
    agent: &str,
    spawns: &str,
    asset_id: &str,
    asset_path: &str,
    source: &str,
) -> Bundle {
    let spawns = if spawns.is_empty() {
        vec![]
    } else {
        vec![spawns]
    };
    serde_json::from_value(json!({
        "format_version":5,
        "identity":{"id":bundle_id,"version":"1.0.0","publisher":"hya"},
        "digest": format!("{:x}", Sha256::digest(source)),
        "agents":[prepared_agent(agent, &spawns)],
        "tools":[], "skills":[], "mcp":[], "hooks":[], "schemas":[], "apis":[],
        "permission_modes":[],
        "extensions":[{
            "local_id":asset_id, "stable_id":format!("bundle:{bundle_id}/extension/{asset_id}"),
            "source_path":asset_path, "digest":format!("{:x}", Sha256::digest(source)),
            "content":source, "aliases":[],
        }],
    }))
    .unwrap()
}

fn bundles(installed: Bundle) -> Vec<Bundle> {
    let source = include_str!("../../../workflows/plan-impl-review.hya.md");
    let mut first_party = asset_bundle(
        "hya/workflow",
        "hya-pir-planner",
        "",
        "plan-impl-review",
        "workflows/plan-impl-review.hya.md",
        source,
    );
    for agent in ["hya-pir-implementer", "hya-pir-reviewer"] {
        first_party
            .agents
            .push(serde_json::from_value(prepared_agent(agent, &[])).unwrap());
    }
    vec![installed, first_party]
}

#[test]
fn catalog_precedence_and_folded_bundle_revisions() {
    let project = temp_dir("prec-proj");
    let proj_wf = project.join(".hya/workflows");
    let user_wf = temp_dir("prec-user");
    write_workflow(&proj_wf, "collision", "collision", "PROJECT");
    write_workflow(&user_wf, "collision", "collision", "USER");
    let old_bundles = bundles(workflow_bundle("hya/cat-inst", "collision", "OLD"));
    let roots = || WorkflowCatalogRoots::new(vec![proj_wf.clone()], Some(user_wf.clone()));

    // Precedence: Project > User > Installed, while qualified refs bypass bare shadowing.
    let cat = WorkflowCatalog::from_bundles(roots(), &old_bundles);
    assert!(matches!(
        cat.resolve("collision").unwrap().owner(),
        WorkflowCatalogOwner::Project
    ));
    let inst_ref = "bundle:hya/cat-inst/workflow/collision";
    assert!(matches!(
        cat.resolve(inst_ref).unwrap().owner(),
        WorkflowCatalogOwner::Installed { bundle_id } if bundle_id == "hya/cat-inst"
    ));
    assert!(matches!(
        cat.resolve("plan-impl-review").unwrap().owner(),
        WorkflowCatalogOwner::FirstParty { bundle_id } if bundle_id == "hya/workflow"
    ));

    std::fs::remove_file(proj_wf.join("collision.hya.md")).unwrap();
    assert!(matches!(
        WorkflowCatalog::from_bundles(roots(), &old_bundles)
            .resolve("collision")
            .unwrap()
            .owner(),
        WorkflowCatalogOwner::User
    ));
    std::fs::remove_file(user_wf.join("collision.hya.md")).unwrap();
    assert!(matches!(
        WorkflowCatalog::from_bundles(roots(), &old_bundles)
            .resolve("collision")
            .unwrap()
            .owner(),
        WorkflowCatalogOwner::Installed { .. }
    ));

    // A bundle agent prompt change folds into the revision.
    let new_bundles = bundles(workflow_bundle("hya/cat-inst", "collision", "NEW"));
    let revision = |bundles: &[Bundle]| {
        WorkflowCatalog::from_bundles(roots(), bundles)
            .resolve(inst_ref)
            .unwrap()
            .identity()
            .revision
    };
    assert_ne!(revision(&old_bundles), revision(&new_bundles));

    let _ = std::fs::remove_dir_all(project);
    let _ = std::fs::remove_dir_all(user_wf);
}

#[test]
fn multi_root_catalog_dedupes_by_source_and_name_first_root_wins() {
    let root_a = temp_dir("scope-a");
    let root_b = temp_dir("scope-b");
    let wf_a = root_a.join(".hya/workflows");
    let wf_b = root_b.join(".hya/workflows");
    write_workflow(&wf_a, "same", "root-a-same", "A SAME");
    write_workflow(&wf_b, "same", "root-b-same", "B SAME");
    write_workflow(&wf_a, "unique-a", "shared-name", "A SHARED");
    write_workflow(&wf_b, "unique-b", "shared-name", "B SHARED");
    write_workflow(&wf_b, "gamma", "gamma", "GAMMA");

    let cat = WorkflowCatalog::from_bundles(
        WorkflowCatalogRoots::new(vec![wf_a.clone(), wf_b.clone()], None),
        &[],
    );
    assert_eq!(
        cat.summaries()
            .into_iter()
            .map(|i| i.name)
            .collect::<Vec<_>>(),
        ["root-a-same", "shared-name", "gamma"]
    );
    for name in ["root-a-same", "shared-name"] {
        assert!(
            cat.resolve(name)
                .unwrap()
                .display_path()
                .starts_with(&wf_a.display().to_string()),
            "{name}"
        );
    }
    assert!(matches!(
        cat.resolve("root-b-same"),
        Err(WorkflowControlError::NotFound { .. })
    ));

    let _ = std::fs::remove_dir_all(root_a);
    let _ = std::fs::remove_dir_all(root_b);
}

fn stage(agent: &str) -> String {
    format!(
        "---\nkind: Workflow\nname: demo\ndescription: Demo.\nnodes:\n  run: {{ agent: {agent}, directive: Run. }}\n---\nflowchart TD\n  run\n"
    )
}

#[test]
fn bad_bundle_workflow_sources_are_invalid_rows_beside_valid_ones() {
    let valid = workflow_bundle("acme/valid", "fine", "Work.");
    let cases = [
        (
            "acme/syntax",
            "w",
            "demo",
            "workflows/demo.hya.md",
            "not a Workflow".to_string(),
            "Workflow",
        ),
        (
            "acme/rename",
            "w",
            "demo",
            "workflows/demo.hya.md",
            stage("w").replace("name: demo", "name: other"),
            "declares `other`",
        ),
        (
            "acme/path",
            "w",
            "demo",
            "workflows/elsewhere.hya.md",
            stage("w"),
            "must be at `workflows/demo.hya.md`",
        ),
        (
            "acme/stranger",
            "w",
            "demo",
            "workflows/demo.hya.md",
            stage("stranger"),
            "missing reachable Agent `stranger` referenced by `stage:run`",
        ),
        (
            "acme/helper",
            "w",
            "demo",
            "workflows/demo.hya.md",
            stage("w"),
            "missing reachable Agent `helper` referenced by `agent:w`",
        ),
    ];
    for (bundle_id, agent, id, path, source, expected) in cases {
        let spawns = if bundle_id == "acme/helper" {
            "helper"
        } else {
            ""
        };
        let bad = asset_bundle(bundle_id, agent, spawns, id, path, &source);
        let bundles = [bad, valid.clone()];
        let catalog =
            WorkflowCatalog::from_bundles(WorkflowCatalogRoots::new(Vec::new(), None), &bundles);
        let summaries = catalog.summaries();
        let error = summaries[0].error.as_deref().unwrap_or_default();
        assert!(error.contains(expected), "{bundle_id}: {error}");
        assert_eq!(summaries[0].name, "demo", "{bundle_id}");
        assert_eq!(summaries[0].path, format!("{bundle_id}:{path}"));
        assert_eq!(summaries[1].error, None, "{bundle_id}");
        let qualified = format!("bundle:{bundle_id}/workflow/demo");
        for reference in ["demo", qualified.as_str()] {
            assert!(
                matches!(catalog.resolve(reference), Err(WorkflowControlError::InvalidSource(detail)) if detail.contains(expected)),
                "{bundle_id} {reference}"
            );
        }
        assert!(catalog.resolve("fine").is_ok());
    }
}

#[test]
fn a_bare_name_two_bundles_ship_reports_ambiguity_and_resolves_qualified() {
    let one = workflow_bundle("acme/one", "demo", "One.");
    let two = asset_bundle(
        "acme/two",
        "other-worker",
        "",
        "demo",
        "workflows/demo.hya.md",
        &stage("other-worker"),
    );
    let bundles = [one, two];
    let catalog =
        WorkflowCatalog::from_bundles(WorkflowCatalogRoots::new(Vec::new(), None), &bundles);
    let summaries = catalog.summaries();
    assert_eq!(summaries.len(), 2, "both colliding bundle workflows listed");
    assert_eq!(
        summaries
            .iter()
            .filter_map(|row| row.source.as_ref().map(|s| s.as_str()))
            .collect::<Vec<_>>(),
        [
            "bundle:acme/one/workflow/demo",
            "bundle:acme/two/workflow/demo"
        ]
    );
    match catalog.resolve("demo") {
        Err(WorkflowControlError::Ambiguous { name, sources }) => {
            assert_eq!(name, "demo");
            assert_eq!(
                sources,
                [
                    "bundle:acme/one/workflow/demo",
                    "bundle:acme/two/workflow/demo"
                ]
            );
        }
        other => panic!("expected Ambiguous error, got {:?}", other.err()),
    }
    for bundle_id in ["acme/one", "acme/two"] {
        assert!(matches!(
            catalog.resolve(&format!("bundle:{bundle_id}/workflow/demo")).unwrap().owner(),
            WorkflowCatalogOwner::Installed { bundle_id: owner } if owner == bundle_id
        ));
    }
}

#[test]
fn bundle_workflow_accepts_stage_agent_with_wildcard_can_spawn() {
    let mut pkg = asset_bundle(
        "acme/wildcard",
        "lead",
        "*",
        "demo",
        "workflows/demo.hya.md",
        &stage("lead"),
    );
    pkg.agents
        .push(serde_json::from_value(prepared_agent("helper", &[])).unwrap());
    let catalog = WorkflowCatalog::from_bundles(
        WorkflowCatalogRoots::new(Vec::new(), None),
        std::slice::from_ref(&pkg),
    );
    let [summary] = catalog.summaries().try_into().unwrap();
    assert_eq!(summary.error, None, "{summary:?}");
    assert!(catalog.resolve("demo").is_ok());

    // Wildcard still traverses non-private bundle agents' transitive `can_spawn` targets.
    let mut broken = pkg;
    broken.agents[1] = serde_json::from_value(prepared_agent("helper", &["ghost"])).unwrap();
    let bad_catalog =
        WorkflowCatalog::from_bundles(WorkflowCatalogRoots::new(Vec::new(), None), &[broken]);
    let [bad_summary] = bad_catalog.summaries().try_into().unwrap();
    assert!(
        bad_summary
            .error
            .as_deref()
            .is_some_and(|e| e.contains("missing reachable Agent `ghost`")),
        "{bad_summary:?}"
    );
}
