use super::*;

const TRANSCRIPT: &str = "初回\0\n[Assistant] verified-42";

type Request = Packet<ExecuteCapabilityRequest, AttachmentData>;

fn packet(exact: &Spec, payload: Vec<u8>) -> Request {
    Packet::new(ExecuteCapabilityRequest {
        handle: HANDLE,
        exact: Some(exact.clone()),
        payload,
    })
}

fn json(condition: &str, transcript: &str) -> Vec<u8> {
    serde_json::json!({"condition": condition, "transcript": transcript})
        .to_string()
        .into_bytes()
}

fn binary(condition: &str, transcript: &str) -> Result<Vec<u8>, CallError> {
    binary::Request {
        condition,
        transcript,
    }
    .encode()
    .map_err(|_| STATUS_INVALID_ARGUMENT.into())
}

fn rejected(request: Request, code: u32) {
    assert!(matches!(evaluate(request), Err(err) if err.code == code));
}

#[test]
fn both_revisions_share_one_export_and_return_the_exact_contract() -> Result<(), CallError> {
    let desc = Evaluator.describe();
    assert_eq!(desc.exports.len(), 1);
    assert_eq!(desc.exports[0].handle, HANDLE);
    let offers: Vec<_> = desc
        .capability_offers
        .iter()
        .map(|offer| {
            assert_eq!(offer.handle, HANDLE);
            offer.spec.as_ref()
        })
        .collect();
    assert_eq!(offers, [Some(&*JSON), Some(&*BINARY)]);
    for (transcript, met) in [(TRANSCRIPT, true), ("[Assistant] pending", false)] {
        let reply = evaluate(packet(&BINARY, binary(CONDITION, transcript)?))?;
        assert!(reply.attachments.is_empty());
        assert_eq!(reply.message.exact.as_ref(), Some(&*BINARY));
        assert_eq!(
            binary::Verdict::decode(&reply.message.payload),
            Ok(binary::Verdict {
                met,
                reason: "independent binary verdict"
            })
        );
        let reply = evaluate(packet(&JSON, json(CONDITION, transcript)))?;
        assert!(reply.attachments.is_empty());
        assert_eq!(reply.message.exact.as_ref(), Some(&*JSON));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&reply.message.payload).ok(),
            Some(serde_json::json!({"met":met, "reason":"independent bus verdict"}))
        );
    }
    Ok(())
}

#[test]
fn rejects_wrong_identity_handles_and_attachments() -> Result<(), CallError> {
    let valid = || binary(CONDITION, TRANSCRIPT).map(|bytes| packet(&BINARY, bytes));
    let mut request = valid()?;
    request.message.handle += 1;
    rejected(request, STATUS_INVALID_ARGUMENT);
    let mut request = valid()?;
    request.message.exact = None;
    rejected(request, STATUS_INVALID_ARGUMENT);
    let mut request = valid()?;
    request.attach(AttachmentData {
        media: 0,
        bytes: vec![],
    })?;
    rejected(request, STATUS_INVALID_ARGUMENT);
    for spec in [
        Spec {
            namespace: "other".into(),
            ..BINARY.clone()
        },
        Spec {
            operation: "other".into(),
            ..BINARY.clone()
        },
        Spec {
            major: 2,
            ..BINARY.clone()
        },
        Spec {
            revision: 1,
            ..BINARY.clone()
        },
        Spec {
            schema_sha256: vec![0; 32],
            ..BINARY.clone()
        },
    ] {
        rejected(
            packet(&spec, binary(CONDITION, TRANSCRIPT)?),
            STATUS_INVALID_ARGUMENT,
        );
    }
    Ok(())
}

#[test]
fn does_not_infer_codec_from_bytes_or_silently_accept_rejection() -> Result<(), CallError> {
    for payload in [
        json(CONDITION, TRANSCRIPT),
        vec![1, 0, 0],
        vec![1, 0, 0, 0, 255],
        binary(JSON_ONLY, TRANSCRIPT)?,
        binary("Unsupported condition", TRANSCRIPT)?,
    ] {
        rejected(packet(&BINARY, payload), STATUS_INVALID_ARGUMENT);
    }
    for payload in [
        binary(CONDITION, TRANSCRIPT)?,
        b"{".to_vec(),
        br#"["Return the release marker",""]"#.to_vec(),
        json("Unsupported condition", TRANSCRIPT),
    ] {
        rejected(packet(&JSON, payload), STATUS_INVALID_ARGUMENT);
    }
    evaluate(packet(&JSON, json(JSON_ONLY, TRANSCRIPT)))?;
    Ok(())
}

#[test]
fn counts_headers_and_escapes_against_each_payload_limit() -> Result<(), CallError> {
    assert_eq!(binary::MAX_PAYLOAD, bus::MAX_PAYLOAD);
    for (spec, overhead) in [
        (&*BINARY, binary(CONDITION, "")?.len()),
        (&*JSON, json(CONDITION, "").len()),
    ] {
        let transcript = "x".repeat(bus::MAX_PAYLOAD - overhead);
        let mut payload = if spec == &*BINARY {
            binary(CONDITION, &transcript)?
        } else {
            json(CONDITION, &transcript)
        };
        assert_eq!(payload.len(), bus::MAX_PAYLOAD);
        evaluate(packet(spec, payload.clone()))?;
        payload.push(b' ');
        rejected(packet(spec, payload), STATUS_RESOURCE_EXHAUSTED);
    }
    Ok(())
}
