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
    assert_eq!(b.session, session);
    let mut parents = lock(&first.endpoint.controls.scopes);
    let parent = parents.remove(&22).unwrap();
    parent.bus_lifetime.unwrap().cancel();
    drop(parents);
    assert_eq!(b.check().unwrap_err().code, ffi::STATUS_CANCELLED);
    assert_eq!(
        second.bus_context().err().unwrap().code,
        ffi::STATUS_PERMISSION_DENIED
    );
}

mod transport;
