//! Native ABI v3 wire types and C layouts for host and bundle implementations.

pub mod ffi;
pub mod handles;

/// Assignments from the protobuf service and method options.
pub mod dispatch {
    include!(concat!(env!("OUT_DIR"), "/dispatch.rs"));
}

/// The compiled protobuf contract with canonical protojson serde implementations.
#[allow(missing_docs, clippy::all)]
pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/hya.native.v3.rs"));
    include!(concat!(env!("OUT_DIR"), "/hya.native.v3.serde.rs"));

    pub mod handshake {
        include!(concat!(env!("OUT_DIR"), "/hya.native.v3.handshake.rs"));
        include!(concat!(
            env!("OUT_DIR"),
            "/hya.native.v3.handshake.serde.rs"
        ));
    }
    pub mod host {
        include!(concat!(env!("OUT_DIR"), "/hya.native.v3.host.rs"));
        include!(concat!(env!("OUT_DIR"), "/hya.native.v3.host.serde.rs"));
    }
    pub mod bundle {
        include!(concat!(env!("OUT_DIR"), "/hya.native.v3.bundle.rs"));
        include!(concat!(env!("OUT_DIR"), "/hya.native.v3.bundle.serde.rs"));
    }
    pub mod stream {
        include!(concat!(env!("OUT_DIR"), "/hya.native.v3.stream.rs"));
        include!(concat!(env!("OUT_DIR"), "/hya.native.v3.stream.serde.rs"));
    }
    pub mod provider {
        include!(concat!(env!("OUT_DIR"), "/hya.native.v3.provider.rs"));
        include!(concat!(env!("OUT_DIR"), "/hya.native.v3.provider.serde.rs"));
    }
}

/// Compiled file descriptors including the dispatch options.
pub const DESCRIPTOR_SET: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/descriptor.bin"));
