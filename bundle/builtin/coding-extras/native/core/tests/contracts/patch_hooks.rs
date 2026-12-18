//! `apply_patch`, `lsp`, formatter-before-LSP post-edit pipelines, and UTF-8 BOM restoration.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::Path;
use std::sync::Arc;

use crate::formatter::{FormatterError, FormatterPlane, FormatterProvider, FormatterStatus};
use crate::lsp_service::{LspError, LspOperation, LspPlane, LspProvider, LspRequest};
use async_trait::async_trait;
use hya_bus::Action;
use hya_bus::SessionId;
use hya_bus::ToolError;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::common::{
    RecordingLsp, RewritingFormatter, TempDirGuard, allow, ctx_in_session, ctx_with, deny,
    error_diagnostics, tempdir,
};

#[tokio::test]
async fn apply_patch_add_update_move_delete_permission_and_missing_context() {
    let dir = tempdir("apply-patch");
    let _guard = TempDirGuard::new(&dir);
    tokio::fs::create_dir_all(dir.join("src")).await.unwrap();
    tokio::fs::write(dir.join("src/app.txt"), "hello\nold\n")
        .await
        .unwrap();
    tokio::fs::write(dir.join("remove.txt"), "obsolete\n")
        .await
        .unwrap();

    let tool = super::coding_extras_registry().get("apply_patch").unwrap();
    let ctx = ctx_with(vec![allow(Action::Edit, "*")], dir.clone());
    let patch = "*** Begin Patch\n\
*** Add File: notes/todo.txt\n\
+ship apply_patch\n\
*** Update File: src/app.txt\n\
@@\n\
 hello\n\
-old\n\
+new\n\
*** Update File: src/app.txt\n\
*** Move to: src/main.txt\n\
@@\n\
 hello\n\
 new\n\
*** Delete File: remove.txt\n\
*** End Patch\n";
    let out = tool
        .execute(&ctx, json!({ "patchText": patch }))
        .await
        .unwrap();

    assert_eq!(
        tokio::fs::read_to_string(dir.join("notes/todo.txt"))
            .await
            .unwrap(),
        "ship apply_patch\n"
    );
    assert_eq!(
        tokio::fs::read_to_string(dir.join("src/main.txt"))
            .await
            .unwrap(),
        "hello\nnew\n"
    );
    assert!(!dir.join("src/app.txt").exists() && !dir.join("remove.txt").exists());
    let output = out["output"].as_str().unwrap();
    assert!(
        output.contains("A notes/todo.txt")
            && output.contains("M src/main.txt")
            && output.contains("D remove.txt")
    );
    assert_eq!(out["metadata"]["files"].as_array().unwrap().len(), 4);

    // Edit permission required before writing.
    let denied = ctx_with(vec![deny(Action::Edit, "*")], dir.clone());
    assert!(
        tool.execute(&denied, json!({ "patchText": "*** Begin Patch\n*** Add File: blocked.txt\n+no\n*** End Patch\n" }))
            .await
            .is_err()
    );
    assert!(!dir.join("blocked.txt").exists());

    // Missing context fails without mutating target.
    assert!(
        tool.execute(&ctx, json!({ "patchText": "*** Begin Patch\n*** Update File: src/main.txt\n@@\n-missing\n+x\n*** End Patch\n" }))
            .await
            .is_err()
    );
    assert_eq!(
        tokio::fs::read_to_string(dir.join("src/main.txt"))
            .await
            .unwrap(),
        "hello\nnew\n"
    );
}

#[tokio::test]
async fn apply_patch_accepts_a_second_root_and_rejects_outside_traversal_and_symlink_escape() {
    let (one, two, outside) = (tempdir("root1"), tempdir("root2"), tempdir("outside"));
    let _guards = [&one, &two, &outside].map(|dir| TempDirGuard::new(dir));
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, one.join("escape")).unwrap();
    let tool = super::coding_extras_registry().get("apply_patch").unwrap();
    let mut ctx = ctx_with(vec![allow(Action::Edit, "*")], one.clone());
    ctx.roots = vec![one.clone(), two.clone()];
    let patch_for = |path: &str| json!({ "patchText": format!("*** Begin Patch\n*** Add File: {path}\n+added\n*** End Patch") });

    let in_two = two.join("added.txt");
    tool.execute(&ctx, patch_for(&in_two.to_string_lossy()))
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&in_two).unwrap(), "added\n");

    let mut escapes = vec![
        outside.join("added.txt").to_string_lossy().into_owned(),
        one.join("../escaped.txt").to_string_lossy().into_owned(),
    ];
    if cfg!(unix) {
        escapes.push("escape/added.txt".to_string());
    }
    for bad in escapes {
        let result = tool.execute(&ctx, patch_for(&bad)).await;
        assert!(
            matches!(result, Err(ToolError::Input(_))),
            "{bad}: {result:?}"
        );
    }
    assert!(!outside.join("added.txt").exists());
    assert!(!one.parent().unwrap().join("escaped.txt").exists());
}

#[tokio::test]
async fn apply_patch_formats_before_lsp_and_preserves_bom() {
    let dir = tempdir("patch-fmt-lsp");
    let _guard = TempDirGuard::new(&dir);
    let target = dir.join("bom.txt");
    tokio::fs::write(&target, b"\xEF\xBB\xBFold\n")
        .await
        .unwrap();
    let diagnostics = error_diagnostics(&target, "bad patch");
    let touches = Arc::new(Mutex::new(Vec::new()));
    let ctx = ctx_with(vec![allow(Action::Edit, "*")], dir);
    let output = super::registry_with_planes(
        FormatterPlane::new(Arc::new(RewritingFormatter)),
        LspPlane::new(Arc::new(RecordingLsp {
            touches: Arc::clone(&touches),
            diagnostics: diagnostics.clone(),
        })),
    )
    .get("apply_patch")
        .unwrap()
        .execute(
            &ctx,
            json!({ "patchText": "*** Begin Patch\n*** Update File: bom.txt\n@@\n-old\n+new\n*** End Patch\n" }),
        )
        .await
        .unwrap();

    assert_eq!(
        tokio::fs::read(&target).await.unwrap(),
        b"\xEF\xBB\xBFformatted\n"
    );
    assert_eq!(output["metadata"]["diagnostics"], diagnostics);
    assert!(output["output"].as_str().unwrap().contains("bad patch"));
    let calls = touches.lock().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].file, target);
    assert_eq!(calls[0].content, "\u{feff}formatted\n");
}

#[tokio::test]
async fn apply_patch_formats_and_diagnoses_the_files_the_whole_patch_leaves() {
    let dir = tempdir("patch-fmt-final");
    let _guard = TempDirGuard::new(&dir);
    tokio::fs::write(dir.join("a.txt"), "old\n").await.unwrap();
    tokio::fs::write(dir.join("gone.txt"), "x\n").await.unwrap();
    let touches = Arc::new(Mutex::new(Vec::new()));
    let ctx = ctx_with(vec![allow(Action::Edit, "*")], dir.clone());
    super::registry_with_planes(
        FormatterPlane::new(Arc::new(RewritingFormatter)),
        LspPlane::new(Arc::new(RecordingLsp {
            touches: Arc::clone(&touches),
            diagnostics: json!({}),
        })),
    )
    .get("apply_patch")
    .unwrap()
    .execute(
        &ctx,
        json!({ "patchText": "*** Begin Patch\n\
*** Update File: a.txt\n@@\n-old\n+new\n\
*** Update File: a.txt\n*** Move to: b.txt\n@@\n new\n\
*** Update File: gone.txt\n@@\n-x\n+y\n\
*** Delete File: gone.txt\n\
*** End Patch\n" }),
    )
    .await
    .unwrap();

    assert!(!dir.join("a.txt").exists() && !dir.join("gone.txt").exists());
    assert_eq!(
        tokio::fs::read_to_string(dir.join("b.txt")).await.unwrap(),
        "formatted\n"
    );
    let calls = touches.lock().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].file, dir.join("b.txt"));
}

#[derive(Clone)]
struct FakeLsp {
    available: bool,
    result: Vec<Value>,
    requests: Arc<Mutex<Vec<LspRequest>>>,
}

#[async_trait]
impl LspProvider for FakeLsp {
    async fn has_clients(&self, _file: &std::path::Path) -> Result<bool, LspError> {
        Ok(self.available)
    }

    async fn execute(&self, request: LspRequest) -> Result<Vec<Value>, LspError> {
        self.requests.lock().await.push(request);
        Ok(self.result.clone())
    }
}

#[tokio::test]
async fn lsp_schema_execution_no_server_and_permission_gate() {
    let unconfigured = super::coding_extras_registry().get("lsp").unwrap();
    let schema = unconfigured.schema();
    assert!(schema.description.contains("Supported operations"));
    assert_eq!(
        schema.input_schema["properties"]["line"]["description"],
        "The line number (1-based, as shown in editors)"
    );

    let dir = tempdir("lsp");
    let _guard = TempDirGuard::new(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();

    // Happy path (1-based input -> 0-based LSP request).
    let expected = vec![
        json!({ "uri": "file:///tmp/target.rs", "range": { "start": { "line": 0, "character": 0 } } }),
    ];
    let requests = Arc::new(Mutex::new(Vec::new()));
    let lsp = LspPlane::new(Arc::new(FakeLsp {
        available: true,
        result: expected.clone(),
        requests: requests.clone(),
    }));
    let tool = super::registry_with_planes(FormatterPlane::default(), lsp)
        .get("lsp")
        .unwrap();
    let ctx = ctx_in_session(
        vec![allow(Action::custom("lsp"), "*")],
        dir.clone(),
        SessionId::new(),
    );
    let out = tool
        .execute(&ctx, json!({ "operation": "goToDefinition", "filePath": "src/main.rs", "line": 3, "character": 5 }))
        .await
        .unwrap();
    assert_eq!(out["title"], "goToDefinition src/main.rs:3:5");
    assert_eq!(out["metadata"]["result"], json!(expected));
    let calls = requests.lock().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].operation, LspOperation::GoToDefinition);
    assert_eq!((calls[0].line, calls[0].character), (2, 4));

    // Disconnected plane reports no server.
    let no_lsp = ctx_with(vec![allow(Action::custom("lsp"), "*")], dir.clone());
    assert!(matches!(
        unconfigured.execute(&no_lsp, json!({ "operation": "hover", "filePath": "src/main.rs", "line": 1, "character": 1 })).await,
        Err(ToolError::Other(m)) if m == "No LSP server available for this file type."
    ));

    // Permission denied blocks before calling provider.
    let denied_reqs = Arc::new(Mutex::new(Vec::new()));
    let denied_tool = super::registry_with_planes(
        FormatterPlane::default(),
        LspPlane::new(Arc::new(FakeLsp {
            available: true,
            result: vec![],
            requests: denied_reqs.clone(),
        })),
    )
    .get("lsp")
    .unwrap();
    let denied_ctx = ctx_in_session(
        vec![deny(Action::custom("lsp"), "*")],
        dir,
        SessionId::new(),
    );
    assert!(matches!(
        denied_tool.execute(
            &denied_ctx,
            json!({ "operation": "hover", "filePath": "src/main.rs", "line": 1, "character": 1 })
        )
        .await,
        Err(ToolError::Permission(_))
    ));
    assert!(denied_reqs.lock().await.is_empty());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn lsp_dot_workdir_and_dot_file_reach_provider_as_current_dir() {
    const CHILD_DIR: &str = "HYA_LSP_DOT_TEST_CHILD_DIR";
    let Some(child_dir) = std::env::var_os(CHILD_DIR) else {
        let dir = tempdir("lsp-dot");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "contracts::patch_hooks::lsp_dot_workdir_and_dot_file_reach_provider_as_current_dir",
                "--nocapture",
            ])
            .current_dir(&dir)
            .env(CHILD_DIR, &dir)
            .output()
            .unwrap();
        if dir.exists() {
            let _ = std::fs::remove_dir(&dir);
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed;"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };

    std::fs::remove_dir(child_dir).unwrap();
    assert!(std::env::current_dir().is_err());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let lsp = LspPlane::new(Arc::new(FakeLsp {
        available: true,
        result: vec![],
        requests: requests.clone(),
    }));
    let dot = std::path::PathBuf::from(".");
    lsp.workspace_symbols(&dot.join("."), "symbol".into())
        .await
        .unwrap();
    let tool = super::registry_with_planes(FormatterPlane::default(), lsp)
        .get("lsp")
        .unwrap();
    let ctx = ctx_in_session(
        vec![
            allow(Action::custom("lsp"), "*"),
            allow(Action::ExternalDirectory, "*"),
        ],
        dot.clone(),
        SessionId::new(),
    );
    tool.execute(
        &ctx,
        json!({"operation": "workspaceSymbol", "filePath": ".", "line": 1, "character": 1}),
    )
    .await
    .unwrap();
    let calls = requests.lock().await;
    assert_eq!(calls.len(), 2);
    assert!(
        calls
            .iter()
            .all(|c| c.file == dot && c.operation == LspOperation::WorkspaceSymbol)
    );
}

struct FailingPatchFormatter;

#[async_trait]
impl FormatterProvider for FailingPatchFormatter {
    async fn status(&self, _workdir: &Path) -> Result<Vec<FormatterStatus>, FormatterError> {
        Ok(Vec::new())
    }

    async fn format_file(&self, _workdir: &Path, _file: &Path) -> Result<bool, FormatterError> {
        Err(FormatterError("rustfmt failed: syntax error".to_string()))
    }
}

#[tokio::test]
async fn apply_patch_preserves_mutated_files_and_diagnostics_on_formatter_failure() {
    let dir = tempdir("patch-fmt-fail");
    let _guard = TempDirGuard::new(&dir);
    let target = dir.join("broken.rs");
    tokio::fs::write(&target, "fn old() {}\n").await.unwrap();
    let diagnostics = error_diagnostics(&target, "expected brace");
    let touches = Arc::new(Mutex::new(Vec::new()));
    let ctx = ctx_with(vec![allow(Action::Edit, "*")], dir.clone());
    let result = super::registry_with_planes(
        FormatterPlane::new(Arc::new(FailingPatchFormatter)),
        LspPlane::new(Arc::new(RecordingLsp {
            touches: Arc::clone(&touches),
            diagnostics: diagnostics.clone(),
        })),
    )
    .get("apply_patch")
    .unwrap()
    .execute(
        &ctx,
        json!({
            "patchText": "*** Begin Patch\n*** Update File: broken.rs\n@@\n-fn old() {}\n+fn new( {}\n*** End Patch\n"
        }),
    )
    .await
    .expect("apply_patch must return Ok with warning when formatter fails after disk commit");

    assert_eq!(result["ok"], true);
    assert_eq!(
        tokio::fs::read_to_string(&target).await.unwrap(),
        "fn new( {}\n"
    );
    let output = result["output"].as_str().unwrap();
    assert!(
        output.contains("broken.rs"),
        "must keep mutated file list: {output}"
    );
    assert!(
        output.contains("Formatter failed: rustfmt failed: syntax error"),
        "must surface formatter warning in output: {output}"
    );
    assert!(
        output.contains("expected brace"),
        "must preserve LSP diagnostics: {output}"
    );
    assert_eq!(result["metadata"]["diagnostics"], diagnostics);
    assert_eq!(
        result["metadata"]["warnings"][0],
        "Formatter failed: rustfmt failed: syntax error"
    );
    assert_eq!(result["files"][0]["path"], "broken.rs");
}
