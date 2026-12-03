//! Compile the native protobuf contract with vendored protoc.

use std::collections::BTreeSet;
use std::env;
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use heck::ToShoutySnakeCase;
use prost::Message;

// prost-types discards custom option fields. Read just the descriptor fields
// needed here, including the extensions declared in contract.proto.
#[derive(Message)]
struct Descriptors {
    #[prost(message, repeated, tag = "1")]
    files: Vec<File>,
}

#[derive(Message)]
struct File {
    #[prost(string, tag = "2")]
    package: String,
    #[prost(message, repeated, tag = "6")]
    services: Vec<Service>,
}

#[derive(Message)]
struct Service {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(message, repeated, tag = "2")]
    methods: Vec<Method>,
    #[prost(message, optional, tag = "3")]
    options: Option<DispatchOption>,
}

#[derive(Message)]
struct Method {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(message, optional, tag = "4")]
    options: Option<DispatchOption>,
}

#[derive(Message)]
struct DispatchOption {
    #[prost(uint32, tag = "53000")]
    id: u32,
}

fn main() -> Result<(), Box<dyn Error>> {
    let proto_root = PathBuf::from("../../proto");
    let source = proto_root.join("hya/native/v3");
    let header = PathBuf::from("include/hya_bundle.h");
    println!("cargo:rerun-if-changed={}", source.display());
    println!("cargo:rerun-if-changed={}", header.display());
    println!("cargo:rerun-if-env-changed=HYA_NATIVE_V3_UPDATE_HEADER");
    let out = PathBuf::from(env::var("OUT_DIR")?);
    let descriptors = out.join("descriptor.bin");
    let protos = [
        "contract.proto",
        "event.proto",
        "handshake.proto",
        "host.proto",
        "bundle.proto",
        "stream.proto",
        "provider.proto",
    ]
    .map(|name| source.join(name));
    let mut config = prost_build::Config::new();
    config
        .protoc_executable(protoc_bin_vendored::protoc_bin_path()?)
        .protoc_arg("--fatal_warnings")
        .file_descriptor_set_path(&descriptors)
        .btree_map(["."])
        .compile_protos(&protos, &[proto_root, protoc_bin_vendored::include_path()?])?;
    let descriptors = fs::read(descriptors)?;
    pbjson_build::Builder::new()
        .register_descriptors(&descriptors)?
        .ignore_unknown_fields()
        .btree_map(["."])
        .build(&[".hya.native.v3"])?;

    let mut c_ids = String::new();
    let mut rust_ids = String::new();
    let mut services: Vec<_> = Descriptors::decode(descriptors.as_slice())?
        .files
        .into_iter()
        .flat_map(|file| {
            file.services
                .into_iter()
                .map(move |service| (file.package.clone(), service))
        })
        .collect();
    services.sort_by_key(|(_, service)| service.options.as_ref().map(|option| option.id));
    let mut interface_ids = BTreeSet::new();
    let mut interface_names = String::from(
        "/// Fully qualified protobuf service names and their dispatch IDs.\npub const INTERFACES: &[(&str, u32)] = &[\n",
    );
    for (package, mut service) in services {
        let id = service.options.map_or(0, |option| option.id);
        if id == 0 || !interface_ids.insert(id) {
            return Err(format!(
                "{} has missing or duplicate interface ID {id}",
                service.name
            )
            .into());
        }
        writeln!(
            interface_names,
            "    (\"{package}.{}\", {id}),",
            service.name
        )?;
        let name = service
            .name
            .replace("OAuth", "Oauth")
            .to_shouty_snake_case();
        writeln!(c_ids, "#define HYA_V3_INTERFACE_{name} {id}")?;
        writeln!(
            rust_ids,
            "/// Dispatch interface ID for {}.\npub const INTERFACE_{name}: u32 = {id};",
            service.name
        )?;
        let mut method_ids = BTreeSet::new();
        service
            .methods
            .sort_by_key(|method| method.options.as_ref().map(|option| option.id));
        for method in service.methods {
            let id = method.options.map_or(0, |option| option.id);
            if id == 0 || !method_ids.insert(id) {
                return Err(format!(
                    "{}.{} has missing or duplicate method ID {id}",
                    service.name, method.name
                )
                .into());
            }
            let method_name = method.name.to_shouty_snake_case();
            writeln!(c_ids, "#define HYA_V3_{name}_{method_name} {id}")?;
            writeln!(
                rust_ids,
                "/// Dispatch method ID for {}.{}.\npub const {name}_{method_name}: u32 = {id};",
                service.name, method.name
            )?;
        }
    }
    interface_names.push_str("];\n");
    rust_ids.push_str(&interface_names);
    fs::write(out.join("dispatch.rs"), rust_ids)?;

    let checked_in = fs::read_to_string(&header)?;
    let (prefix, rest) = checked_in
        .split_once("/* BEGIN GENERATED DISPATCH IDS */\n")
        .ok_or("missing opening dispatch ID marker in hya_bundle.h")?;
    let (current_ids, suffix) = rest
        .split_once("/* END GENERATED DISPATCH IDS */")
        .ok_or("missing closing dispatch ID marker in hya_bundle.h")?;
    if current_ids != c_ids {
        if env::var("HYA_NATIVE_V3_UPDATE_HEADER").as_deref() != Ok("1") {
            return Err("hya_bundle.h dispatch IDs are stale. Run HYA_NATIVE_V3_UPDATE_HEADER=1 cargo check -p hya-native-v3-wire".into());
        }
        fs::write(
            header,
            format!(
                "{prefix}/* BEGIN GENERATED DISPATCH IDS */\n{c_ids}/* END GENERATED DISPATCH IDS */{suffix}"
            ),
        )?;
    }
    Ok(())
}
