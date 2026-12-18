use super::*;
use sha2::{Digest, Sha256};

#[test]
fn schema_identity_covers_both_directions() -> Result<(), serde_json::Error> {
    for (contract, contents, request, response) in [
        (
            VERIFIER,
            include_str!("../verifier.json"),
            "Input",
            "Verdict",
        ),
        (
            PLANNER,
            include_str!("../planner.json"),
            "Plan",
            "Directive",
        ),
        (
            SHOULD_STOP,
            include_str!("../should_stop.json"),
            "Input",
            "Stop",
        ),
    ] {
        let actual: [u8; 32] = Sha256::digest(contents).into();
        assert_eq!(contract.schema_sha256, actual);
        let schema: serde_json::Value = serde_json::from_str(contents)?;
        assert_eq!(schema["namespace"], NAMESPACE);
        assert_eq!(schema["operation"], contract.operation);
        assert_eq!(schema["major"], MAJOR);
        assert_eq!(schema["revision"], REVISION);
        assert_eq!(schema["max_bytes_per_message"], MAX_PAYLOAD);
        assert_eq!(schema["request"], request);
        assert_eq!(schema["response"], response);
    }
    Ok(())
}

fn verdict() -> Verdict {
    Verdict {
        score: 100,
        satisfied: true,
        evidence_quality: "verified".into(),
        critical_gaps: vec!["a".into(), "".into()],
        iteration_summary: "b".into(),
        reason: "c".into(),
    }
}

const VERDICT: &[u8] = b"\x64\x01\x03\x02\0\x01\0a\0\0\x01\0b\x01\0c";

fn check_frame<T: std::fmt::Debug + Eq>(
    wire: &[u8],
    decode: fn(&[u8]) -> Result<T, Error>,
    expected: T,
) {
    assert_eq!(decode(wire), Ok(expected));
    for end in 0..wire.len() {
        assert_eq!(decode(&wire[..end]), Err(Error::Invalid));
    }
    assert_eq!(decode(&[wire, &[0]].concat()), Err(Error::Invalid));
    assert_eq!(decode(&vec![0; MAX_PAYLOAD + 1]), Err(Error::TooLarge));
}

#[test]
fn exact_verifier_vectors_and_strict_framing() -> Result<(), Error> {
    let request = Input {
        target: "go".into(),
        transcript: "猫\0".into(),
    };
    let bytes = b"\x02\0go\x04\0\xe7\x8c\xab\0";
    assert_eq!(request.encode()?, bytes);
    check_frame(bytes, Input::decode, request);
    check_frame(bytes, Input::validate, ());
    assert_eq!(verdict().encode()?, VERDICT);
    check_frame(VERDICT, Verdict::decode, verdict());
    check_frame(VERDICT, Verdict::validate, ());
    Ok(())
}

#[test]
fn planner_vectors_cover_nested_fields_and_empty_strings() -> Result<(), Error> {
    let request = Plan {
        target: "g".into(),
        history: vec!["h".into(), "".into()],
        last: verdict(),
        planner_notes: "n".into(),
    };
    let bytes = [b"\x01\0g\x02\0\x01\0h\0\0".as_slice(), VERDICT, b"\x01\0n"].concat();
    assert_eq!(request.encode()?, bytes);
    let borrowed = VerdictRef::from(&request.last);
    assert_eq!(
        Plan::encode_parts("g", &request.history, borrowed, "n")?,
        bytes
    );
    check_frame(&bytes, Plan::decode, request);
    let reply = Directive {
        directive: "x".into(),
        continuity_brief: "".into(),
        planner_notes: "n".into(),
        strategy_change: true,
        change_note: "z".into(),
    };
    let bytes = b"\x01\0x\0\0\x01\0n\x01\x01\0z";
    assert_eq!(reply.encode()?, bytes);
    check_frame(bytes, Directive::decode, reply);
    Ok(())
}

#[test]
fn stop_vectors_and_invalid_flags() -> Result<(), Error> {
    let reply = Stop {
        stop: false,
        reason: "no".into(),
    };
    let bytes = b"\0\x02\0no";
    assert_eq!(reply.encode()?, bytes);
    check_frame(bytes, Stop::decode, reply);
    assert_eq!(Stop::decode(b"\x02\0\0"), Err(Error::Invalid));
    assert_eq!(
        Directive::decode(b"\0\0\0\0\0\0\x02\0\0"),
        Err(Error::Invalid)
    );
    Ok(())
}

#[test]
fn rejects_invalid_utf8_lengths_counts_and_domain_values() {
    for bytes in [
        b"\xff\xff".as_slice(),
        b"\x01\0\xff\0\0",
        b"\x01\0\xc3\x01\0\xa9",
    ] {
        assert_eq!(Input::validate(bytes), Err(Error::Invalid));
        assert_eq!(Input::decode(bytes), Err(Error::Invalid));
    }
    assert_eq!(Plan::decode(b"\0\0\xff\xff"), Err(Error::Invalid));
    for (index, value) in [
        (0, 101),
        (1, 2),
        (2, 4),
        (4, 255),
        (6, 255),
        (7, 255),
        (12, 255),
        (15, 255),
    ] {
        let mut bad = VERDICT.to_vec();
        bad[index] = value;
        assert_eq!(Verdict::validate(&bad), Err(Error::Invalid));
        assert_eq!(Verdict::decode(&bad), Err(Error::Invalid));
    }
    assert_eq!(
        Verdict {
            score: 101,
            ..verdict()
        }
        .encode(),
        Err(Error::Invalid)
    );
    assert_eq!(
        Verdict {
            evidence_quality: "unknown".into(),
            ..verdict()
        }
        .encode(),
        Err(Error::Invalid)
    );
}

#[test]
fn encoded_limits_include_headers_and_count_empty_items() -> Result<(), Error> {
    let full = "x".repeat(MAX_PAYLOAD - 4);
    let bytes = Input::encode_parts("", &full)?;
    assert_eq!(bytes.len(), MAX_PAYLOAD);
    Input::validate(&bytes)?;
    assert_eq!(Input::encode_parts("!", &full), Err(Error::TooLarge));
    let mut last = verdict();
    last.reason = "x".repeat(MAX_PAYLOAD - (VERDICT.len() - 1));
    let bytes = last.encode()?;
    assert_eq!(bytes.len(), MAX_PAYLOAD);
    Verdict::validate(&bytes)?;
    assert_eq!(Plan::encode_parts("", &[], &last, ""), Err(Error::TooLarge));
    last.reason.push('!');
    assert_eq!(last.encode(), Err(Error::TooLarge));
    let many = vec![String::new(); MAX_PAYLOAD / 2];
    assert_eq!(
        Plan::encode_parts("", &many, &verdict(), ""),
        Err(Error::TooLarge)
    );
    Ok(())
}
