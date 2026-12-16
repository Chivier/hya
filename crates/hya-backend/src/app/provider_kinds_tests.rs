#![allow(clippy::unwrap_used, clippy::expect_used)]
use crate::app::{installed_bundle_refresh::ActiveBundles, provider_loader::load_from_active};
use crate::bundle::{BundleSource, PreparedCatalog, SourceFile, prepare::prepare_package};

const GOOD_PY: &str = r#"import json, sys
def reply(rid, result):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": rid, "result": result}) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    rid, method = msg.get("id"), msg.get("method")
    if method == "initialize":
        reply(rid, {"protocol_version": 1,
            "plugin": {"id": "good-prov", "version": "0.1.0", "kind": "bun"},
            "hooks": [], "tools": [],
            "providers": [{"kind": "good-kind", "aliases": [], "description": "good",
                "min_output_tokens": 1, "prompt_cache": False, "tool_images": False,
                "reasoning_replay": "none", "reasoning_variant_labels": [],
                "supports_subscription_auth": False}]})
    elif method == "shutdown":
        reply(rid, {})
        break
"#;
const CRASH_PY: &str = "import sys\nsys.stderr.write('boom\\n')\nsys.exit(3)\n";

fn process_bundle(name: &str, py: &str) -> PreparedCatalog {
    let yaml = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: test/{name}\n  version: 0.1.0\n  publisher: test\nnamespace: {name}\nruntime:\n  kind: js\n  mode: process\n  command: [python3, '${{BUNDLE_ROOT}}/dist/main.py']\n  capabilities: [providers]\nassets:\n  - {{ id: main, path: dist/main.py }}\n"
    );
    prepare_package(BundleSource::new(
        name,
        vec![
            SourceFile::new("bundle.yaml", yaml.as_bytes()),
            SourceFile::new("dist/main.py", py.as_bytes()),
        ],
    ))
    .unwrap()
}

#[tokio::test]
async fn failing_provider_bundle_is_skipped_and_marked_unavailable() {
    let active = ActiveBundles {
        unsatisfied: Vec::new(),
        prerequisite_failures: Default::default(),
        installed: vec![
            process_bundle("good-prov", GOOD_PY),
            process_bundle("bad-prov", CRASH_PY),
        ],
        profile_overrides: Default::default(),
        unreadable: Vec::new(),
        preloaded: None,
    };
    let kinds = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        load_from_active(&active),
    )
    .await
    .expect("provider kind load timed out")
    .unwrap();
    assert!(kinds.protocol("good-kind").is_some());
    assert!(kinds.protocol("openai-compatible").is_some());
    let unavailable: Vec<_> = kinds.unavailable().map(|(id, _)| id).collect();
    assert_eq!(unavailable, ["test/bad-prov"]);
}
