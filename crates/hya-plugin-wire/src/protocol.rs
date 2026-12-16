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

macro_rules! rpc_struct {
    ($($name:ident { $($(#[$m:meta])* $f:ident: $t:ty),* $(,)? })*) => {
        $(#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] pub struct $name { $($(#[$m])* pub $f: $t,)* })*
    };
}

rpc_struct! {
    JsonRpcRequest { jsonrpc: String, id: u64, method: String, #[serde(default)] params: Value }
    JsonRpcResponse { jsonrpc: String, id: u64, #[serde(default, skip_serializing_if = "Option::is_none")] result: Option<Value>, #[serde(default, skip_serializing_if = "Option::is_none")] error: Option<JsonRpcError> }
    JsonRpcError { code: i64, message: String, #[serde(default, skip_serializing_if = "Option::is_none")] data: Option<Value> }
    JsonRpcNotification { jsonrpc: String, method: String, #[serde(default)] params: Value }
}

impl JsonRpcRequest {
    #[must_use]
    pub fn new(id: u64, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.into(),
            id,
            method: method.into(),
            params,
        }
    }
}
impl JsonRpcResponse {
    #[must_use]
    pub fn ok(id: u64, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.into(),
            id,
            result: Some(result),
            error: None,
        }
    }
    #[must_use]
    pub fn err(id: u64, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.into(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data: None,
            }),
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
