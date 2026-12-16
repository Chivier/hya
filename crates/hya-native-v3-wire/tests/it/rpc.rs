//! Owned RPC records must preserve borrowed decoding and the public wire format.
#![allow(clippy::unwrap_used)]

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use hya_native_v3_wire::{
    ffi::{ENCODING_PROTOBUF, ENCODING_PROTOJSON, STATUS_INVALID_ARGUMENT},
    rpc::{Packet, decode_message},
    wire::host::InvokeCapabilityRequest,
};
use prost::{Message, bytes::Bytes};

#[test]
fn owned_protobuf_decoding_views_the_original_record_and_keeps_attachments() {
    // Use a Bytes-backed reader for the existing payload field to observe
    // the buffer prost receives. Public generated Vec fields stay unchanged.
    #[derive(serde::Serialize, serde::Deserialize, Message)]
    struct View {
        #[prost(bytes = "bytes", tag = "3")]
        #[serde(skip)]
        payload: Bytes,
    }
    let request = InvokeCapabilityRequest {
        preferred_provider: Some("example/provider".into()),
        payload: vec![0xab; 24 * 1024],
        ..Default::default()
    };
    for extra in [0, 32] {
        let mut encoded = request.encode_to_vec();
        encoded.reserve_exact(extra);
        let start = encoded.len() - request.payload.len();
        let expected = encoded[start..].as_ptr();
        let mut packet = Packet::new(encoded);
        let index = packet.attach(vec![4, 2]).unwrap();
        let result = packet.decode::<View>(ENCODING_PROTOBUF).unwrap();
        assert_eq!(result.message.payload.as_ptr(), expected);
        assert_eq!(result.message.payload.as_ref(), request.payload);
        assert_eq!(result.attachment(&index).unwrap(), &[4, 2]);
    }
}

#[test]
fn owned_protobuf_matches_borrowed_decoding_for_duplicates_and_malformed_frames() {
    let mut bytes = vec![0x1a, 1, 7]; // payload
    bytes.extend([0x20, 1]); // unknown varint
    bytes.extend([0x1a, 2, 8, 9]); // replacement payload
    let owned =
        |data| Packet::<_, ()>::new(data).decode::<InvokeCapabilityRequest>(ENCODING_PROTOBUF);
    let borrowed = |data: &[u8]| decode_message::<InvokeCapabilityRequest>(data, ENCODING_PROTOBUF);
    let expected = borrowed(&bytes).unwrap();
    assert_eq!(expected.payload, [8, 9]);
    assert_eq!(owned(bytes.clone()).unwrap().message, expected);
    bytes.pop();
    let err = owned(bytes.clone()).unwrap_err();
    assert_eq!(err.code, STATUS_INVALID_ARGUMENT);
    assert_eq!(err.message, borrowed(&bytes).unwrap_err().message);
}

#[test]
fn protojson_bytes_stream_canonically_and_accept_both_alphabets() {
    for size in [1, 2, 3, 767, 768, 769, 24 * 1024] {
        let payload: Vec<u8> = [0xfb, 0xff, 0x3e].into_iter().cycle().take(size).collect();
        let request = InvokeCapabilityRequest {
            payload: payload.clone(),
            ..Default::default()
        };
        let encoded = Packet::<_, ()>::new(request.clone())
            .encode(ENCODING_PROTOJSON)
            .unwrap();
        assert_eq!(
            encoded.message,
            format!(r#"{{"payload":"{}"}}"#, STANDARD.encode(&payload)).as_bytes()
        );
        for engine in [STANDARD, URL_SAFE, URL_SAFE_NO_PAD] {
            let json = format!(r#"{{"payload":"{}"}}"#, engine.encode(&payload));
            let decoded = Packet::<_, ()>::new(json.into_bytes())
                .decode::<InvokeCapabilityRequest>(ENCODING_PROTOJSON)
                .unwrap();
            assert_eq!(decoded.message, request);
        }
    }
    // Escaped JSON cannot be borrowed directly from the source.
    let escaped = br#"{"payload":"\u002bw=="}"#;
    assert_eq!(
        decode_message::<InvokeCapabilityRequest>(escaped, ENCODING_PROTOJSON)
            .unwrap()
            .payload,
        [0xfb]
    );
    for bad in [br#"{"payload":"@@"}"#.as_slice(), br#"{"payload":42}"#] {
        assert_eq!(
            decode_message::<InvokeCapabilityRequest>(bad, ENCODING_PROTOJSON)
                .unwrap_err()
                .code,
            STATUS_INVALID_ARGUMENT
        );
    }
}
