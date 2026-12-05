//! Native ABI v3 wire types and C layouts, the domain model, and the codec
//! between them, shared by the host and the bundle SDK.

#![deny(missing_docs)]

extern crate self as hya_native_v3_wire;
#[cfg(feature = "bundle-runtime")]
use bundle_runtime::AttachmentData as Attachment;

macro_rules! pub_struct {
    ($($(#[$meta:meta])* $name:ident { $($(#[$fmeta:meta])* $field:ident : $ty:ty),* $(,)? };)*) => {$(
        #[doc = concat!("Type `", stringify!($name), "`.")]
        $(#[$meta])*
        pub struct $name { $(#[doc = concat!("Field `", stringify!($field), "`.")] $(#[$fmeta])* pub $field: $ty,)* }
    )*};
}

macro_rules! str_enum {
    ($($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $var:ident => $str:literal),* $(,)? };)*) => {$(
        #[doc = concat!("Enum `", stringify!($name), "`.")]
        $(#[$meta])*
        pub enum $name { $(#[doc = concat!("Variant `", stringify!($var), "`.")] $(#[$vmeta])* $var,)* }
        impl $name {
            /// Canonical wire spelling.
            #[must_use]
            pub const fn as_str(self) -> &'static str { match self { $(Self::$var => $str,)* } }
        }
    )*};
}

macro_rules! pub_enum {
    ($($(#[$meta:meta])* $name:ident { $($body:tt)* };)*) => {$(
        pub_enum!(@acc [$(#[$meta])*] $name [] $($body)*);
    )*};
    (@acc [$(#[$meta:meta])*] $name:ident [$($out:tt)*]) => {
        #[doc = concat!("Enum `", stringify!($name), "`.")]
        $(#[$meta])*
        pub enum $name { $($out)* }
    };
    (@acc [$(#[$meta:meta])*] $name:ident [$($out:tt)*] $(#[$vm:meta])* $v:ident { $($(#[$fm:meta])* $f:ident : $t:ty),* $(,)? } $(, $($rest:tt)*)?) => {
        pub_enum!(@acc [$(#[$meta])*] $name [$($out)* #[doc = concat!("Variant `", stringify!($v), "`.")] $(#[$vm])* $v { $(#[doc = concat!("Field `", stringify!($f), "`.")] $(#[$fm])* $f: $t,)* },] $($($rest)*)?);
    };
    (@acc [$(#[$meta:meta])*] $name:ident [$($out:tt)*] $(#[$vm:meta])* $v:ident ( $($(#[$fm:meta])* $t:ty),* $(,)? ) $(, $($rest:tt)*)?) => {
        pub_enum!(@acc [$(#[$meta])*] $name [$($out)* #[doc = concat!("Variant `", stringify!($v), "`.")] $(#[$vm])* $v ( $($(#[$fm])* $t,)* ),] $($($rest)*)?);
    };
    (@acc [$(#[$meta:meta])*] $name:ident [$($out:tt)*] $(#[$vm:meta])* $v:ident $(, $($rest:tt)*)?) => {
        pub_enum!(@acc [$(#[$meta])*] $name [$($out)* #[doc = concat!("Variant `", stringify!($v), "`.")] $(#[$vm])* $v,] $($($rest)*)?);
    };
}

/// Rust shim for bundle-owned workers and C entry points.
#[cfg(feature = "bundle-runtime")]
pub mod bundle_runtime;
/// Typed conversions between domain values and v3 messages for bundles.
#[cfg(feature = "bundle-runtime")]
#[path = "codec.rs"]
pub mod conversion;
pub mod domain;
pub mod ffi;
pub mod handles;
pub mod lifecycle;
pub mod panic;
pub(crate) mod protojson;
pub mod rpc;

/// Assignments from the protobuf service and method options.
pub mod dispatch {
    include!("gen/dispatch.rs");
}

/// The compiled protobuf contract with canonical protojson serde implementations.
#[allow(missing_docs, clippy::all)]
pub mod wire {
    include!("gen/hya.native.v3.rs");
    include!("gen/hya.native.v3.serde.rs");
    pub mod handshake {
        include!("gen/hya.native.v3.handshake.rs");
        include!("gen/hya.native.v3.handshake.serde.rs");
    }
    pub mod host {
        include!("gen/hya.native.v3.host.rs");
        include!("gen/hya.native.v3.host.serde.rs");
    }
    pub mod bundle {
        include!("gen/hya.native.v3.bundle.rs");
        include!("gen/hya.native.v3.bundle.serde.rs");
    }
    pub mod stream {
        include!("gen/hya.native.v3.stream.rs");
        include!("gen/hya.native.v3.stream.serde.rs");
    }
    pub mod provider {
        include!("gen/hya.native.v3.provider.rs");
        include!("gen/hya.native.v3.provider.serde.rs");
    }
}

/// Compiled file descriptors including the dispatch options.
pub const DESCRIPTOR_SET: &[u8] = include_bytes!("gen/descriptor.bin");

#[cfg(test)]
mod protojson_compat_tests {
    #![allow(clippy::unwrap_used)]
    use super::wire;

    #[test]
    fn model_cost_preserves_pbjson_float_serialization_and_decoding() {
        let cost = wire::provider::ModelCost {
            input: f64::INFINITY,
            output: f64::NAN,
            cache_read: Some(f64::INFINITY),
            cache_write: Some(2.5),
        };
        let encoded = serde_json::to_value(cost).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({
                "input": null,
                "output": null,
                "cacheRead": null,
                "cacheWrite": 2.5,
            })
        );

        let parsed: wire::provider::ModelCost =
            serde_json::from_str(r#"{"input": "Infinity", "cacheRead": null, "cacheRead": 1.25}"#)
                .unwrap();
        assert!(parsed.input.is_infinite() && parsed.input.is_sign_positive());
        assert_eq!(parsed.cache_read, Some(1.25));

        assert!(serde_json::from_str::<wire::provider::ModelCost>(r#"{"input": null}"#).is_err());
        assert!(serde_json::from_str::<wire::provider::ModelCost>("[]").is_err());
    }
}
