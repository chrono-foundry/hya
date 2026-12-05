//! The host's build of `hya_native_v3_wire::domain`: the same source compiled
//! without the generated v3 contract, so host crates need not wait for it.
//! Values cross to bundles only through the codec, never as shared Rust types.

#[path = "../../hya-native-v3-wire/src/domain/mod.rs"]
mod domain;

pub use domain::*;
