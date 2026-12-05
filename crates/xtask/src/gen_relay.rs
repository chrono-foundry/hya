//! `gen-relay` — regenerate `crates/hya-relay/src/gen/`.

use anyhow::{Context, Result, bail};
use prost::Message;
use std::fs;

use crate::gen_api::run_protoc_descriptor;

pub fn run(_args: Vec<String>) -> Result<()> {
    let root = crate::root();
    let proto_dir = root.join("proto");
    let gen_dir = root.join("crates/hya-relay/src/gen");
    fs::create_dir_all(&gen_dir)?;
    for entry in fs::read_dir(&gen_dir)? {
        let p = entry?.path();
        if p.extension().is_some_and(|e| e == "rs") {
            fs::remove_file(&p)?;
        }
    }
    let mut protos: Vec<_> = fs::read_dir(proto_dir.join("hya/relay/v1"))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "proto"))
        .collect();
    protos.sort();
    if protos.is_empty() {
        bail!("no .proto files under proto/hya/relay/v1");
    }

    let protoc = protoc_bin_vendored::protoc_bin_path().map_err(|e| anyhow::anyhow!("{e}"))?;
    let scratch = tempfile::tempdir()?;
    let desc = run_protoc_descriptor(
        &protoc,
        &proto_dir,
        &protos,
        &scratch.path().join("desc.bin"),
    )?;
    let fds =
        prost_types::FileDescriptorSet::decode(desc.as_slice()).context("decode descriptor set")?;
    tonic_build::configure()
        .build_client(true)
        .build_server(true)
        .out_dir(&gen_dir)
        .compile_fds(fds)?;
    println!("gen-relay: regenerated {}", gen_dir.display());
    Ok(())
}
