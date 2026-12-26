use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const JSONRPC_VERSION: &str = "2.0";

pub mod codes {
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    pub const VETO: i64 = 1;
    pub const CAPABILITY_DENIED: i64 = -32001;
    pub const PERMISSION_DENIED: i64 = -32002;
    pub const TOOL_FAILED: i64 = -32003;
}

/// JSON-RPC 2.0 request/response identifier supporting both numeric (`u64`)
/// and string (`"bus:1"`) IDs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcId {
    Number(u64),
    String(String),
}

impl JsonRpcId {
    #[must_use]
    pub const fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(n) => Some(*n),
            Self::String(_) => None,
        }
    }

    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Number(_) => None,
            Self::String(s) => Some(s.as_str()),
        }
    }
}

impl fmt::Display for JsonRpcId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(n) => write!(f, "{n}"),
            Self::String(s) => f.write_str(s),
        }
    }
}

impl From<u64> for JsonRpcId {
    fn from(n: u64) -> Self {
        Self::Number(n)
    }
}

impl From<String> for JsonRpcId {
    fn from(s: String) -> Self {
        Self::String(s)
    }
}

impl From<&str> for JsonRpcId {
    fn from(s: &str) -> Self {
        Self::String(s.to_owned())
    }
}

impl PartialEq<u64> for JsonRpcId {
    fn eq(&self, other: &u64) -> bool {
        matches!(self, Self::Number(n) if n == other)
    }
}

impl PartialEq<str> for JsonRpcId {
    fn eq(&self, other: &str) -> bool {
        matches!(self, Self::String(s) if s == other)
    }
}

impl PartialEq<&str> for JsonRpcId {
    fn eq(&self, other: &&str) -> bool {
        matches!(self, Self::String(s) if s == *other)
    }
}

macro_rules! rpc_struct {
    ($($name:ident { $($(#[$m:meta])* $f:ident: $t:ty),* $(,)? })*) => {
        $(#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] pub struct $name { $($(#[$m])* pub $f: $t,)* })*
    };
}

rpc_struct! {
    JsonRpcRequest { jsonrpc: String, id: JsonRpcId, method: String, #[serde(default)] params: Value }
    JsonRpcResponse { jsonrpc: String, id: JsonRpcId, #[serde(default, skip_serializing_if = "Option::is_none")] result: Option<Value>, #[serde(default, skip_serializing_if = "Option::is_none")] error: Option<JsonRpcError> }
    JsonRpcError { code: i64, message: String, #[serde(default, skip_serializing_if = "Option::is_none")] data: Option<Value> }
    JsonRpcNotification { jsonrpc: String, method: String, #[serde(default)] params: Value }
}

impl JsonRpcRequest {
    #[must_use]
    pub fn new(id: impl Into<JsonRpcId>, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.into(),
            id: id.into(),
            method: method.into(),
            params,
        }
    }
}
impl JsonRpcResponse {
    #[must_use]
    pub fn ok(id: impl Into<JsonRpcId>, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.into(),
            id: id.into(),
            result: Some(result),
            error: None,
        }
    }
    #[must_use]
    pub fn err(id: impl Into<JsonRpcId>, code: i64, message: impl Into<String>) -> Self {
        Self::from_error(
            id,
            JsonRpcError {
                code,
                message: message.into(),
                data: None,
            },
        )
    }
    #[must_use]
    pub fn from_error(id: impl Into<JsonRpcId>, error: JsonRpcError) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.into(),
            id: id.into(),
            result: None,
            error: Some(error),
        }
    }
}
impl JsonRpcNotification {
    #[must_use]
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.into(),
            method: method.into(),
            params,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Request(JsonRpcRequest),
    Response(JsonRpcResponse),
    Notification(JsonRpcNotification),
}

impl Frame {
    pub fn parse(line: &str) -> Result<Self, String> {
        let value: Value = serde_json::from_slice(line.as_bytes()).map_err(|e| e.to_string())?;
        let obj = value.as_object().ok_or("frame is not a JSON object")?;
        if obj.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
            return Err("invalid jsonrpc version".into());
        }
        if obj.contains_key("result") && obj.contains_key("error") {
            return Err("frame contains both result and error".into());
        }
        match (
            obj.contains_key("method"),
            obj.contains_key("id"),
            obj.contains_key("result") || obj.contains_key("error"),
        ) {
            (true, true, _) => serde_json::from_value(value).map(Self::Request),
            (true, false, _) => serde_json::from_value(value).map(Self::Notification),
            (false, _, true) => serde_json::from_value(value).map(Self::Response),
            _ => return Err("frame is neither request, response, nor notification".into()),
        }
        .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_rpc_id_roundtrips_u64_and_string() {
        let num_req =
            Frame::parse(r#"{"jsonrpc":"2.0","id":42,"method":"initialize","params":{}}"#).unwrap();
        assert_eq!(
            num_req,
            Frame::Request(JsonRpcRequest::new(42u64, "initialize", json!({})))
        );

        let str_req =
            Frame::parse(r#"{"jsonrpc":"2.0","id":"bus:1","method":"bus/invoke","params":{}}"#)
                .unwrap();
        assert_eq!(
            str_req,
            Frame::Request(JsonRpcRequest::new("bus:1", "bus/invoke", json!({})))
        );

        let str_resp = JsonRpcResponse::from_error(
            "bus:2",
            JsonRpcError {
                code: codes::PERMISSION_DENIED,
                message: "denied".into(),
                data: Some(json!({"bus_status": 7})),
            },
        );
        let wire = serde_json::to_string(&str_resp).unwrap();
        assert_eq!(Frame::parse(&wire).unwrap(), Frame::Response(str_resp));

        // Reject null, negative, float, and boolean IDs.
        for bad in [
            r#"{"jsonrpc":"2.0","id":null,"method":"bus/invoke","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":-1,"method":"bus/invoke","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":1.5,"method":"bus/invoke","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":true,"method":"bus/invoke","params":{}}"#,
        ] {
            assert!(Frame::parse(bad).is_err(), "expected error for {bad}");
        }
    }
}
