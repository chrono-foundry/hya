//! Canonical ProtoJSON serde helpers shared by generated protobuf types.

#![allow(dead_code, clippy::all)]

use std::collections::BTreeMap;
use std::fmt::{self, Display};
use std::marker::PhantomData;
use std::str::FromStr;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

pub trait ProtoEnum: Sized + Copy + TryFrom<i32> {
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
                    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                        if v.is_finite() && v.fract() == 0.0 { format!("{v:.0}").parse::<$ty>().map(Num).map_err(E::custom) }
                        else { Err(E::custom(format!("invalid integer: {v}"))) }
                    }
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

pub struct FloatSer<T>(pub T);
macro_rules! impl_float_ser {
    ($($ty:ty => $m:ident),+) => {$(
        impl Serialize for FloatSer<$ty> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                if self.0.is_nan() { s.serialize_str("NaN") }
                else if self.0.is_infinite() { s.serialize_str(if self.0.is_sign_negative() { "-Infinity" } else { "Infinity" }) }
                else { s.$m(self.0) }
            }
        }
    )+};
}
impl_float_ser!(f32 => serialize_f32, f64 => serialize_f64);

pub struct B64(pub Vec<u8>);
impl Serialize for B64 {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(&self.0))
    }
}
impl<'de> Deserialize<'de> for B64 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        STANDARD
            .decode(&s)
            .or_else(|_| STANDARD_NO_PAD.decode(&s))
            .or_else(|_| URL_SAFE.decode(&s))
            .or_else(|_| URL_SAFE_NO_PAD.decode(&s))
            .map(B64)
            .map_err(de::Error::custom)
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
                fmt.write_str("proto enum")
            }
            fn visit_str<Err: de::Error>(self, v: &str) -> Result<Self::Value, Err> {
                E::from_str_name(v)
                    .map(|e| EnumVal::new(e.to_i32()))
                    .ok_or_else(|| Err::custom(format!("unknown enum variant: {v}")))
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

pub fn de_default<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(
    d: D,
) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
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
pub fn ser_float<T: Copy, S: Serializer>(v: &T, s: S) -> Result<S::Ok, S::Error>
where
    FloatSer<T>: Serialize,
{
    FloatSer(*v).serialize(s)
}
pub fn ser_opt_float<T: Copy, S: Serializer>(v: &Option<T>, s: S) -> Result<S::Ok, S::Error>
where
    FloatSer<T>: Serialize,
{
    match v {
        Some(v) => FloatSer(*v).serialize(s),
        None => s.serialize_none(),
    }
}
pub fn de_num<'de, D: Deserializer<'de>, T: Default>(d: D) -> Result<T, D::Error>
where
    Num<T>: Deserialize<'de>,
{
    Ok(Option::<Num<T>>::deserialize(d)?.map_or_else(T::default, |n| n.0))
}
pub fn de_opt_num<'de, D: Deserializer<'de>, T>(d: D) -> Result<Option<T>, D::Error>
where
    Num<T>: Deserialize<'de>,
{
    Ok(Option::<Num<T>>::deserialize(d)?.map(|n| n.0))
}
pub fn de_vec_num<'de, D: Deserializer<'de>, T>(d: D) -> Result<Vec<T>, D::Error>
where
    Num<T>: Deserialize<'de>,
{
    Ok(Option::<Vec<Num<T>>>::deserialize(d)?
        .unwrap_or_default()
        .into_iter()
        .map(|n| n.0)
        .collect())
}
pub fn de_map_num<'de, D: Deserializer<'de>, K: Ord + Deserialize<'de>, T>(
    d: D,
) -> Result<BTreeMap<K, T>, D::Error>
where
    Num<T>: Deserialize<'de>,
{
    Ok(Option::<BTreeMap<K, Num<T>>>::deserialize(d)?
        .unwrap_or_default()
        .into_iter()
        .map(|(k, n)| (k, n.0))
        .collect())
}
pub fn ser_bytes<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&STANDARD.encode(v))
}
pub fn ser_opt_bytes<S: Serializer>(v: &Option<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
    match v {
        Some(v) => s.serialize_str(&STANDARD.encode(v)),
        None => s.serialize_none(),
    }
}
pub fn ser_vec_bytes<S: Serializer>(v: &[Vec<u8>], s: S) -> Result<S::Ok, S::Error> {
    s.collect_seq(v.iter().map(|b| STANDARD.encode(b)))
}
pub fn de_bytes<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    Ok(match Option::<B64>::deserialize(d)? {
        Some(b) => b.0,
        None => Vec::new(),
    })
}
pub fn de_opt_bytes<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<u8>>, D::Error> {
    Ok(Option::<B64>::deserialize(d)?.map(|b| b.0))
}
pub fn de_vec_bytes<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Vec<u8>>, D::Error> {
    Ok(Option::<Vec<B64>>::deserialize(d)?
        .unwrap_or_default()
        .into_iter()
        .map(|b| b.0)
        .collect())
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
    pub fn de<'de, D: Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
        Ok(Option::<EnumVal<E>>::deserialize(d)?.map_or(0, |e| e.0))
    }
    pub fn de_opt<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i32>, D::Error> {
        Ok(Option::<EnumVal<E>>::deserialize(d)?.map(|e| e.0))
    }
    pub fn de_vec<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<i32>, D::Error> {
        Ok(Option::<Vec<EnumVal<E>>>::deserialize(d)?
            .unwrap_or_default()
            .into_iter()
            .map(|e| e.0)
            .collect())
    }
}

macro_rules! impl_enum {
    ($ty:path) => {
        impl $crate::protojson::ProtoEnum for $ty {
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
            $map.serialize_entry($key, &$crate::protojson::B64($val.clone()))?;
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
            $map.serialize_entry($key, &$crate::protojson::B64(v.clone()))?;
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
    ($map:ident, string) => {
        $map.next_value::<Option<String>>()?
    };
    ($map:ident, bool) => {
        $map.next_value::<Option<bool>>()?
    };
    ($map:ident, u32) => {
        $map.next_value::<Option<$crate::protojson::Num<u32>>>()?
            .map(|n| n.0)
    };
    ($map:ident, i32) => {
        $map.next_value::<Option<$crate::protojson::Num<i32>>>()?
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
        $map.serialize_entry($key, &$crate::protojson::B64($val.clone()))?;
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
    (true, $other:ident, $map:ident) => {
        return Err(serde::de::Error::unknown_field($other, &[]));
    };
    (false, $_other:ident, $map:ident) => {
        let _ = $map.next_value::<serde::de::IgnoredAny>()?;
    };
}
pub(crate) use __handle_unknown;

macro_rules! impl_oneof_msg {
    (
        deny_unknown: $deny:tt,
        $($msg:ident)::+,
        fields: [ $( ($field:ident, $jname:literal, $pname:literal, $fkind:ident $( ( $fenum:path ) )? ) ),* $(,)? ],
        oneof: $oneof_field:ident => $oneof_ty:path {
            $( ($vjname:literal, $vpname:literal) => $var:ident ( $vkind:ident $( ( $venum:path ) )? ) ),* $(,)?
        }
    ) => {
        impl serde::Serialize for $($msg)::+ {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::SerializeMap as _;
                use $oneof_ty as __Oneof;
                let mut map = serializer.serialize_map(None)?;
                $( $crate::protojson::__ser_field!(&self.$field, $jname, $fkind $( ( $fenum ) )?, map); )*
                if let Some(ref oneof) = self.$oneof_field {
                    match oneof {
                        $( __Oneof::$var(v) => { $crate::protojson::__ser_variant!(v, $vjname, $vkind $( ( $venum ) )?, map); } )*
                    }
                }
                map.end()
            }
        }
        impl<'de> serde::Deserialize<'de> for $($msg)::+ {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct V;
                impl<'de> serde::de::Visitor<'de> for V {
                    type Value = $($msg)::+;
                    fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        fmt.write_str(concat!("struct ", stringify!($($msg)::+)))
                    }
                    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                        use $oneof_ty as __Oneof;
                        $( let mut $field = None; )*
                        let mut $oneof_field: Option<__Oneof> = None;
                        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                            #[allow(unreachable_patterns)]
                            match key.as_ref() {
                                $( $jname | $pname => {
                                    if $field.is_some() { return Err(serde::de::Error::duplicate_field($jname)); }
                                    $field = $crate::protojson::__de_field!(map, $fkind $( ( $fenum ) )?);
                                } )*
                                $( $vjname | $vpname => {
                                    if let Some(v) = $crate::protojson::__de_variant!(map, $vkind $( ( $venum ) )?) {
                                        if $oneof_field.is_some() { return Err(serde::de::Error::duplicate_field($vjname)); }
                                        $oneof_field = Some(__Oneof::$var(v));
                                    }
                                } )*
                                _other => { $crate::protojson::__handle_unknown!($deny, _other, map); }
                            }
                        }
                        Ok($($msg)::+ { $( $field: $crate::protojson::__finish_field!($field, $fkind), )* $oneof_field })
                    }
                }
                deserializer.deserialize_map(V)
            }
        }
    };
}
pub(crate) use impl_oneof_msg;
