//! `google.protobuf` well-known types with ProtoJSON serialization.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};

macro_rules! proto_defs {
    ($($doc:literal $(#[$m:meta])* pub struct $n:ident { $($fd:literal $f:ident : $t:ty => [$($p:tt)+]),+ })*) => {$(
        #[doc = $doc] $(#[$m])* #[derive(Clone, PartialEq, prost::Message)]
        pub struct $n { $(#[doc = $fd] #[prost($($p)+)] pub $f: $t),+ }
    )*};
}
proto_defs! {
    "A point in time as seconds and nanoseconds since the Unix epoch." #[derive(Copy, Eq, Hash)] pub struct Timestamp { "Whole seconds since the Unix epoch." seconds: i64 => [int64, tag = "1"], "Nanoseconds within the second." nanos: i32 => [int32, tag = "2"] }
}

impl Timestamp {
    /// Convert signed Unix milliseconds to a normalized protobuf timestamp.
    #[must_use]
    pub fn from_millis(ms: i64) -> Self {
        Self {
            seconds: ms.div_euclid(1000),
            nanos: (ms.rem_euclid(1000) * 1_000_000) as i32,
        }
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let ns = u32::try_from(self.nanos).map_err(|_| ser::Error::custom("invalid nanos"))?;
        let dt = DateTime::<Utc>::from_timestamp(self.seconds, ns)
            .ok_or_else(|| ser::Error::custom("invalid datetime"))?;
        s.serialize_str(&dt.to_rfc3339())
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let dt =
            DateTime::parse_from_rfc3339(&String::deserialize(d)?).map_err(de::Error::custom)?;
        Ok(Self {
            seconds: dt.timestamp(),
            nanos: dt.timestamp_subsec_nanos() as i32,
        })
    }
}

/// JSON values as defined by `google.protobuf`.
pub mod value {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};
    use std::collections::HashMap;
    proto_defs! {
    "A JSON object." #[derive(Serialize, Deserialize)] #[serde(transparent)] pub struct Struct { "The object's members." fields: HashMap<String, Value> => [map = "string, message", tag = "1"] }
    "A JSON value." #[derive(Serialize, Deserialize)] #[serde(transparent)] pub struct Value { "The kind of value; `None` reads and writes as JSON `null`." kind: Option<Kind> => [oneof = "Kind", tags = "1, 2, 3, 4, 5, 6"] }
    "A JSON array." #[derive(Serialize, Deserialize)] #[serde(transparent)] pub struct ListValue { "The array's elements." values: Vec<Value> => [message, repeated, tag = "1"] }
    }
    macro_rules! kind_enum { ($($d:literal $v:ident($t:ty) => [$($p:tt)+])*) => {
        /// One JSON value.
        #[derive(Clone, PartialEq, prost::Oneof)]
        pub enum Kind { $(#[doc = $d] #[prost($($p)+)] $v($t),)* }
    }; }
    kind_enum! {
        "`null`." NullValue(i32) => [enumeration = "NullValue", tag = "1"] "A number." NumberValue(f64) => [double, tag = "2"]
        "A string." StringValue(String) => [string, tag = "3"] "A boolean." BoolValue(bool) => [bool, tag = "4"]
        "An object." StructValue(Struct) => [message, tag = "5"] "An array." ListValue(ListValue) => [message, tag = "6"]
    }
    /// The JSON `null` of [`Kind::NullValue`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
    #[repr(i32)]
    pub enum NullValue {
        /// `null`.
        NullValue = 0,
    }

    impl Serialize for Kind {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            match self {
                Self::NullValue(_) => s.serialize_unit(),
                Self::StringValue(t) => s.serialize_str(t),
                Self::BoolValue(b) => s.serialize_bool(*b),
                Self::StructValue(v) => v.serialize(s),
                Self::ListValue(v) => v.serialize(s),
                Self::NumberValue(n) if n.is_finite() => s.serialize_f64(*n),
                Self::NumberValue(_) => Err(ser::Error::custom("non-finite google.protobuf.Value")),
            }
        }
    }

    impl<'de> Deserialize<'de> for Kind {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            const EXACT: u64 = 1 << f64::MANTISSA_DIGITS;
            #[derive(Deserialize)]
            #[serde(untagged)]
            enum Raw {
                Bool(bool),
                Int(i64),
                Uint(u64),
                Float(f64),
                Str(String),
                List(Vec<Value>),
                Map(HashMap<String, Value>),
                Null,
            }
            Ok(match Raw::deserialize(d)? {
                Raw::Null => Self::NullValue(0),
                Raw::Bool(b) => Self::BoolValue(b),
                Raw::Float(n) => Self::NumberValue(n),
                Raw::Str(s) => Self::StringValue(s),
                Raw::Int(n) if n.unsigned_abs() < EXACT => Self::NumberValue(n as f64),
                Raw::Uint(n) if n < EXACT => Self::NumberValue(n as f64),
                Raw::Int(_) | Raw::Uint(_) => {
                    return Err(de::Error::custom("out of range integral"));
                }
                Raw::List(values) => Self::ListValue(ListValue { values }),
                Raw::Map(fields) => Self::StructValue(Struct { fields }),
            })
        }
    }
}
pub use value::{ListValue, NullValue, Struct, Value};
