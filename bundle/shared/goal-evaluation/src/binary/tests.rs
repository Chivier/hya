use super::*;
use sha2::{Digest, Sha256};

#[test]
fn binary_contract_matches_digest() {
    let actual: [u8; 32] = Sha256::digest(include_bytes!("../../v2.json")).into();
    assert_eq!(actual, SCHEMA_SHA256);
    assert_ne!(actual, crate::SCHEMA_SHA256);
}

#[test]
fn golden_vectors_use_byte_lengths_and_borrow_message_fields() -> Result<(), Error> {
    let request = Request {
        condition: "合\0",
        transcript: "✅\n",
    };
    let bytes = b"\x04\x00\x00\x00\xe5\x90\x88\x00\xe2\x9c\x85\n";
    assert_eq!(request.encode()?, bytes);
    let decoded = Request::decode(bytes)?;
    assert_eq!(decoded, request);
    assert_eq!(decoded.condition.as_ptr(), bytes[4..].as_ptr());
    assert_eq!(decoded.transcript.as_ptr(), bytes[8..].as_ptr());

    let verdict = Verdict {
        met: true,
        reason: "好\0",
    };
    let bytes = b"\x01\xe5\xa5\xbd\0";
    assert_eq!(verdict.encode()?, bytes);
    let decoded = Verdict::decode(bytes)?;
    assert_eq!(decoded, verdict);
    assert_eq!(decoded.reason.as_ptr(), bytes[1..].as_ptr());
    Ok(())
}

#[test]
fn empty_fields_have_exact_minimum_encodings() -> Result<(), Error> {
    let request = Request {
        condition: "",
        transcript: "",
    };
    assert_eq!(request.encode()?, [0; 4]);
    assert_eq!(Request::decode(&[0; 4])?, request);
    let verdict = Verdict {
        met: false,
        reason: "",
    };
    assert_eq!(verdict.encode()?, [0]);
    assert_eq!(Verdict::decode(&[0])?, verdict);
    Ok(())
}

#[test]
fn reject_truncated_headers_and_invalid_field_boundaries() {
    for len in 0..4 {
        assert_eq!(Request::decode(&[0; 4][..len]), Err(Error::Invalid));
    }
    for bytes in [
        &b"\x02\0\0\0x"[..],
        b"\xff\xff\xff\xff",
        b"\x01\0\0\0\xc3\xa9",
        b"\x01\0\0\0\xff",
        b"\0\0\0\0\xff",
    ] {
        assert_eq!(Request::decode(bytes), Err(Error::Invalid));
    }
    for bytes in [&b""[..], b"\x02", b"\xff", b"\x01\xc3"] {
        assert_eq!(Verdict::decode(bytes), Err(Error::Invalid));
    }
}

#[test]
fn encoded_limit_includes_headers_and_never_truncates() -> Result<(), Error> {
    let text = "x".repeat(MAX_PAYLOAD);
    for request in [
        Request {
            condition: "",
            transcript: &text[..MAX_PAYLOAD - 4],
        },
        Request {
            condition: &text[..MAX_PAYLOAD - 4],
            transcript: "",
        },
    ] {
        let mut bytes = request.encode()?;
        assert_eq!(bytes.len(), MAX_PAYLOAD);
        assert_eq!(Request::decode(&bytes)?, request);
        bytes.push(b'x');
        assert_eq!(Request::decode(&bytes), Err(Error::TooLarge));
    }
    let too_large = Request {
        condition: "y",
        transcript: &text[..MAX_PAYLOAD - 4],
    };
    assert_eq!(too_large.encode(), Err(Error::TooLarge));

    let verdict = Verdict {
        met: false,
        reason: &text[..MAX_PAYLOAD - 1],
    };
    let mut bytes = verdict.encode()?;
    assert_eq!(bytes.len(), MAX_PAYLOAD);
    assert_eq!(Verdict::decode(&bytes)?, verdict);
    let too_large = Verdict {
        reason: &text,
        ..verdict
    };
    assert_eq!(too_large.encode(), Err(Error::TooLarge));
    bytes.push(b'x');
    assert_eq!(Verdict::decode(&bytes), Err(Error::TooLarge));
    Ok(())
}
