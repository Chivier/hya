//! JSON and protobuf conversions shared by hosts and protocol bindings.
use crate::protobuf::{ListValue, Struct as PbStruct, Value as PbValue, value::Kind as PbKind};
use serde_json::Value;

/// Convert a JSON object to a protobuf Struct. Non-objects become empty structs.
pub fn to_struct(v: Value) -> PbStruct {
    let map = match v {
        Value::Object(m) => m,
        _ => Default::default(),
    };
    PbStruct {
        fields: map.into_iter().map(|(k, v)| (k, to_pb_value(v))).collect(),
    }
}
/// Convert a JSON value to its protobuf representation.
pub fn to_pb_value(v: Value) -> PbValue {
    let kind = match v {
        Value::Null => PbKind::NullValue(0),
        Value::Bool(b) => PbKind::BoolValue(b),
        Value::Number(n) => PbKind::NumberValue(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => PbKind::StringValue(s),
        Value::Array(a) => PbKind::ListValue(ListValue {
            values: a.into_iter().map(to_pb_value).collect(),
        }),
        Value::Object(m) => PbKind::StructValue(to_struct(Value::Object(m))),
    };
    PbValue { kind: Some(kind) }
}
/// Convert a protobuf Struct to a JSON object.
pub fn from_struct(v: &PbStruct) -> Value {
    serde_json::to_value(v).unwrap_or_else(|_| Value::Object(Default::default()))
}
