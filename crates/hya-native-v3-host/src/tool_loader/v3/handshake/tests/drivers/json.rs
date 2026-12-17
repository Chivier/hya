//! Adversarial JSON steps. The service echo and binary fixture share a
//! route, but a decline, an error, and a second emission are distinct.
use super::*;
use serde_json::json;

pub(super) unsafe extern "C" fn step(
    ctx: *mut c_void,
    handle: u64,
    phase: u32,
    status: StatusCode,
    provider: Bytes,
    mut payload: Bytes,
    get: Option<JsonGetFn>,
    emit: BinaryEmitFn,
    user: *mut c_void,
) -> StatusCode {
    if phase == JSON_BEGIN {
        let Some(get) = get else {
            return STATUS_INTERNAL;
        };
        // SAFETY: lookup and text borrow are confined to BEGIN.
        if unsafe { get(user, bytes(b"text"), &mut payload) } != JSON_TEXT {
            return STATUS_UNIMPLEMENTED;
        }
        // SAFETY: valid until this step returns.
        let text = unsafe { slice(payload.ptr, payload.len) };
        if text == Some(b"decline") {
            return STATUS_UNIMPLEMENTED;
        }
        // A slice or earlier loan must still work without moving the
        // backing field. Returning the exact last loan may transfer it.
        if let Some(suffix) = text.and_then(|text| text.strip_prefix(b"sub:")) {
            payload = bytes(suffix);
        }
        if text.is_some_and(|s| s.starts_with(b"first:")) {
            let mut other = bytes(&[]);
            // SAFETY: the first loan remains valid across every lookup.
            if unsafe { get(user, bytes(b"other"), &mut other) } != JSON_TEXT {
                return STATUS_INTERNAL;
            }
        }
        // SAFETY: reuse only the fixture's static route encoder.
        let result = unsafe {
            super::step(
                ctx,
                handle,
                BINARY_BEGIN,
                bytes(&SCHEMA),
                provider,
                payload,
                emit,
                user,
            )
        };
        if text == Some(b"emit-and-decline") {
            STATUS_UNIMPLEMENTED
        } else {
            result
        }
    } else if phase == JSON_FINISH && get.is_none() {
        // SAFETY: FINISH lends the descriptors for this call.
        unsafe {
            if status == STATUS_UNIMPLEMENTED && provider.len == 0 && payload.len == 0 {
                emit(user, bytes(&[]), bytes(b"provider error"));
                return STATUS_OK;
            }
            match slice(payload.ptr, payload.len) {
                Some(b"bad-utf8") => emit(user, bytes(&[]), bytes(&[0xff])),
                Some(b"double-result") => {
                    emit(user, bytes(&[]), payload);
                    emit(user, bytes(&[]), payload);
                }
                Some(b"decline-after") => return STATUS_UNIMPLEMENTED,
                Some(b"oversize") => emit(user, bytes(&[]), bytes(&vec![1; JSON_MAX_STDOUT + 1])),
                _ => emit(user, bytes(&[]), payload),
            }
        }
        STATUS_OK
    } else {
        STATUS_INTERNAL
    }
}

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
        run(&"x".repeat(BINARY_MAX_PAYLOAD + 1))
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
    let long = "输入".repeat(512);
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
