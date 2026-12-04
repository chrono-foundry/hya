//! The `google.protobuf` well-known types of the `hya.v2` contract, with
//! the protobuf JSON mapping: a [`Timestamp`] is an RFC 3339 string, and a
//! [`Struct`], [`Value`], or [`ListValue`] is plain JSON.

use std::collections::HashMap;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A point in time, as seconds and nanoseconds since the Unix epoch.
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
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let nanos = u32::try_from(self.nanos).map_err(|_| {
            serde::ser::Error::custom("out of range integral type conversion attempted")
        })?;
        let time = DateTime::<Utc>::from_timestamp(self.seconds, nanos)
            .ok_or_else(|| serde::ser::Error::custom("invalid or out-of-range datetime"))?;
        serializer.serialize_str(&time.to_rfc3339())
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(TimestampVisitor)
    }
}

struct TimestampVisitor;

impl Visitor<'_> for TimestampVisitor {
    type Value = Timestamp;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a date string")
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<Timestamp, E> {
        let time = DateTime::parse_from_rfc3339(text).map_err(E::custom)?;
        Ok(Timestamp {
            seconds: time.timestamp(),
            nanos: time.timestamp_subsec_nanos() as i32,
        })
    }
}

impl Serialize for Struct {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.fields.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Struct {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match deserializer.deserialize_map(KindVisitor("google.protobuf.Struct"))? {
            value::Kind::StructValue(value) => Ok(value),
            _ => Err(de::Error::custom("expected google.protobuf.Struct")),
        }
    }
}

impl Serialize for ListValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.values.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ListValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match deserializer.deserialize_seq(KindVisitor("google.protobuf.ListValue"))? {
            value::Kind::ListValue(value) => Ok(value),
            _ => Err(de::Error::custom("expected google.protobuf.ListValue")),
        }
    }
}

// A missing kind is JSON `null` too: `Option<Kind>` reads `null` as `None`.
impl Serialize for Value {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.kind.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Value {
            kind: Option::deserialize(deserializer)?,
        })
    }
}

impl Serialize for value::Kind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::NullValue(_) => serializer.serialize_unit(),
            Self::StringValue(text) => serializer.serialize_str(text),
            Self::BoolValue(value) => serializer.serialize_bool(*value),
            Self::StructValue(value) => value.serialize(serializer),
            Self::ListValue(value) => value.serialize(serializer),
            // JSON has no NaN or infinity.
            Self::NumberValue(number) if number.is_nan() => Err(serde::ser::Error::custom(
                "Cannot serialize NaN as google.protobuf.Value.number_value",
            )),
            Self::NumberValue(number) if number.is_infinite() => Err(serde::ser::Error::custom(
                "Cannot serialize infinity as google.protobuf.Value.number_value",
            )),
            Self::NumberValue(number) => serializer.serialize_f64(*number),
        }
    }
}

impl<'de> Deserialize<'de> for value::Kind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(KindVisitor("google.protobuf.Value"))
    }
}

/// Integers of a smaller magnitude are exact JSON numbers (`2^53`).
const EXACT_INTEGER: u64 = 1 << f64::MANTISSA_DIGITS;

/// Reads any JSON value; the name is what the caller expected.
struct KindVisitor(&'static str);

impl<'de> Visitor<'de> for KindVisitor {
    type Value = value::Kind;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<value::Kind, E> {
        Ok(value::Kind::BoolValue(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<value::Kind, E> {
        if value.unsigned_abs() < EXACT_INTEGER {
            return Ok(value::Kind::NumberValue(value as f64));
        }
        Err(E::custom("out of range integral type conversion attempted"))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<value::Kind, E> {
        if value < EXACT_INTEGER {
            return Ok(value::Kind::NumberValue(value as f64));
        }
        Err(E::custom("out of range integral type conversion attempted"))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<value::Kind, E> {
        Ok(value::Kind::NumberValue(value))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<value::Kind, E> {
        Ok(value::Kind::StringValue(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<value::Kind, E> {
        Ok(value::Kind::StringValue(value))
    }

    fn visit_unit<E: de::Error>(self) -> Result<value::Kind, E> {
        Ok(value::Kind::NullValue(0))
    }

    fn visit_none<E: de::Error>(self) -> Result<value::Kind, E> {
        self.visit_unit()
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<value::Kind, D::Error> {
        value::Kind::deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<value::Kind, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = seq.next_element()? {
            values.push(value);
        }
        Ok(value::Kind::ListValue(ListValue { values }))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<value::Kind, A::Error> {
        let mut fields = HashMap::new();
        while let Some((key, value)) = map.next_entry()? {
            fields.insert(key, value);
        }
        Ok(value::Kind::StructValue(Struct { fields }))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn timestamp_json_is_rfc3339_utc() {
        let text = |seconds, nanos| serde_json::to_string(&Timestamp { seconds, nanos });
        assert_eq!(text(0, 0).unwrap(), r#""1970-01-01T00:00:00+00:00""#);
        assert_eq!(
            text(1_700_000_000, 123_000_000).unwrap(),
            r#""2023-11-14T22:13:20.123+00:00""#
        );
        assert!(text(5, -1).is_err());
        let parsed: Timestamp = serde_json::from_str(r#""2023-11-14T22:13:20.5+05:30""#).unwrap();
        assert_eq!(
            parsed,
            Timestamp {
                seconds: 1_700_000_000 - 19_800,
                nanos: 500_000_000
            }
        );
    }

    #[test]
    fn value_json_matches_the_protobuf_mapping() {
        let value: Value = serde_json::from_str(r#"[1,null,{"a":[true,"x"]}]"#).unwrap();
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"[1.0,null,{"a":[true,"x"]}]"#
        );
        // `null` reads as a missing kind, and both kinds of null write `null`.
        let null: Value = serde_json::from_str("null").unwrap();
        assert_eq!(null, Value { kind: None });
        let explicit = Value {
            kind: Some(value::Kind::NullValue(0)),
        };
        assert_eq!(serde_json::to_string(&explicit).unwrap(), "null");
        assert!(serde_json::from_str::<Value>("9007199254740991").is_ok());
        assert!(serde_json::from_str::<Value>("9007199254740992").is_err());
        let nan = Value {
            kind: Some(value::Kind::NumberValue(f64::NAN)),
        };
        assert!(serde_json::to_string(&nan).is_err());
        assert!(serde_json::from_str::<Struct>("[]").is_err());
    }
}
