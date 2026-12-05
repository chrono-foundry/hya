//! `google.protobuf` well-known types with ProtoJSON serialization.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};
use std::collections::HashMap;

macro_rules! proto_defs {
    ($($doc:literal $(#[$m:meta])* pub struct $n:ident { $($fd:literal $f:ident : $t:ty => [$($p:tt)+]),+ })*) => {$(
        #[doc = $doc] $(#[$m])* #[derive(Clone, PartialEq, prost::Message)]
        pub struct $n { $(#[doc = $fd] #[prost($($p)+)] pub $f: $t),+ }
    )*};
}
proto_defs! {
    "A point in time as seconds and nanoseconds since the Unix epoch." #[derive(Copy, Eq, Hash)] pub struct Timestamp { "Whole seconds since the Unix epoch." seconds: i64 => [int64, tag = "1"], "Nanoseconds within the second." nanos: i32 => [int32, tag = "2"] }
    "A JSON object." #[derive(Serialize, Deserialize)] #[serde(transparent)] pub struct Struct { "The object's members." fields: HashMap<String, Value> => [map = "string, message", tag = "1"] }
    "A JSON value." #[derive(Serialize, Deserialize)] #[serde(transparent)] pub struct Value { "The kind of value; `None` reads and writes as JSON `null`." kind: Option<value::Kind> => [oneof = "value::Kind", tags = "1, 2, 3, 4, 5, 6"] }
    "A JSON array." #[derive(Serialize, Deserialize)] #[serde(transparent)] pub struct ListValue { "The array's elements." values: Vec<Value> => [message, repeated, tag = "1"] }
}

/// The kinds of [`Value`].
pub mod value {
    macro_rules! kind_enum { ($($d:literal $v:ident($t:ty) => [$($p:tt)+])*) => {
        /// One JSON value.
        #[derive(Clone, PartialEq, prost::Oneof)]
        pub enum Kind { $(#[doc = $d] #[prost($($p)+)] $v($t),)* }
    }; }
    kind_enum! {
        "`null`." NullValue(i32) => [enumeration = "super::NullValue", tag = "1"] "A number." NumberValue(f64) => [double, tag = "2"]
        "A string." StringValue(String) => [string, tag = "3"] "A boolean." BoolValue(bool) => [bool, tag = "4"]
        "An object." StructValue(super::Struct) => [message, tag = "5"] "An array." ListValue(super::ListValue) => [message, tag = "6"]
    }
}
/// The JSON `null` of [`value::Kind::NullValue`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum NullValue {
    /// `null`.
    NullValue = 0,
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

impl Serialize for value::Kind {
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

impl<'de> Deserialize<'de> for value::Kind {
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
            Raw::Int(_) | Raw::Uint(_) => return Err(de::Error::custom("out of range integral")),
            Raw::List(values) => Self::ListValue(ListValue { values }),
            Raw::Map(fields) => Self::StructValue(Struct { fields }),
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn timestamp_and_value_protojson_mapping() {
        let text = |seconds, nanos| serde_json::to_string(&Timestamp { seconds, nanos });
        assert_eq!(text(0, 0).unwrap(), r#""1970-01-01T00:00:00+00:00""#);
        assert_eq!(
            text(1_700_000_000, 123_000_000).unwrap(),
            r#""2023-11-14T22:13:20.123+00:00""#
        );
        assert!(text(5, -1).is_err());
        assert_eq!(
            serde_json::from_str::<Timestamp>(r#""2023-11-14T22:13:20.5+05:30""#).unwrap(),
            Timestamp {
                seconds: 1_700_000_000 - 19_800,
                nanos: 500_000_000,
            }
        );
        let value: Value = serde_json::from_str(r#"[1,null,{"a":[true,"x"]}]"#).unwrap();
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"[1.0,null,{"a":[true,"x"]}]"#
        );
        assert_eq!(
            serde_json::from_str::<Value>("null").unwrap(),
            Value { kind: None }
        );
        assert_eq!(
            serde_json::to_string(&Value {
                kind: Some(value::Kind::NullValue(0)),
            })
            .unwrap(),
            "null"
        );
        assert!(serde_json::from_str::<Value>("9007199254740991").is_ok());
        assert!(serde_json::from_str::<Value>("9007199254740992").is_err());
        assert!(
            serde_json::to_string(&Value {
                kind: Some(value::Kind::NumberValue(f64::NAN)),
            })
            .is_err()
        );
        assert!(serde_json::from_str::<Struct>("[]").is_err());
    }
}
