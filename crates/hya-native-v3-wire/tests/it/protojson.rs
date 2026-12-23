//! Check canonical JSON for every directly declared 64-bit field.
#![allow(missing_docs, clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};

use hya_native_v3_wire::{DESCRIPTOR_SET, wire};
use prost::Message;
use prost_types::field_descriptor_proto::Type;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};

type Goldens = BTreeMap<String, Map<String, Value>>;

fn check<T>(goldens: &mut Goldens, name: &str)
where
    T: Default + Message + DeserializeOwned + Serialize,
{
    let fields = goldens.remove(name).unwrap();
    // Exercise each field separately so alternatives within oneof can be tested.
    for (key, value) in fields {
        let mut expected = Map::new();
        expected.insert(key.clone(), value);
        let mut input = expected.clone();
        input.insert("futureField".into(), json!({"nested": [true, null]}));

        let typed: T = serde_json::from_value(Value::Object(input)).unwrap();
        // The canonical strings also accept exact JSON integer literals.
        if let Some(decimal) = expected[&key].as_str() {
            let number: Value = serde_json::from_str(decimal).unwrap();
            let numeric: T =
                serde_json::from_value(Value::Object(Map::from_iter([(key.clone(), number)])))
                    .unwrap();
            assert_eq!(
                numeric.encode_to_vec(),
                typed.encode_to_vec(),
                "{name}.{key}"
            );
        }

        let mut bytes = typed.encode_to_vec();
        // Unknown protobuf field 127, varint 1.
        bytes.extend_from_slice(&[0xf8, 0x07, 0x01]);
        let decoded = T::decode(bytes.as_slice()).unwrap();
        assert_eq!(
            serde_json::to_value(decoded).unwrap(),
            Value::Object(expected),
            "{name}.{key}"
        );
    }
}

#[test]
fn protojson_and_protobuf_round_trip_64_bit_fields() {
    let mut goldens: Goldens =
        serde_json::from_str(include_str!("../golden/protojson64.json")).unwrap();
    macro_rules! messages {
        ($($name:ident),+ $(,)?) => {
            $(check::<wire::$name>(&mut goldens, concat!("hya.native.v3.", stringify!($name)));)+
        };
        ($pkg:ident: $($name:ident),+ $(,)?) => {
            $(check::<wire::$pkg::$name>(
                &mut goldens,
                concat!("hya.native.v3.", stringify!($pkg), ".", stringify!($name)),
            );)+
        };
    }
    messages!(bundle: AcceptBusStreamRequest, ExecuteCapabilityRequest, ExportRef, ServiceSession, StopRequest, HookRegistration, CompactionInput, ToolAfterInput, TurnAdmitOutcome, InterceptRequest, InvokeDeclaredRequest, AwaitReadinessRequest, RunRequest, HandleRequest, UriReadRequest, WriteRequest, AdmitRequest, CommitNotice, StateHandle, InitRequest, ApplyRequest, ReducerReadRequest, ReleaseRequest, ToolBatchItem, SubmitBatchRequest, CancelledCall, CancelBatchRequest, EffectsRequest, CancelOperationRequest, RewriteContext, BeforeRoundRequest, RewriteNowRequest, NormalizeRequest, ProviderAttemptError, ProviderAttemptObservation);
    messages!(
        SequenceRange,
        TokenUsage,
        ToolResult,
        Message,
        PermissionOutcome,
        ToolPartState,
        SessionFence,
        PreparedEventCapability,
        ConduitRef,
        ViewRef,
        FileStamp,
        FileState,
        Envelope,
        TurnBindingRecorded,
        EventToolResult,
        ContextCompacted
    );
    messages!(handshake: Export, MountOffer, Registration, ConduitDeclaration, CapabilityOffer);
    messages!(host: SessionSummary, ExpectedSequence, ClaimRequest, ClaimLease, ProjectFileChange, ProjectSessionChange, ProjectionView, TodoView, UsageTotals, ProjectedMessage, ReadEventsResponse, ReadExtensionStateResponse, StageExtensionEventRequest, ProjectChangesRequest, StateEntry, PutStateRequest, RenewClaimRequest, ResolvedModelRoute, RunTurnWithAdmissionRequest, SubscribeRequest, GetWatermarksResponse, AdmitResponse, CancelRequest, DrainResponse, JobRef, RegisterJobResponse, AcquireRequest, AcquireResponse, ReleaseRequest, ReadTranscriptResponse, BeforeCompactionRequest, AfterCompactionRequest, AppendRewriteRequest, CompactRewriteRequest, CompleteRewriteRequest, MeasureRequest, MeasureResponse, OpenBusStreamRequest, OpenBusStreamResponse, RewriteMessageSize, RewritePartSize, SpillRequest, SpillResponse, FileReservation, PostWriteEffect, ToolEffect, EffectCompletion, RunAgentRequest, ProbeAccountResponse);
    messages!(provider: HeaderBinding, RequestAuthority, EncodeInput, EncodeSegment, SegmentInvalidation, EncodeRequest, EncodeResponse, BodySlice, OpenDecoderRequest, OpenDecoderResponse, DecodeReadRequest, DecodeReadResponse, ReleaseDecoderRequest, ReleaseEncoderRequest, CatalogPageRequest, CatalogParseRequest, CompactReplyRequest, OAuthRegistration, OAuthPrompt, OAuthCredentialReceipt, OAuthStepResponse, StartRequest, RevokeRequest, AdvanceRequest, ReleaseRequest, FormField, PostRequest, PostResponse, SaveCredentialRequest);
    messages!(stream: SessionLifecycle, TransientState, CommitReceipt, HookObservation);
    assert!(goldens.is_empty(), "unexercised golden types: {goldens:?}");
}

#[test]
fn goldens_cover_every_64_bit_field() {
    let goldens: Goldens =
        serde_json::from_str(include_str!("../golden/protojson64.json")).unwrap();
    let descriptors = prost_types::FileDescriptorSet::decode(DESCRIPTOR_SET).unwrap();
    let mut expected = BTreeMap::new();
    let is_64_bit = |ty| {
        matches!(
            ty,
            Type::Int64 | Type::Uint64 | Type::Sint64 | Type::Fixed64 | Type::Sfixed64
        )
    };
    for file in descriptors
        .file
        .iter()
        .filter(|file| file.package().starts_with("hya.native.v3"))
    {
        for message in &file.message_type {
            let name = format!("{}.{}", file.package(), message.name());
            let mut keys = BTreeSet::new();
            for field in &message.field {
                let map_entry = message.nested_type.iter().find(|entry| {
                    entry.options.as_ref().is_some_and(|opts| opts.map_entry())
                        && field.type_name().ends_with(&format!(
                            ".{}.{}",
                            message.name(),
                            entry.name()
                        ))
                });
                if is_64_bit(field.r#type())
                    || map_entry.is_some_and(|entry| {
                        entry
                            .field
                            .iter()
                            .any(|entry_field| is_64_bit(entry_field.r#type()))
                    })
                {
                    keys.insert(field.json_name().to_owned());
                }
            }
            if !keys.is_empty() {
                expected.insert(name, keys);
            }
        }
    }
    let actual = goldens
        .into_iter()
        .map(|(name, fields)| (name, fields.into_iter().map(|(key, _)| key).collect()))
        .collect();
    assert_eq!(expected, actual);
}

#[test]
fn raw_paths_and_zero_attachment_index_preserve_presence() {
    let request = wire::host::SpawnSessionAndRunRequest {
        workdir: Some(vec![b'/', 0xff]),
        metadata: Some(wire::AttachmentRef { index: 0 }),
        ..Default::default()
    };
    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json, json!({"workdir": "L/8=", "metadata": {}}));
    let decoded: wire::host::SpawnSessionAndRunRequest = serde_json::from_value(json).unwrap();
    assert_eq!(decoded, request);
}

#[test]
fn model_cost_preserves_pbjson_float_serialization_and_decoding() {
    let cost = wire::provider::ModelCost {
        input: f64::INFINITY,
        output: f64::NAN,
        cache_read: Some(f64::INFINITY),
        cache_write: Some(2.5),
    };
    let encoded = serde_json::to_value(cost).unwrap();
    assert_eq!(
        encoded,
        json!({
            "input": null,
            "output": null,
            "cacheRead": null,
            "cacheWrite": 2.5,
        })
    );

    let parsed: wire::provider::ModelCost =
        serde_json::from_str(r#"{"input": "Infinity", "cacheRead": null, "cacheRead": 1.25}"#)
            .unwrap();
    assert!(parsed.input.is_infinite() && parsed.input.is_sign_positive());
    assert_eq!(parsed.cache_read, Some(1.25));

    assert!(serde_json::from_str::<wire::provider::ModelCost>(r#"{"input": null}"#).is_err());
    assert!(serde_json::from_str::<wire::provider::ModelCost>("[]").is_err());
}
