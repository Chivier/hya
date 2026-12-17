#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::*;
use crate::tool_loader::{HOST_MESSAGE_BYTES, Reply};
use hya_native_v3_wire::ffi::{ENCODING_PROTOBUF, STATUS_OK, STATUS_RESOURCE_EXHAUSTED};

#[test]
fn oversized_replies_and_peer_statuses_never_leak_the_payload() {
    let secret = "SECRET_SENTINEL_DO_NOT_LEAK_178";
    // Reply-side overflow diagnostic on a normal 64 KiB RPC must report reply phase, method,
    // measured byte size, and limit without leaking payload bytes.
    let mut oversized_reply = vec![b'z'; HOST_MESSAGE_BYTES + 128];
    oversized_reply[..secret.len()].copy_from_slice(secret.as_bytes());
    let measured = oversized_reply.len();
    let reply_err = Peer::decode_reply_raw(
        ENCODING_PROTOBUF,
        protocol::DECODE_READ,
        Reply::new(STATUS_OK, oversized_reply),
    )
    .expect_err("reply exceeding HOST_MESSAGE_BYTES must fail");
    assert_eq!(reply_err.code, STATUS_RESOURCE_EXHAUSTED);
    let reply_rendered = reply_err.to_string();
    assert!(
        reply_rendered.contains("reply"),
        "missing reply phase: {reply_rendered}"
    );
    assert!(
        reply_rendered.contains("hya.native.v3.provider.Protocol.decode_read"),
        "missing method name: {reply_rendered}"
    );
    assert!(
        reply_rendered.contains("interface 201, method 3"),
        "missing interface/method IDs: {reply_rendered}"
    );
    assert!(
        reply_rendered.contains(&format!("{measured} bytes > {HOST_MESSAGE_BYTES} bytes")),
        "missing measured size and limit: {reply_rendered}"
    );
    assert!(
        !reply_rendered.contains(secret),
        "reply error leaked payload content: {reply_rendered}"
    );

    // Peer-returned STATUS_RESOURCE_EXHAUSTED error replies must discard untrusted peer
    // message/detail text so prompt or tool excerpts cannot leak, while naming the RPC target
    // and phase and distinguishing peer rejection from locally measured overflow (no byte counts).
    let peer_overflow_reply = Reply::from(Err(hya_native_v3_wire::rpc::CallError {
        code: STATUS_RESOURCE_EXHAUSTED,
        message: format!("peer tool schema excerpt: {secret}"),
        detail: format!("raw detail {secret}").into_bytes(),
    }));
    let peer_err = Peer::decode_reply_raw(ENCODING_PROTOBUF, protocol::ENCODE, peer_overflow_reply)
        .expect_err("peer-returned STATUS_RESOURCE_EXHAUSTED must fail");
    assert_eq!(peer_err.code, STATUS_RESOURCE_EXHAUSTED);
    assert!(
        peer_err.detail.is_empty(),
        "peer status 8 detail must be discarded"
    );
    let peer_rendered = encode_err(rpc_error(peer_err)).to_string();
    assert!(
        peer_rendered.contains("reply"),
        "missing reply phase: {peer_rendered}"
    );
    assert!(
        peer_rendered.contains("hya.native.v3.provider.Protocol.encode"),
        "missing method name: {peer_rendered}"
    );
    assert!(
        peer_rendered.contains("interface 201, method 1"),
        "missing interface/method IDs: {peer_rendered}"
    );
    assert!(
        peer_rendered.contains("rejected by peer") && peer_rendered.contains("resource exhausted"),
        "must distinguish peer rejection from locally measured overflow: {peer_rendered}"
    );
    assert!(
        !peer_rendered.contains("bytes"),
        "peer rejection must not fabricate locally measured byte counts: {peer_rendered}"
    );
    assert!(
        !peer_rendered.contains(secret),
        "peer status 8 error leaked untrusted message/detail: {peer_rendered}"
    );

    // Bare STATUS_RESOURCE_EXHAUSTED without a message should still render cleanly.
    let bare = rpc_error(STATUS_RESOURCE_EXHAUSTED.into()).to_string();
    assert!(
        bare.contains("resource exhausted") && !bare.ends_with(": "),
        "unexpected bare status formatting: {bare}"
    );
}
