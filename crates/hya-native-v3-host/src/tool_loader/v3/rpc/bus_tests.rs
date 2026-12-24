//! Exercise admission before the generated handler sees a reverse request.
#![allow(clippy::unwrap_used)]
use super::*;
use hya_native_v3_wire::dispatch::host::{capability_directory as bus, session_store};

#[tokio::test]
async fn execute_context_grants_no_reverse_access_and_grants_are_per_peer() {
    let opts = call_opts(bus::ID, bus::DISCOVER.id.method, ffi::ENCODING_PROTOBUF);
    let incoming = Incoming::for_test(opts);
    let ep = &incoming.endpoint;
    let dispatch: Arc<HostDispatch> =
        Arc::new(|_, _| Box::pin(async { Reply::status(ffi::STATUS_OK) }));
    ep.activate(
        Some(dispatch.clone()),
        [(session_store::ID, 1)].into_iter().collect(),
        vec![opts.encoding as i32],
    );
    assert!(matches!(
        ep.admit(1, opts, incoming.inner.clone()),
        Err(ffi::STATUS_UNIMPLEMENTED)
    ));
    ep.activate(
        Some(dispatch),
        [(bus::ID, 1), (session_store::ID, 1)].into_iter().collect(),
        vec![opts.encoding as i32],
    );
    for interface_id in [bus::ID, session_store::ID] {
        let child = CallOptions {
            interface_id,
            context_token: EXECUTE_ONLY | 1,
            ..opts
        };
        assert!(matches!(
            ep.admit(1, child, incoming.inner.clone()),
            Err(ffi::STATUS_PERMISSION_DENIED)
        ));
    }
    // Rejected attempts reserve neither an ID nor an active call.
    let (_, revision) = ep.admit(1, opts, incoming.inner.clone()).unwrap();
    assert_eq!(revision, 1);
    assert_eq!(lock(&ep.state).active.len(), 1);
}

#[tokio::test]
async fn cancelling_one_reverse_call_preserves_sibling_borrowers() {
    let mut opts = call_opts(bus::ID, bus::INVOKE.id.method, ffi::ENCODING_PROTOBUF);
    opts.context_token = 22;
    let first = Incoming::for_test(opts);
    let mut second = Incoming::for_test(opts);
    let alien = Incoming::for_test(opts);
    second.endpoint = first.endpoint.clone();
    let session = SessionId::new();
    first.set_test_scope(Scope {
        session: Some(session),
        ..Default::default()
    });
    assert_eq!(
        alien.bus_context().err().unwrap().code,
        ffi::STATUS_PERMISSION_DENIED
    );
    let a = first.bus_context().unwrap();
    let b = second.bus_context().unwrap();
    first.inner.cancel();
    assert_eq!(a.check().unwrap_err().code, ffi::STATUS_CANCELLED);
    assert!(b.check().is_ok());
    assert_eq!(b.session, Some(session));
    let mut parents = lock(&first.endpoint.scopes);
    let parent = parents.remove(&22).unwrap();
    parent.bus_lifetime.unwrap().cancel();
    drop(parents);
    assert_eq!(b.check().unwrap_err().code, ffi::STATUS_CANCELLED);
    assert_eq!(
        second.bus_context().err().unwrap().code,
        ffi::STATUS_PERMISSION_DENIED
    );
}

/// A stream outlives the request that opened it, but not the call around it.
#[tokio::test]
async fn a_call_lifetime_outlives_its_requests() {
    let mut opts = call_opts(bus::ID, bus::OPEN_STREAM.id.method, ffi::ENCODING_PROTOBUF);
    opts.context_token = 23;
    let call = Incoming::for_test(opts);
    assert!(call.call_lifetime().is_none());
    call.set_test_scope(Scope {
        session: Some(SessionId::new()),
        ..Default::default()
    });
    let request = call.bus_context().unwrap();
    let lifetime = call.call_lifetime().unwrap();
    request.cancel.cancel();
    assert!(!lifetime.is_cancelled());
    let scope = lock(&call.endpoint.scopes).remove(&23).unwrap();
    scope.bus_lifetime.unwrap().cancel();
    assert!(lifetime.is_cancelled());

    // A finished request cannot leave a conduit behind.
    call.inner.cancel();
    let cfg = ffi::ConduitConfig {
        struct_size: size_of::<ffi::ConduitConfig>() as u32,
        direction: ffi::BUNDLE_TO_HOST,
        delivery_class: ffi::DELIVERY_LOSSLESS_ORDERED,
        record_kind: ffi::CONDUIT_RECORD_DATA,
        session_byte_cap: 1024,
        global_byte_cap: 2048,
        session_record_cap: 1,
        global_record_cap: 2,
    };
    assert!(matches!(
        call.open_bus_conduit(cfg),
        Err(ffi::STATUS_CANCELLED)
    ));
}

#[tokio::test]
async fn reverse_calls_continue_the_chain_and_layer_of_the_call_they_borrow() {
    use crate::tool::call_chain::CallChain;
    use crate::tool_loader::{BusFrame, BusLayer};
    use hya_native_v3_wire::dispatch::bundle::{bundle_api, hook};

    let mut opts = call_opts(bus::ID, bus::INVOKE_NEXT.id.method, ffi::ENCODING_PROTOBUF);
    opts.context_token = 31;
    let call = Incoming::for_test(opts);
    let layer = BusLayer {
        point: "hya.api/files".into(),
        cursor: 1,
        exact: None,
    };
    let chain = CallChain::new().enter_hop(4, "hya.api/files").unwrap();
    let scope = || Scope {
        session: Some(SessionId::new()),
        ..Default::default()
    };
    call.set_test_scope(Scope {
        layer: Some(layer.clone()),
        call_chain: Some(chain.clone()),
        ..scope()
    });
    let ctx = call.bus_context().unwrap();
    assert_eq!(
        (ctx.layer, ctx.call_chain),
        (Some(layer.clone()), chain.clone())
    );

    // A native call that serves the request through another interface keeps
    // the chain. Only the API of the selected bundle executes the layer.
    let frame = BusFrame {
        call_chain: chain.clone(),
        api_layer: Some(("acme/files".into(), layer.clone())),
        session: Some(SessionId::new()),
        deadline_mono_ns: 50,
    };
    let served = |bundle: &'static str, interface| {
        let (mut scope, mut opts) = (scope(), call_opts(interface, 1, ffi::ENCODING_PROTOBUF));
        frame.clone().scope(async move {
            BusFrame::apply(&mut scope, &mut opts, bundle);
            (scope.layer, scope.call_chain, opts.deadline_mono_ns)
        })
    };
    let own = served("acme/files", bundle_api::ID).await;
    assert_eq!(own, (Some(layer), Some(chain.clone()), 50));
    // A global endpoint keeps the session, and an earlier deadline stays.
    let (session, deadline) = frame
        .clone()
        .scope(async {
            let (mut scope, mut opts) = (Scope::default(), call_opts(bundle_api::ID, 1, 1));
            opts.deadline_mono_ns = 40;
            BusFrame::apply(&mut scope, &mut opts, "acme/files");
            (scope.session, opts.deadline_mono_ns)
        })
        .await;
    assert_eq!((session, deadline), (frame.session, 40));
    for other in [
        served("acme/files", hook::ID).await,
        served("acme/other", bundle_api::ID).await,
    ] {
        assert_eq!(other, (None, Some(chain.clone()), 0));
    }
    let mut root = scope();
    let mut opts = call_opts(bundle_api::ID, 1, ffi::ENCODING_PROTOBUF);
    BusFrame::apply(&mut root, &mut opts, "acme/files");
    assert!(root.layer.is_none() && root.call_chain.is_none());
}

mod transport;
