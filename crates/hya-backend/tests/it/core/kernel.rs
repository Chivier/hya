//! Direct kernel tool checks.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::{path::Path, sync::Arc, time::Duration};

use hya_backend::core_kernel::kernel;
use hya_backend::tool::{PermissionPlane, Tool, ToolCtx, ToolError};
use hya_native_v3_wire::domain::context::tool_result_text;
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn tool_ctx(workdir: &Path, cancel: &CancellationToken) -> ToolCtx {
    let (permission, _rx) = PermissionPlane::new(crate::common::policy(
        &["Read", "Edit", "Bash", "Read"],
        &[],
    ));
    ToolCtx::new(workdir.to_path_buf(), permission, cancel.clone())
}

fn builtin_tool(name: &str) -> Arc<dyn Tool> {
    kernel::tools::builtin()
        .into_iter()
        .find(|tool| tool.name() == name)
        .unwrap()
}

#[tokio::test]
async fn read_verbatim_and_literal_edit_validation() {
    let dir = tempfile::tempdir().unwrap();
    let sample = "first line\n\"quoted\" and a \\ backslash\n";
    std::fs::write(dir.path().join("text.txt"), sample).unwrap();
    let ctx = tool_ctx(dir.path(), &CancellationToken::new());
    let read = builtin_tool("read");
    let result = read
        .execute(&ctx, json!({"path": "text.txt"}))
        .await
        .unwrap();
    assert_eq!(tool_result_text(&result), sample);
    assert_eq!(result["output"], sample);
    assert_eq!(result["title"], "text.txt");
    assert_eq!(result["metadata"]["truncated"], false);

    let edit = builtin_tool("edit");
    for (content, old, new, reason) in [
        ("", "", "x", "non-empty"),
        ("aaa", "aa", "x", "overlapping"),
        ("ééé", "éé", "x", "overlapping"),
        ("hello\n", "hello", "hello", "identical"),
    ] {
        let path = dir.path().join("edit.txt");
        std::fs::write(&path, content).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000)),
        )
        .unwrap();
        let mtime = file.metadata().unwrap().modified().unwrap();
        let err = edit
            .execute(&ctx, json!({"path": "edit.txt", "old": old, "new": new}))
            .await
            .expect_err("invalid literal edit rejected");
        if reason == "overlapping" {
            let v = err.failure().value("edit");
            assert_eq!(v["error"]["type"], "conflict");
            assert_eq!(v["error"]["code"], "EDIT_MULTIPLE_MATCHES");
            assert_eq!(v["error"]["details"], json!({"overlapping":true}));
            assert!(v["error"]["message"].as_str().unwrap().contains(reason));
        } else {
            assert!(
                matches!(err, ToolError::Input(ref msg) if msg.contains(reason)),
                "{err:?}"
            );
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime);
    }
}

const RED_PNG: &[u8] = include_bytes!("../../fixtures/red-2x2.png");
const RED_JPEG: &[u8] = include_bytes!("../../fixtures/red-2x2.jpg");
const RED_GIF: &[u8] = include_bytes!("../../fixtures/red-2x2.gif");
const RED_WEBP: &[u8] = include_bytes!("../../fixtures/red-2x2.webp");

#[tokio::test]
async fn read_image_validation_and_valid_formats() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let dir = tempfile::tempdir().unwrap();
    let read = builtin_tool("read");
    let ctx = tool_ctx(dir.path(), &CancellationToken::new());
    let run_read = |bytes: &[u8]| {
        std::fs::write(dir.path().join("image.data"), bytes).unwrap();
        read.execute(&ctx, json!({"path": "image.data"}))
    };

    // Valid formats attach original bytes.
    for (bytes, mime) in [
        (RED_PNG, "image/png"),
        (RED_JPEG, "image/jpeg"),
        (RED_GIF, "image/gif"),
        (RED_WEBP, "image/webp"),
    ] {
        let result = run_read(bytes).await.unwrap();
        assert_eq!(
            result["output"],
            format!("Image file ({mime}, {} bytes).", bytes.len())
        );
        assert_eq!(
            result["attachments"],
            json!([{
                "type": "file",
                "mime": mime,
                "url": format!("data:{mime};base64,{}", STANDARD.encode(bytes)),
            }])
        );
    }

    // Corrupt/truncated images report decode errors without attachments.
    let mut corrupt_png = RED_PNG.to_vec();
    assert_eq!(&corrupt_png[37..41], b"IDAT");
    corrupt_png[41] = 0;
    let trunc_jpeg = &RED_JPEG[..32];
    for (bytes, mime) in [
        (corrupt_png.as_slice(), "image/png"),
        (b"\x89PNG\r\n\x1a\n".as_slice(), "image/png"),
        (trunc_jpeg, "image/jpeg"),
    ] {
        let result = run_read(bytes).await.unwrap();
        assert!(result.get("attachments").is_none());
        let notice = tool_result_text(&result);
        assert!(notice.starts_with(&format!(
            "Image file ({mime}, {} bytes). It does not decode as {mime} (",
            bytes.len()
        )));
        assert!(notice.contains("), so it is not attached."));
    }
}
