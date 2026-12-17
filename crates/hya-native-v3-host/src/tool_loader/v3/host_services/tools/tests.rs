use super::*;
#[tokio::test]
async fn failed_uri_effect_keeps_only_the_earlier_local_write() {
    use crate::tool::{PermissionModel, PermissionPlane, PermissionPolicy, ToolCtx};

    let dir = tempfile::tempdir().unwrap();
    let wd = dir.path().canonicalize().unwrap();
    let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
    let scope = ToolScope {
        ctx: ToolCtx::new(
            wd.clone(),
            PermissionPlane::new(PermissionPolicy::with_mode(PermissionModel::Bypass)).0,
            CancellationToken::new(),
        ),
        name: "test".into(),
        metadata: Default::default(),
        expired: CancellationToken::new(),
        reserve: None,
        extend: Some(Arc::new({
            let captured = captured.clone();
            move |targets, write| {
                assert!(write);
                for target in targets {
                    let path = PathBuf::from(target);
                    if path.is_absolute() {
                        assert!(!path.exists());
                        captured.lock().unwrap().push(path);
                    }
                }
                Box::pin(async { Ok(()) })
            }
        })),
        effects: Default::default(),
        reverse_calls: Default::default(),
        permit: Default::default(),
    };
    let call = Incoming::for_test(CallOptions::default());
    let mut req = Request::default();
    let mut reply = Request::default();
    let first = text_att(&mut req, "partial".into()).unwrap();
    let second = json(&mut req, &serde_json::json!({})).unwrap();
    for (uri, content) in [("local://first", first), ("local://second", second)] {
        let effect = h::tool_effect::Effect::WriteUri(h::UriWriteEffect {
            uri: uri.into(),
            content: Some(content),
        });
        let result = apply_effect(&call, &scope, &mut req, &mut reply, Some(effect)).await;
        if uri == "local://first" {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().code, STATUS_INVALID_ARGUMENT);
        }
    }
    let first = wd.join(".hya/local/first");
    assert_eq!(std::fs::read_to_string(&first).unwrap(), "partial");
    assert_eq!(*captured.lock().unwrap(), [first]);
}
