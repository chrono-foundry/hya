//! `google.protobuf` well-known types with ProtoJSON serialization.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A point in time as seconds and nanoseconds since the Unix epoch.
#[derive(Clone, Copy, PartialEq, Eq, Hash, prost::Message)]
pub struct Timestamp {
    /// Whole seconds since the Unix epoch.
    #[prost(int64, tag = "1")]
    pub seconds: i64,
    /// Nanoseconds within the second.
    #[prost(int32, tag = "2")]
    pub nanos: i32,
}

/// A JSON object.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Struct {
    /// The object's members.
    #[prost(map = "string, message", tag = "1")]
    pub fields: HashMap<String, Value>,
}

/// A JSON value.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Value {
    /// The kind of value; `None` reads and writes as JSON `null`.
    #[prost(oneof = "value::Kind", tags = "1, 2, 3, 4, 5, 6")]
    pub kind: Option<value::Kind>,
}

/// The kinds of [`Value`].
pub mod value {
    /// One JSON value.
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Kind {
        /// `null`.
        #[prost(enumeration = "super::NullValue", tag = "1")]
        NullValue(i32),
        /// A number.
        #[prost(double, tag = "2")]
        NumberValue(f64),
        /// A string.
        #[prost(string, tag = "3")]
        StringValue(String),
        /// A boolean.
        #[prost(bool, tag = "4")]
        BoolValue(bool),
        /// An object.
        #[prost(message, tag = "5")]
        StructValue(super::Struct),
        /// An array.
        #[prost(message, tag = "6")]
        ListValue(super::ListValue),
    }
}

/// A JSON array.
#[derive(Clone, PartialEq, prost::Message)]
pub struct ListValue {
    /// The array's elements.
    #[prost(message, repeated, tag = "1")]
    pub values: Vec<Value>,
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
        let nanos = u32::try_from(self.nanos)
            .map_err(|_| serde::ser::Error::custom("out of range nanos"))?;
        let dt = DateTime::<Utc>::from_timestamp(self.seconds, nanos)
            .ok_or_else(|| serde::ser::Error::custom("invalid datetime"))?;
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

macro_rules! delegate_serde {
    ($ty:ident . $field:ident : $inner:ty) => {
        impl Serialize for $ty {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                self.$field.serialize(s)
            }
        }
        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                Ok(Self {
                    $field: <$inner>::deserialize(d)?,
                })
            }
        }
    };
}
delegate_serde!(Struct.fields: HashMap<String, Value>);
delegate_serde!(ListValue.values: Vec<Value>);
delegate_serde!(Value.kind: Option<value::Kind>);

impl Serialize for value::Kind {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::NullValue(_) => s.serialize_unit(),
            Self::StringValue(t) => s.serialize_str(t),
            Self::BoolValue(b) => s.serialize_bool(*b),
            Self::StructValue(v) => v.serialize(s),
            Self::ListValue(v) => v.serialize(s),
            Self::NumberValue(n) if !n.is_finite() => Err(serde::ser::Error::custom(
                "non-finite google.protobuf.Value",
            )),
            Self::NumberValue(n) => s.serialize_f64(*n),
        }
    }
}

const EXACT_INT: u64 = 1 << f64::MANTISSA_DIGITS;

#[derive(Deserialize)]
#[serde(untagged)]
enum JsonVal {
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    Str(String),
    List(Vec<Value>),
    Map(HashMap<String, Value>),
    Null,
}

impl<'de> Deserialize<'de> for value::Kind {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match JsonVal::deserialize(d)? {
            JsonVal::Null => Self::NullValue(0),
            JsonVal::Bool(b) => Self::BoolValue(b),
            JsonVal::Int(n) if n.unsigned_abs() < EXACT_INT => Self::NumberValue(n as f64),
            JsonVal::Uint(n) if n < EXACT_INT => Self::NumberValue(n as f64),
            JsonVal::Int(_) | JsonVal::Uint(_) => {
                return Err(de::Error::custom("out of range integral conversion"));
            }
            JsonVal::Float(n) => Self::NumberValue(n),
            JsonVal::Str(s) => Self::StringValue(s),
            JsonVal::List(values) => Self::ListValue(ListValue { values }),
            JsonVal::Map(fields) => Self::StructValue(Struct { fields }),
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
