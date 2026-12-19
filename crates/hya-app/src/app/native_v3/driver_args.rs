//! A driver reads its arguments during Run. The outbound call keeps borrowed
//! bytes alive until completion, so no transferable slab is needed.
use crate::app::native_rpc::rpc_error;
use crate::tool::host_runtime::{DriverRequest, HostError};
use crate::tool_loader::Attachment;
use hya_native_v3_wire::{
    ffi::MEDIA_JSON,
    rpc::Packet,
    wire::{self as w, bundle as b},
};
use serde_json::Value;

pub(super) fn attach(
    pkt: &mut Packet<b::RunRequest, Attachment>,
    args: Value,
) -> Result<Option<w::AttachmentRef>, HostError> {
    if args.is_null() {
        return Ok(None);
    }
    let data = encode(&args).map_err(|e| HostError::InvalidInput(e.to_string()))?;
    pkt.attach(Attachment::Bytes {
        media: MEDIA_JSON,
        data,
    })
    .map(Some)
    .map_err(rpc_error)
}

// The CLI supplies agent and model even for context-independent drivers.
// Larger metadata takes the ordinary path to preserve the control limit,
// including worst-case escaping in ProtoJSON.
pub(super) fn can_project(req: &DriverRequest) -> bool {
    req.args.is_object()
        && req.workdir.as_os_str().len()
            + req.agent.as_ref().map_or(0, |a| a.as_str().len())
            + req.model.as_ref().map_or(0, |m| m.as_str().len())
            <= 4096
}

fn encode(args: &Value) -> serde_json::Result<Vec<u8>> {
    let Value::Object(fields) = args else {
        return serde_json::to_vec(args);
    };
    let mut buf = Vec::with_capacity(128);
    buf.push(b'{');
    for (key, value) in fields {
        if buf.len() > 1 {
            buf.push(b',');
        }
        serde_json::to_writer(&mut buf, key)?;
        buf.push(b':');
        if let Value::String(s) = value
            && s.len() >= 256
            && hya_native_v3_wire::codec::plain_json_string(s)
        {
            // Include space for quotes and the following small fields.
            buf.reserve(s.len() + 128);
            buf.push(b'"');
            buf.extend_from_slice(s.as_bytes());
            buf.push(b'"');
        } else {
            serde_json::to_writer(&mut buf, value)?;
        }
    }
    buf.push(b'}');
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn argument_attachment_preserves_absence_media_and_contents() -> anyhow::Result<()> {
        let mut pkt = Packet::new(b::RunRequest::default());
        assert!(attach(&mut pkt, Value::Null)?.is_none());
        assert!(pkt.attachments.is_empty());
        for args in [
            json!({}),
            json!(false),
            json!(42),
            json!("text"),
            json!([null, ""]),
            json!({"quoted\"key": "💬".repeat(256), "a": [], "nested":{"b": 0.25}}),
        ] {
            let expected = serde_json::to_vec(&args)?;
            let id = attach(&mut pkt, args)?.ok_or_else(|| anyhow::anyhow!("missing args"))?;
            let Attachment::Bytes { media, data } = pkt.attachment(&id)? else {
                panic!("driver arguments must not allocate a transfer slab");
            };
            assert_eq!(*media, MEDIA_JSON);
            assert_eq!(*data, expected);
        }
        Ok(())
    }

    #[test]
    fn bulk_strings_match_serde_json_for_all_ascii_and_tails() -> serde_json::Result<()> {
        for len in [255, 256, 257, 4096, 24576] {
            let value = json!({"long": "x".repeat(len), "more": "中".repeat(len), "flag": true});
            assert_eq!(encode(&value)?, serde_json::to_vec(&value)?);
        }
        for ch in 0..=127u8 {
            for offset in [0, 31, 127, 255, 256] {
                let mut s = "x".repeat(256);
                s.insert(offset, char::from(ch));
                let value = json!({"key\n":s, "slash\\":false});
                assert_eq!(encode(&value)?, serde_json::to_vec(&value)?);
            }
        }
        Ok(())
    }
}
