//! Offline compatibility gate for the published v3 wire and C contracts.

mod c_layout;
mod policy;

use std::{fs, path::Path};

use anyhow::{Context, Result, ensure};
use prost::Message;
use prost_types::{DescriptorProto, FileDescriptorSet};
use regex::Regex;

use crate::gen_native::{self, END, HEADER, START};
#[cfg(test)]
pub(crate) use policy::LEDGER_PATH;
pub(crate) use policy::Policy;

const BASELINE: &[u8] = include_bytes!("baseline.pb");
const C_SIGNATURE: &str = include_str!("signature.h");

pub fn run(args: Vec<String>) -> Result<()> {
    ensure!(args.is_empty(), "usage: cargo run -p xtask -- check-abi-v3");
    let root = crate::gen_api::workspace_root()?;
    let (interfaces, methods) = check(&root, BASELINE)?;
    println!(
        "Native ABI v3 compatibility OK ({interfaces} live interfaces, {methods} live methods; descriptor, lifecycle ledger and C ABI)"
    );
    Ok(())
}

fn check(root: &Path, baseline: &[u8]) -> Result<(usize, usize)> {
    let staging = tempfile::tempdir()?;
    let bytes = gen_native::compile_descriptor(root, staging.path())?;
    let live = gen_native::interfaces(&bytes)?;
    let policy = Policy::load(root)?;
    gen_native::compatibility::check(baseline, &bytes, &live, &policy)?;
    policy.check_live(&live)?;
    let descriptor = FileDescriptorSet::decode(bytes.as_slice())?;
    let mut messages = std::collections::BTreeMap::new();
    for file in &descriptor.file {
        collect_messages(file.package(), &file.message_type, &mut messages);
    }
    for (name, tags) in &policy.ledger.reserved_fields {
        let message = messages
            .get(name)
            .with_context(|| format!("missing message {name} for reserved field ledger"))?;
        for &tag in tags {
            ensure!(
                tag > 0
                    && message
                        .reserved_range
                        .iter()
                        .any(|range| range.start() <= tag && tag < range.end()),
                "field tag {tag} in {name} must remain reserved"
            );
        }
    }
    let (_, expected_dispatch) = gen_native::dispatch_sources(&live)?;
    let header = fs::read_to_string(root.join(HEADER)).context("read Native ABI v3 C header")?;
    check_header(&header, &expected_dispatch)?;
    c_layout::check(
        root.join(HEADER)
            .parent()
            .context("C header has no include directory")?,
        "cc",
        "c",
        "c11",
    )?;
    Ok((
        live.len(),
        live.values().map(|(_, entry)| entry.methods.len()).sum(),
    ))
}

fn collect_messages<'a>(
    scope: &str,
    entries: &'a [DescriptorProto],
    messages: &mut std::collections::BTreeMap<String, &'a DescriptorProto>,
) {
    for message in entries {
        let name = format!("{scope}.{}", message.name());
        collect_messages(&name, &message.nested_type, messages);
        messages.insert(name, message);
    }
}

fn check_header(header: &str, expected_dispatch: &str) -> Result<()> {
    let (prefix, rest) = header
        .split_once(START)
        .context("missing dispatch start marker")?;
    let (dispatch, suffix) = rest
        .split_once(END)
        .context("missing dispatch end marker")?;
    ensure!(
        dispatch == expected_dispatch,
        "C dispatch IDs differ from protobuf assignments; run gen-native"
    );

    // Keep token boundaries and preprocessor directive boundaries. Ignore
    // formatting, comments, and the generated dispatch block checked above.
    let comments = Regex::new(r"(?s)/\*.*?\*/|//[^\n]*")?;
    let tokens = Regex::new(r"[A-Za-z_0-9]+|[^\s]")?;
    let normalize = |source: &str| {
        let source = source.replace("\\\n", "");
        let source = comments.replace_all(&source, " ");
        let mut signature = Vec::new();
        for line in source.lines() {
            signature.extend(
                tokens
                    .find_iter(line)
                    .map(|token| token.as_str().to_owned()),
            );
            if line.trim_start().starts_with('#') {
                signature.push("\n".into());
            }
        }
        signature
    };
    let actual = normalize(&format!("{prefix}{suffix}"));
    let expected = normalize(C_SIGNATURE);
    if actual != expected {
        let first = actual
            .iter()
            .zip(&expected)
            .position(|(a, b)| a != b)
            .unwrap_or(actual.len().min(expected.len()));
        let nearby = first.saturating_sub(5);
        anyhow::bail!(
            "changed C ABI signature near token {first}: expected `{}`, found `{}`",
            expected
                .iter()
                .skip(nearby)
                .take(12)
                .cloned()
                .collect::<Vec<_>>()
                .join(" "),
            actual
                .iter()
                .skip(nearby)
                .take(12)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
