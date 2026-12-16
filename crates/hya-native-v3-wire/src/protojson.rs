//! Canonical ProtoJSON serde helpers shared by generated protobuf types.

#![allow(dead_code, clippy::all)]

use std::collections::BTreeMap;
use std::fmt::{self, Display};
use std::marker::PhantomData;
use std::str::FromStr;

use base64::Engine as _;
use base64::alphabet::{STANDARD as STANDARD_ALPHABET, URL_SAFE as URL_SAFE_ALPHABET};
use base64::display::Base64Display;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

const B64_STANDARD_DECODE: GeneralPurpose = GeneralPurpose::new(
    &STANDARD_ALPHABET,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);
const B64_URL_SAFE_DECODE: GeneralPurpose = GeneralPurpose::new(
    &URL_SAFE_ALPHABET,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

pub fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

pub trait ProtoEnum: Sized + Copy + TryFrom<i32> {
    const VARIANTS: &'static [&'static str];
    fn as_str_name(&self) -> &'static str;
    fn from_str_name(value: &str) -> Option<Self>;
    fn to_i32(self) -> i32;
}

pub struct Num<T>(pub T);

macro_rules! impl_int_num {
    ($($ty:ty),+) => {$(
        impl<'de> Deserialize<'de> for Num<$ty> {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct V;
                impl Visitor<'_> for V {
                    type Value = Num<$ty>;
                    fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result { fmt.write_str(stringify!($ty)) }
                    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> { <$ty>::try_from(v).map(Num).map_err(E::custom) }
                    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> { <$ty>::try_from(v).map(Num).map_err(E::custom) }
                    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> { v.parse::<$ty>().map(Num).map_err(E::custom) }
                }
                d.deserialize_any(V)
            }
        }
    )+};
}
impl_int_num!(i32, u32, i64, u64);

macro_rules! impl_float_num {
    ($($ty:ty),+) => {$(
        impl<'de> Deserialize<'de> for Num<$ty> {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct V;
                impl Visitor<'_> for V {
                    type Value = Num<$ty>;
                    fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result { fmt.write_str(stringify!($ty)) }
                    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> { Ok(Num(v as $ty)) }
                    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> { Ok(Num(v as $ty)) }
                    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> { Ok(Num(v as $ty)) }
                    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                        match v {
                            "NaN" => Ok(Num(<$ty>::NAN)),
                            "Infinity" => Ok(Num(<$ty>::INFINITY)),
                            "-Infinity" => Ok(Num(<$ty>::NEG_INFINITY)),
                            _ => <$ty>::from_str(v).map(Num).map_err(E::custom),
                        }
                    }
                }
                d.deserialize_any(V)
            }
        }
    )+};
}
impl_float_num!(f32, f64);

pub struct StrInt<T>(pub T);
impl<T: Display> Serialize for StrInt<T> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(&self.0)
    }
}

// The generated oneof and repeated-field serializers can use the same
// borrowed byte slice as plain fields. serde_json streams Base64Display
// directly into its writer, without staging a full base64 String.
pub struct B64Ref<'a>(pub &'a [u8]);
impl Serialize for B64Ref<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        ser_bytes(self.0, s)
    }
}

pub struct B64(pub Vec<u8>);
impl<'de> Deserialize<'de> for B64 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Decode;
        impl Visitor<'_> for Decode {
            type Value = B64;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a base64 string")
            }

            fn visit_str<E: de::Error>(self, s: &str) -> Result<B64, E> {
                B64_STANDARD_DECODE
                    .decode(s)
                    .or_else(|_| B64_URL_SAFE_DECODE.decode(s))
                    .map(B64)
                    .map_err(E::custom)
            }
        }
        d.deserialize_str(Decode)
    }
}

pub struct EnumVal<E>(pub i32, PhantomData<E>);
impl<E: ProtoEnum> EnumVal<E> {
    pub fn new(v: i32) -> Self {
        Self(v, PhantomData)
    }
}
impl<E: ProtoEnum> Serialize for EnumVal<E> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let e = E::try_from(self.0)
            .map_err(|_| serde::ser::Error::custom(format!("Invalid variant {}", self.0)))?;
        s.serialize_str(e.as_str_name())
    }
}
impl<'de, E: ProtoEnum> Deserialize<'de> for EnumVal<E> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<E>(PhantomData<E>);
        impl<E: ProtoEnum> Visitor<'_> for V<E> {
            type Value = EnumVal<E>;
            fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(fmt, "expected one of: {:?}", E::VARIANTS)
            }
            fn visit_str<Err: de::Error>(self, v: &str) -> Result<Self::Value, Err> {
                E::from_str_name(v)
                    .map(|e| EnumVal::new(e.to_i32()))
                    .ok_or_else(|| Err::unknown_variant(v, E::VARIANTS))
            }
            fn visit_i64<Err: de::Error>(self, v: i64) -> Result<Self::Value, Err> {
                let e = i32::try_from(v)
                    .ok()
                    .and_then(|x| E::try_from(x).ok())
                    .ok_or_else(|| Err::invalid_value(de::Unexpected::Signed(v), &self))?;
                Ok(EnumVal::new(e.to_i32()))
            }
            fn visit_u64<Err: de::Error>(self, v: u64) -> Result<Self::Value, Err> {
                let e = i32::try_from(v)
                    .ok()
                    .and_then(|x| E::try_from(x).ok())
                    .ok_or_else(|| Err::invalid_value(de::Unexpected::Unsigned(v), &self))?;
                Ok(EnumVal::new(e.to_i32()))
            }
        }
        d.deserialize_any(V(PhantomData))
    }
}

pub fn ser_str<T: Display, S: Serializer>(v: &T, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(v)
}
pub fn ser_opt_str<T: Display, S: Serializer>(v: &Option<T>, s: S) -> Result<S::Ok, S::Error> {
    match v {
        Some(v) => s.collect_str(v),
        None => s.serialize_none(),
    }
}
pub fn ser_vec_str<T: Display + Copy, S: Serializer>(v: &[T], s: S) -> Result<S::Ok, S::Error> {
    s.collect_seq(v.iter().copied().map(StrInt))
}
pub fn ser_map_str<K: Serialize, T: Display + Copy, S: Serializer>(
    v: &BTreeMap<K, T>,
    s: S,
) -> Result<S::Ok, S::Error> {
    s.collect_map(v.iter().map(|(k, val)| (k, StrInt(*val))))
}
pub fn ser_bytes<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(&Base64Display::new(v, &STANDARD))
}
pub fn ser_opt_bytes<S: Serializer>(v: &Option<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
    match v {
        Some(v) => ser_bytes(v, s),
        None => s.serialize_none(),
    }
}
pub fn ser_vec_bytes<S: Serializer>(v: &[Vec<u8>], s: S) -> Result<S::Ok, S::Error> {
    s.collect_seq(v.iter().map(|b| B64Ref(b)))
}

pub struct EnumField<E>(PhantomData<E>);
impl<E: ProtoEnum> EnumField<E> {
    pub fn ser<S: Serializer>(v: &i32, s: S) -> Result<S::Ok, S::Error> {
        EnumVal::<E>::new(*v).serialize(s)
    }
    pub fn ser_opt<S: Serializer>(v: &Option<i32>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(v) => EnumVal::<E>::new(*v).serialize(s),
            None => s.serialize_none(),
        }
    }
    pub fn ser_vec<S: Serializer>(v: &[i32], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(v.iter().copied().map(EnumVal::<E>::new))
    }
}

macro_rules! impl_enum {
    ($ty:path, [$($name:literal),* $(,)?]) => {
        impl $crate::protojson::ProtoEnum for $ty {
            const VARIANTS: &'static [&'static str] = &[$($name),*];
            fn as_str_name(&self) -> &'static str {
                <$ty>::as_str_name(self)
            }
            fn from_str_name(value: &str) -> Option<Self> {
                <$ty>::from_str_name(value)
            }
            fn to_i32(self) -> i32 {
                self as i32
            }
        }
        impl serde::Serialize for $ty {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str_name())
            }
        }
        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let raw = $crate::protojson::EnumVal::<$ty>::deserialize(d)?.0;
                <$ty>::try_from(raw).map_err(|_| serde::de::Error::custom("invalid enum"))
            }
        }
    };
}
pub(crate) use impl_enum;

macro_rules! __ser_field {
    ($val:expr, $key:literal, string, $map:ident) => {
        if !$val.is_empty() {
            $map.serialize_entry($key, $val)?;
        }
    };
    ($val:expr, $key:literal, bool, $map:ident) => {
        if *$val {
            $map.serialize_entry($key, $val)?;
        }
    };
    ($val:expr, $key:literal, u32, $map:ident) => {
        if *$val != 0 {
            $map.serialize_entry($key, $val)?;
        }
    };
    ($val:expr, $key:literal, i32, $map:ident) => {
        if *$val != 0 {
            $map.serialize_entry($key, $val)?;
        }
    };
    ($val:expr, $key:literal, u64, $map:ident) => {
        if *$val != 0 {
            $map.serialize_entry($key, &$crate::protojson::StrInt(*$val))?;
        }
    };
    ($val:expr, $key:literal, i64, $map:ident) => {
        if *$val != 0 {
            $map.serialize_entry($key, &$crate::protojson::StrInt(*$val))?;
        }
    };
    ($val:expr, $key:literal, bytes, $map:ident) => {
        if !$val.is_empty() {
            $map.serialize_entry($key, &$crate::protojson::B64Ref($val))?;
        }
    };
    ($val:expr, $key:literal, enum($ety:path), $map:ident) => {
        if *$val != 0 {
            $map.serialize_entry($key, &$crate::protojson::EnumVal::<$ety>::new(*$val))?;
        }
    };
    ($val:expr, $key:literal, opt_plain, $map:ident) => {
        if let Some(v) = $val.as_ref() {
            $map.serialize_entry($key, v)?;
        }
    };
    ($val:expr, $key:literal, opt_u64, $map:ident) => {
        if let Some(v) = $val.as_ref() {
            $map.serialize_entry($key, &$crate::protojson::StrInt(*v))?;
        }
    };
    ($val:expr, $key:literal, opt_i64, $map:ident) => {
        if let Some(v) = $val.as_ref() {
            $map.serialize_entry($key, &$crate::protojson::StrInt(*v))?;
        }
    };
    ($val:expr, $key:literal, opt_num, $map:ident) => {
        if let Some(v) = $val.as_ref() {
            $map.serialize_entry($key, v)?;
        }
    };
    ($val:expr, $key:literal, opt_bytes, $map:ident) => {
        if let Some(v) = $val.as_ref() {
            $map.serialize_entry($key, &$crate::protojson::B64Ref(v))?;
        }
    };
    ($val:expr, $key:literal, opt_enum($ety:path), $map:ident) => {
        if let Some(v) = $val.as_ref() {
            $map.serialize_entry($key, &$crate::protojson::EnumVal::<$ety>::new(*v))?;
        }
    };
}
pub(crate) use __ser_field;

macro_rules! __de_field {
    ($map:ident, plain) => {
        Some($map.next_value()?)
    };
    ($map:ident, string) => {
        Some($map.next_value::<String>()?)
    };
    ($map:ident, bool) => {
        Some($map.next_value::<bool>()?)
    };
    ($map:ident, num) => {
        Some($map.next_value::<$crate::protojson::Num<_>>()?.0)
    };
    ($map:ident, u32) => {
        Some($map.next_value::<$crate::protojson::Num<u32>>()?.0)
    };
    ($map:ident, i32) => {
        Some($map.next_value::<$crate::protojson::Num<i32>>()?.0)
    };
    ($map:ident, u64) => {
        Some($map.next_value::<$crate::protojson::Num<u64>>()?.0)
    };
    ($map:ident, i64) => {
        Some($map.next_value::<$crate::protojson::Num<i64>>()?.0)
    };
    ($map:ident, bytes) => {
        Some($map.next_value::<$crate::protojson::B64>()?.0)
    };
    ($map:ident, enum($ety:path)) => {
        Some($map.next_value::<$crate::protojson::EnumVal<$ety>>()?.0)
    };
    ($map:ident, vec_num) => {
        Some(
            $map.next_value::<Vec<$crate::protojson::Num<_>>>()?
                .into_iter()
                .map(|n| n.0)
                .collect(),
        )
    };
    ($map:ident, vec_bytes) => {
        Some(
            $map.next_value::<Vec<$crate::protojson::B64>>()?
                .into_iter()
                .map(|b| b.0)
                .collect(),
        )
    };
    ($map:ident, vec_enum($ety:path)) => {
        Some(
            $map.next_value::<Vec<$crate::protojson::EnumVal<$ety>>>()?
                .into_iter()
                .map(|e| e.0)
                .collect(),
        )
    };
    ($map:ident, map_num) => {
        Some(
            $map.next_value::<std::collections::BTreeMap<_, $crate::protojson::Num<_>>>()?
                .into_iter()
                .map(|(k, n)| (k, n.0))
                .collect(),
        )
    };
    ($map:ident, opt_plain) => {
        $map.next_value::<Option<_>>()?
    };
    ($map:ident, opt_u64) => {
        $map.next_value::<Option<$crate::protojson::Num<u64>>>()?
            .map(|n| n.0)
    };
    ($map:ident, opt_i64) => {
        $map.next_value::<Option<$crate::protojson::Num<i64>>>()?
            .map(|n| n.0)
    };
    ($map:ident, opt_num) => {
        $map.next_value::<Option<$crate::protojson::Num<_>>>()?
            .map(|n| n.0)
    };
    ($map:ident, opt_bytes) => {
        $map.next_value::<Option<$crate::protojson::B64>>()?
            .map(|b| b.0)
    };
    ($map:ident, opt_enum($ety:path)) => {
        $map.next_value::<Option<$crate::protojson::EnumVal<$ety>>>()?
            .map(|e| e.0)
    };
}
pub(crate) use __de_field;

macro_rules! __finish_field {
    ($var:ident, opt_plain) => {
        $var
    };
    ($var:ident, opt_u64) => {
        $var
    };
    ($var:ident, opt_i64) => {
        $var
    };
    ($var:ident, opt_num) => {
        $var
    };
    ($var:ident, opt_bytes) => {
        $var
    };
    ($var:ident, opt_enum) => {
        $var
    };
    ($var:ident, $other:ident) => {
        $var.unwrap_or_default()
    };
}
pub(crate) use __finish_field;

macro_rules! __ser_variant {
    ($val:ident, $key:literal, plain, $map:ident) => {
        $map.serialize_entry($key, $val)?;
    };
    ($val:ident, $key:literal, i32, $map:ident) => {
        $map.serialize_entry($key, $val)?;
    };
    ($val:ident, $key:literal, u32, $map:ident) => {
        $map.serialize_entry($key, $val)?;
    };
    ($val:ident, $key:literal, u64, $map:ident) => {
        $map.serialize_entry($key, &$crate::protojson::StrInt(*$val))?;
    };
    ($val:ident, $key:literal, i64, $map:ident) => {
        $map.serialize_entry($key, &$crate::protojson::StrInt(*$val))?;
    };
    ($val:ident, $key:literal, bytes, $map:ident) => {
        $map.serialize_entry($key, &$crate::protojson::B64Ref($val))?;
    };
    ($val:ident, $key:literal, enum($ety:path), $map:ident) => {
        $map.serialize_entry($key, &$crate::protojson::EnumVal::<$ety>::new(*$val))?;
    };
}
pub(crate) use __ser_variant;

macro_rules! __de_variant {
    ($map:ident, plain) => {
        $map.next_value::<Option<_>>()?
    };
    ($map:ident, i32) => {
        $map.next_value::<Option<$crate::protojson::Num<i32>>>()?
            .map(|n| n.0)
    };
    ($map:ident, u32) => {
        $map.next_value::<Option<$crate::protojson::Num<u32>>>()?
            .map(|n| n.0)
    };
    ($map:ident, u64) => {
        $map.next_value::<Option<$crate::protojson::Num<u64>>>()?
            .map(|n| n.0)
    };
    ($map:ident, i64) => {
        $map.next_value::<Option<$crate::protojson::Num<i64>>>()?
            .map(|n| n.0)
    };
    ($map:ident, bytes) => {
        $map.next_value::<Option<$crate::protojson::B64>>()?
            .map(|b| b.0)
    };
    ($map:ident, enum($ety:path)) => {
        $map.next_value::<Option<$crate::protojson::EnumVal<$ety>>>()?
            .map(|e| e.0)
    };
}
pub(crate) use __de_variant;

macro_rules! __handle_unknown {
    (true, $other:ident, $map:ident, $fields:expr) => {
        return Err(serde::de::Error::unknown_field($other, $fields));
    };
    (false, $_other:ident, $map:ident, $_fields:expr) => {
        let _ = $map.next_value::<serde::de::IgnoredAny>()?;
    };
}
pub(crate) use __handle_unknown;

macro_rules! impl_de_msg {
    (
        deny_unknown: $deny:tt,
        $($msg:ident)::+,
        fields: [ $( ($field:ident, $jname:literal $(| $pname:literal)?, $fkind:ident $( ( $fenum:path ) )? ) ),* $(,)? ]
    ) => {
        impl<'de> serde::Deserialize<'de> for $($msg)::+ {
            #[allow(deprecated)]
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                const __FIELDS: &[&str] = &[ $( $( $pname, )? $jname, )* ];
                struct __Visitor;
                impl<'de> serde::de::Visitor<'de> for __Visitor {
                    type Value = $($msg)::+;
                    fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        fmt.write_str(concat!("struct ", stringify!($($msg)::+)))
                    }
                    #[allow(unused_mut, unused_variables, unreachable_patterns)]
                    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut __map: A) -> Result<Self::Value, A::Error> {
                        $( let mut $field = None; )*
                        while let Some(__key) = __map.next_key::<std::borrow::Cow<'de, str>>()? {
                            match __key.as_ref() {
                                $( $jname $(| $pname)? => {
                                    if $field.is_some() { return Err(serde::de::Error::duplicate_field($jname)); }
                                    $field = $crate::protojson::__de_field!(__map, $fkind $( ( $fenum ) )?);
                                } )*
                                _other => { $crate::protojson::__handle_unknown!($deny, _other, __map, __FIELDS); }
                            }
                        }
                        Ok($($msg)::+ { $( $field: $crate::protojson::__finish_field!($field, $fkind), )* })
                    }
                }
                deserializer.deserialize_map(__Visitor)
            }
        }
    };
}
pub(crate) use impl_de_msg;

macro_rules! impl_oneof_msg {
    (
        deny_unknown: $deny:tt,
        $($msg:ident)::+,
        fields: [ $( ($field:ident, $jname:literal $(| $pname:literal)?, $fkind:ident $( ( $fenum:path ) )? ) ),* $(,)? ],
        oneof: $oneof_field:ident => $oneof_ty:path {
            $( ($vjname:literal $(| $vpname:literal)?) => $var:ident ( $vkind:ident $( ( $venum:path ) )? ) ),* $(,)?
        }
    ) => {
        impl serde::Serialize for $($msg)::+ {
            #[allow(deprecated)]
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::SerializeMap as _;
                use $oneof_ty as __Oneof;
                let mut __map = serializer.serialize_map(None)?;
                $( $crate::protojson::__ser_field!(&self.$field, $jname, $fkind $( ( $fenum ) )?, __map); )*
                if let Some(ref oneof) = self.$oneof_field {
                    match oneof {
                        $( __Oneof::$var(v) => { $crate::protojson::__ser_variant!(v, $vjname, $vkind $( ( $venum ) )?, __map); } )*
                    }
                }
                __map.end()
            }
        }
        impl<'de> serde::Deserialize<'de> for $($msg)::+ {
            #[allow(deprecated)]
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                const __FIELDS: &[&str] = &[ $( $( $pname, )? $jname, )* $( $( $vpname, )? $vjname, )* ];
                struct __Visitor;
                impl<'de> serde::de::Visitor<'de> for __Visitor {
                    type Value = $($msg)::+;
                    fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        fmt.write_str(concat!("struct ", stringify!($($msg)::+)))
                    }
                    #[allow(unused_mut, unused_variables, unreachable_patterns)]
                    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut __map: A) -> Result<Self::Value, A::Error> {
                        use $oneof_ty as __Oneof;
                        $( let mut $field = None; )*
                        let mut $oneof_field: Option<__Oneof> = None;
                        while let Some(__key) = __map.next_key::<std::borrow::Cow<'de, str>>()? {
                            match __key.as_ref() {
                                $( $jname $(| $pname)? => {
                                    if $field.is_some() { return Err(serde::de::Error::duplicate_field($jname)); }
                                    $field = $crate::protojson::__de_field!(__map, $fkind $( ( $fenum ) )?);
                                } )*
                                $( $vjname $(| $vpname)? => {
                                    if $oneof_field.is_some() { return Err(serde::de::Error::duplicate_field($vjname)); }
                                    $oneof_field = $crate::protojson::__de_variant!(__map, $vkind $( ( $venum ) )?).map(__Oneof::$var);
                                } )*
                                _other => { $crate::protojson::__handle_unknown!($deny, _other, __map, __FIELDS); }
                            }
                        }
                        Ok($($msg)::+ { $( $field: $crate::protojson::__finish_field!($field, $fkind), )* $oneof_field })
                    }
                }
                deserializer.deserialize_map(__Visitor)
            }
        }
    };
}
pub(crate) use impl_oneof_msg;
