//! Adversarial JSON steps. The service echo and binary fixture share a
//! route, but a decline, an error, and a second emission are distinct.
use super::*;
use serde_json::json;

#[tokio::test]
async fn json_defers_only_before_emitting_a_route() {
    let peer = Arc::new(Directory::default());
    for loaded in [load::<true>(true), load::<false>(false)] {
        assert_eq!(
            loaded
                .client()
                .try_json_driver(42, context(), &mut json!({"text":"valid"}), peer.clone())
                .await
                .unwrap(),
            None
        );
        assert_eq!(loaded.shutdown().await.finish_status, Some(STATUS_OK));
    }
    let loaded = load::<false>(true);
    let client = loaded.client();
    let run = async |text: &str| {
        client
            .try_json_driver(42, context(), &mut json!({"text":text}), peer.clone())
            .await
    };
    assert_eq!(
        client
            .try_json_driver(43, context(), &mut json!({}), peer.clone())
            .await
            .unwrap_err()
            .code,
        STATUS_NOT_FOUND
    );
    assert_eq!(run("decline").await.unwrap(), None);
    for (text, code) in [
        ("twice", STATUS_DATA_LOSS),
        ("none", STATUS_DATA_LOSS),
        ("embedded", STATUS_DATA_LOSS),
        ("malformed", STATUS_DATA_LOSS),
        ("null", STATUS_DATA_LOSS),
        ("limit", STATUS_RESOURCE_EXHAUSTED),
        ("emit-and-decline", STATUS_UNIMPLEMENTED),
    ] {
        assert_eq!(run(text).await.unwrap_err().code, code);
    }
    assert_eq!(
        run(&"x".repeat(BUS_MAX_PAYLOAD + 1))
            .await
            .unwrap_err()
            .code,
        STATUS_RESOURCE_EXHAUSTED
    );
    assert_eq!(peer.calls.load(Ordering::Relaxed), 0);
    for (text, code) in [
        ("wrong", STATUS_DATA_LOSS),
        ("double-result", STATUS_DATA_LOSS),
        ("bad-utf8", STATUS_DATA_LOSS),
        ("decline-after", STATUS_UNIMPLEMENTED),
        ("oversize", STATUS_RESOURCE_EXHAUSTED),
    ] {
        assert_eq!(run(text).await.unwrap_err().code, code);
    }
    assert_eq!(
        run("refuse").await.unwrap().as_deref(),
        Some("provider error")
    );
    assert_eq!(run("你好").await.unwrap().as_deref(), Some("你好"));
    assert_eq!(peer.calls.load(Ordering::Relaxed), 7);
    assert_eq!(loaded.shutdown().await.finish_status, Some(STATUS_OK));
    assert_eq!(run("after").await.unwrap_err().code, STATUS_UNAVAILABLE);
}

#[tokio::test]
async fn json_can_format_a_large_reply_but_never_receives_an_oversized_one() {
    let loaded = load::<false>(true);
    let client = loaded.client();
    let peer = Arc::new(Directory::default());
    let mut args = json!({});
    args["text"] = "a".repeat(BUS_MAX_PAYLOAD).into();
    let stdout = client
        .try_json_driver(42, context(), &mut args, peer.clone())
        .await
        .unwrap();
    assert_eq!(stdout.as_deref(), Some("large"));
    assert_eq!(args["text"], "");

    args["text"] = "oversized-provider".into();
    let error = client
        .try_json_driver(42, context(), &mut args, peer.clone())
        .await
        .unwrap_err();
    assert_eq!(error.code, STATUS_RESOURCE_EXHAUSTED);
    assert_eq!(peer.calls.load(Ordering::Relaxed), 2);
    assert_eq!(loaded.shutdown().await.finish_status, Some(STATUS_OK));
}

#[tokio::test]
async fn dropping_json_waiter_pins_generation_until_the_only_call_drains() {
    let loaded = load::<false>(true);
    let client = loaded.client();
    let peer = Arc::new(Directory::default());
    let parent = context();
    let mut args = json!({"text":"hold"});
    let mut run = Box::pin(client.try_json_driver(42, parent.clone(), &mut args, peer.clone()));
    assert!(futures::poll!(&mut run).is_pending());
    drop(run);
    assert!(!parent.cancel.is_cancelled());
    assert!(lock(&peer.child).take().unwrap().is_cancelled());
    assert_eq!(client.pending_bus_drains(), 1);
    let mut stop = Box::pin(loaded.shutdown());
    assert!(futures::poll!(&mut stop).is_pending());
    peer.release.notify_one();
    assert_eq!(stop.await.finish_status, Some(STATUS_OK));
    assert_eq!(client.pending_bus_drains(), 0);
    assert_eq!(peer.calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn json_moves_only_the_accepted_entire_string_after_begin_returns() {
    let loaded = load::<false>(true);
    let client = loaded.client();
    let peer = Arc::new(Directory::default());
    // The projected payload is independent of both the inline RPC threshold
    // and the control message envelope. The fixture echoes it as stdout.
    let long = "输入".repeat(16 * 1024);
    for prefix in ["", "first:", "sub:"] {
        let text = format!("{prefix}{long}");
        let mut args = json!({"text":text,"other":long});
        let result = client
            .try_json_driver(42, context(), &mut args, peer.clone())
            .await
            .unwrap();
        assert_eq!(
            result.as_deref(),
            Some(text.strip_prefix("sub:").unwrap_or(&text))
        );
        assert_eq!(args["other"], long);
        assert_eq!(args["text"], if prefix.is_empty() { "" } else { &text });
    }
    let mut args = json!({"text":"decline","other":long});
    let before = args.clone();
    assert_eq!(
        client
            .try_json_driver(42, context(), &mut args, peer.clone())
            .await
            .unwrap(),
        None
    );
    assert_eq!(args, before);
    assert_eq!(peer.calls.load(Ordering::Relaxed), 3);
    assert_eq!(loaded.shutdown().await.finish_status, Some(STATUS_OK));
}
