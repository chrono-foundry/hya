//! `gen-api` — regenerate the hya v2 dual-protocol contract.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use prost::Message;
use serde_json::{Map, Value, json};

const HTTP_METHODS: [&str; 5] = ["GET", "POST", "PUT", "PATCH", "DELETE"];
const ANY_METHOD: &str = "ANY";
const DIRECT_RPCS: [&str; 7] = [
    "StreamSessionEvents",
    "StreamGlobalEvents",
    "OpenMcpSession",
    "StreamPty",
    "InvokeSessionBundleApi",
    "InvokeGlobalBundleApi",
    "WaitTurn",
];

pub fn run(_args: Vec<String>) -> Result<()> {
    let root = workspace_root()?;
    let (proto_dir, gen_dir) = (root.join("proto"), root.join("crates/hya-api/src/gen"));
    fs::create_dir_all(&gen_dir)?;
    for e in fs::read_dir(&gen_dir)? {
        let p = e?.path();
        if p.extension().is_some_and(|x| x == "rs") {
            fs::remove_file(&p)?;
        }
    }
    let mut protos: Vec<_> = fs::read_dir(proto_dir.join("hya/v2"))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "proto"))
        .collect();
    protos.sort();
    if protos.is_empty() {
        bail!("no .proto files under proto/hya/v2");
    }

    let protoc = protoc_bin_vendored::protoc_bin_path().map_err(|e| anyhow::anyhow!("{e}"))?;
    let target = root.join("target/xtask");
    fs::create_dir_all(&target)?;
    let desc_path = target.join("hya-v2-descriptor.bin");
    let desc = run_protoc_descriptor(&protoc, &proto_dir, &protos, &desc_path)?;
    fs::write(&desc_path, &desc)?;

    let fds = prost_types::FileDescriptorSet::decode(desc.as_slice())?;
    let plan = crate::protojson_gen::plan(&fds, "hya.v2", "crate::v2", true, false)?;
    let mut b = tonic_build::configure()
        .build_client(true)
        .client_mod_attribute(".", "#[cfg(feature = \"client\")]")
        .build_server(false)
        .compile_well_known_types(true)
        .extern_path(".google.protobuf", "crate::protobuf")
        .out_dir(&gen_dir);
    for (p, a) in &plan.type_attrs {
        b = b.type_attribute(p, a);
    }
    for (p, a) in &plan.field_attrs {
        b = b.field_attribute(p, a);
    }
    b.compile_fds(fds)?;
    for (pkg, src) in &plan.serde_files {
        fs::write(gen_dir.join(format!("{pkg}.serde.rs")), src)?;
    }

    let c = parse_contract(&protos)?;
    write_grpc_routes(
        &root.join("crates/hya-backend/src/server/v2/grpc_generated.rs"),
        &c,
    )?;
    let docs = root.join("docs/protocol");
    fs::create_dir_all(&docs)?;
    write_api_reference(&docs.join("api-reference.md"), &c)?;
    write_openapi_and_tui_ops(
        &docs.join("openapi.json"),
        &root.join("packages/hya-tui/src/operations.json"),
        &c,
    )?;
    let tui_proto = root.join("packages/hya-tui/src/proto/hya");
    if tui_proto.join("v1").try_exists()? {
        fs::remove_dir_all(tui_proto.join("v1"))?;
    }
    let staging = tempfile::tempdir_in(&tui_proto)?;
    let staged = staging.path().join("v2");
    fs::create_dir(&staged)?;
    for p in &protos {
        fs::copy(p, staged.join(p.file_name().context("filename")?))?;
    }
    let dst = tui_proto.join("v2");
    if dst.try_exists()? {
        fs::remove_dir_all(&dst)?;
    }
    fs::rename(staged, dst)?;

    let emitted = fs::read_dir(&gen_dir)?
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "rs"))
        .count();
    let rpcs: usize = c.services.iter().map(|s| s.rpcs.len()).sum();
    println!(
        "gen-api: emitted {emitted} gen files\ngen-api: {} services, {rpcs} rpcs, {} messages",
        c.services.len(),
        c.messages.len()
    );
    Ok(())
}

pub(crate) fn run_protoc_descriptor(
    protoc: &Path,
    proto_dir: &Path,
    protos: &[PathBuf],
    out: &Path,
) -> Result<Vec<u8>> {
    let include = protoc_bin_vendored::include_path().map_err(|e| anyhow::anyhow!("{e}"))?;
    let output = std::process::Command::new(protoc)
        .args(["--include_imports", "--include_source_info", "--proto_path"])
        .arg(proto_dir)
        .arg("--proto_path")
        .arg(&include)
        .arg("--descriptor_set_out")
        .arg(out)
        .args(protos)
        .output()?;
    if !output.status.success() {
        bail!(
            "protoc failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(fs::read(out)?)
}

pub(crate) fn workspace_root() -> Result<PathBuf> {
    Ok(crate::root())
}

struct Contract {
    services: Vec<ServiceDoc>,
    messages: Vec<MessageDoc>,
    enums: Vec<EnumDoc>,
}
struct ServiceDoc {
    name: String,
    comment: Vec<String>,
    rpcs: Vec<RpcDoc>,
}
struct RpcDoc {
    name: String,
    comment: Vec<String>,
    method: String,
    path: String,
    input: String,
    output: String,
    streaming: bool,
}
struct MessageDoc {
    name: String,
    comment: Vec<String>,
    fields: Vec<FieldDoc>,
}
struct FieldDoc {
    name: String,
    number: String,
    kind: String,
    label: String,
    oneof: Option<String>,
    comment: Vec<String>,
}
struct EnumDoc {
    name: String,
    comment: Vec<String>,
    values: Vec<(String, String, Vec<String>)>,
}

fn expand(m: &str) -> Vec<&str> {
    if m == ANY_METHOD {
        HTTP_METHODS.to_vec()
    } else {
        vec![m]
    }
}

fn parse_contract(protos: &[PathBuf]) -> Result<Contract> {
    let mut c = Contract {
        services: Vec::new(),
        messages: Vec::new(),
        enums: Vec::new(),
    };
    let mut seen: BTreeMap<(String, String), String> = BTreeMap::new();
    for proto in protos {
        let mut comment: Vec<String> = Vec::new();
        let mut http: Option<(String, String)> = None;
        let mut depth = 0usize;
        let mut m_stack: Vec<(usize, usize)> = Vec::new();
        let mut e_stack: Vec<(usize, usize)> = Vec::new();
        let mut o_stack: Vec<(usize, String)> = Vec::new();
        for line in fs::read_to_string(proto)?.lines().map(str::trim) {
            if let Some(body) = line
                .strip_prefix("//")
                .map(|s| s.trim_start_matches('/').trim())
            {
                if let Some(m) = body.strip_prefix("hya.http:").map(str::trim) {
                    let (method, path) = m
                        .split_once(' ')
                        .with_context(|| format!("malformed hya.http: {m}"))?;
                    if method != ANY_METHOD && !HTTP_METHODS.contains(&method) {
                        bail!("unsupported hya.http method `{method}`");
                    }
                    http = Some((method.into(), path.into()));
                } else {
                    comment.push(body.into());
                }
            } else if line.starts_with("syntax")
                || line.starts_with("package")
                || line.starts_with("import")
            {
                comment.clear();
                http = None;
            } else if let Some(name) = block_decl(line, "service ") {
                c.services.push(ServiceDoc {
                    name,
                    comment: std::mem::take(&mut comment),
                    rpcs: Vec::new(),
                });
                depth += 1;
            } else if line.starts_with("rpc ") {
                let l = line.trim_end_matches(';').trim();
                let (head, rest) = l
                    .strip_prefix("rpc ")
                    .context("rpc")?
                    .split_once('(')
                    .context("rpc (")?;
                let (input, tail) = rest.split_once(')').context("rpc )")?;
                let out = tail
                    .split_once("returns")
                    .context("returns")?
                    .1
                    .trim()
                    .trim_start_matches('(')
                    .trim_end_matches(')')
                    .trim();
                let (streaming, output) = out
                    .strip_prefix("stream ")
                    .map_or((false, out), |s| (true, s.trim()));
                let svc = c.services.last_mut().context("rpc outside service")?;
                let name = head.trim().to_owned();
                let (method, path) = http
                    .take()
                    .with_context(|| format!("rpc {}.{name} missing hya.http", svc.name))?;
                for bound in expand(&method) {
                    if let Some(prev) =
                        seen.insert((bound.into(), path.clone()), format!("{}.{name}", svc.name))
                    {
                        bail!(
                            "duplicate HTTP mapping {bound} {path}: {prev} and {}.{name}",
                            svc.name
                        );
                    }
                }
                svc.rpcs.push(RpcDoc {
                    name,
                    comment: std::mem::take(&mut comment),
                    method,
                    path,
                    input: input.trim().into(),
                    output: output.into(),
                    streaming,
                });
            } else if let Some(name) = block_decl(line, "message ") {
                c.messages.push(MessageDoc {
                    name,
                    comment: std::mem::take(&mut comment),
                    fields: Vec::new(),
                });
                m_stack.push((depth, c.messages.len() - 1));
                depth += 1;
            } else if let Some(name) = block_decl(line, "enum ") {
                c.enums.push(EnumDoc {
                    name,
                    comment: std::mem::take(&mut comment),
                    values: Vec::new(),
                });
                e_stack.push((depth, c.enums.len() - 1));
                depth += 1;
            } else if let Some(name) = block_decl(line, "oneof ") {
                o_stack.push((depth, name));
                depth += 1;
            } else if line == "}" || line == "};" {
                depth = depth.saturating_sub(1);
                if m_stack.last().is_some_and(|&(d, _)| d == depth) {
                    m_stack.pop();
                }
                if e_stack.last().is_some_and(|&(d, _)| d == depth) {
                    e_stack.pop();
                }
                if o_stack.last().is_some_and(|&(d, _)| d == depth) {
                    o_stack.pop();
                }
                comment.clear();
            } else if let Some(&(_, i)) = m_stack.last() {
                if let Some(mut f) = parse_field(line, o_stack.last().map(|(_, n)| n)) {
                    f.comment = std::mem::take(&mut comment);
                    c.messages[i].fields.push(f);
                }
            } else if let Some(&(_, i)) = e_stack.last()
                && let Some((n, num)) = line.trim_end_matches(';').trim().split_once('=')
                && !num.trim().is_empty()
                && num.trim().chars().all(|ch| ch.is_ascii_digit())
                && n.trim()
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphabetic())
            {
                c.enums[i].values.push((
                    n.trim().into(),
                    num.trim().into(),
                    std::mem::take(&mut comment),
                ));
            }
        }
    }
    Ok(c)
}

fn block_decl(line: &str, kw: &str) -> Option<String> {
    Some(line.strip_prefix(kw)?.strip_suffix('{')?.trim().to_owned())
}

fn parse_field(line: &str, oneof: Option<&String>) -> Option<FieldDoc> {
    let (left, num) = line.trim_end_matches(';').trim().rsplit_once('=')?;
    let num = num.trim();
    if num.is_empty() || !num.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (label, left) = ["optional ", "repeated "]
        .into_iter()
        .find_map(|p| left.trim().strip_prefix(p).map(|r| (p.trim(), r.trim())))
        .unwrap_or(("", left.trim()));
    let (kind, name) = left.split_once(' ')?;
    let name = name.trim();
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        .then(|| FieldDoc {
            name: name.into(),
            number: num.into(),
            kind: kind.trim().into(),
            label: label.into(),
            oneof: oneof.cloned(),
            comment: Vec::new(),
        })
}

fn write_api_reference(path: &Path, c: &Contract) -> Result<()> {
    let mut out = String::from(
        "# hya API v2 Reference\n\n\
         Generated from `proto/hya/v2` by `cargo run -p xtask -- gen-api`; do not edit by hand.\n\
         The same contract is served over HTTP/JSON+SSE and gRPC. Every rpc lists its\n\
         HTTP binding (`method path`) and its fully-qualified gRPC method\n\
         (`hya.v2.<Service>.<Rpc>`).\n\n\
         Conventions: pagination uses opaque cursors; errors use the stable code\n\
         table (`hya_api::error`); timestamps are RFC 3339 strings in JSON. An `ANY`\n\
         binding accepts GET, POST, PUT, PATCH, and DELETE on one path (the request\n\
         message names the method), and its trailing `{path}` spans every remaining\n\
         path segment.\n\n## Contents\n\n",
    );
    for s in &c.services {
        writeln!(
            out,
            "- [{} service](#service-{})",
            s.name,
            s.name.to_lowercase()
        )?;
    }
    out.push_str("- [Messages](#messages)\n- [Enums](#enums)\n\n---\n\n");
    for s in &c.services {
        writeln!(out, "## Service `{}`\n", s.name)?;
        for l in &s.comment {
            writeln!(out, "{l}")?;
        }
        out.push_str("\n| RPC | HTTP | gRPC | Request | Response |\n|---|---|---|---|---|\n");
        for r in &s.rpcs {
            let st = if r.streaming { " (stream)" } else { "" };
            writeln!(
                out,
                "| `{}` | `{} {}{st}` | `hya.v2.{}.{}` | `{}` | `{}` |",
                r.name,
                r.method,
                r.path,
                s.name,
                r.name,
                r.input.trim_start_matches("hya.v2."),
                r.output.trim_start_matches("hya.v2.")
            )?;
        }
        out.push('\n');
        for r in s.rpcs.iter().filter(|r| !r.comment.is_empty()) {
            writeln!(out, "### `{}.{}`\n", s.name, r.name)?;
            for l in &r.comment {
                writeln!(out, "{l}")?;
            }
            out.push('\n');
        }
    }
    out.push_str("## Messages\n\n");
    for m in &c.messages {
        writeln!(out, "### `{}`\n", m.name)?;
        for l in &m.comment {
            writeln!(out, "{l}")?;
        }
        out.push_str("\n| Field | Type | Description |\n|---|---|---|\n");
        for f in &m.fields {
            let mut k = if f.label.is_empty() {
                f.kind.clone()
            } else {
                format!("{} {}", f.label, f.kind)
            };
            if let Some(o) = &f.oneof {
                k = format!("oneof `{o}`: {k}");
            }
            writeln!(
                out,
                "| `{}` ({}) | `{k}` | {} |",
                f.name,
                f.number,
                f.comment.join(" ")
            )?;
        }
        out.push('\n');
    }
    out.push_str("## Enums\n\n");
    for e in &c.enums {
        writeln!(out, "### `{}`\n", e.name)?;
        for l in &e.comment {
            writeln!(out, "{l}")?;
        }
        out.push_str("\n| Value | Number | Description |\n|---|---|---|\n");
        for (n, num, com) in &e.values {
            writeln!(out, "| `{n}` | {num} | {} |", com.join(" "))?;
        }
        out.push('\n');
    }
    Ok(fs::write(path, out)?)
}

fn write_openapi_and_tui_ops(openapi: &Path, tui_ops: &Path, c: &Contract) -> Result<()> {
    let mut paths: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let mut ops: Vec<(String, String, Value)> = Vec::new();
    for s in &c.services {
        for r in &s.rpcs {
            let any = r.method == ANY_METHOD;
            for m in expand(&r.method) {
                let (ml, mu) = (m.to_lowercase(), m.to_uppercase());
                let op_id = if any {
                    format!("{}.{}.{ml}", s.name, r.name)
                } else {
                    format!("{}.{}", s.name, r.name)
                };
                let mut op = json!({"operationId": op_id, "summary": r.comment.first().cloned().unwrap_or_default(), "tags": [s.name], "x-grpc-method": format!("hya.v2.{}.{}", s.name, r.name), "x-server-streaming": r.streaming});
                if any && let Some(o) = op.as_object_mut() {
                    o.insert("x-hya-any-method".into(), Value::Bool(true));
                }
                paths.entry(r.path.clone()).or_default().insert(ml, op);
                ops.push((r.path.clone(), mu.clone(), json!({"method": mu, "path": r.path, "operationId": op_id, "streaming": r.streaming})));
            }
        }
    }
    let mut schemas = Map::new();
    for m in &c.messages {
        let props: Map<_, _> = m
            .fields
            .iter()
            .map(|f| (f.name.clone(), json_schema_type(f)))
            .collect();
        schemas.insert(
            m.name.clone(),
            json!({"type": "object", "description": m.comment.join(" "), "properties": props}),
        );
    }
    for e in &c.enums {
        let vals: Vec<_> = e.values.iter().map(|(v, _, _)| v.clone()).collect();
        schemas.insert(
            e.name.clone(),
            json!({"type": "string", "description": e.comment.join(" "), "enum": vals}),
        );
    }
    let paths: Map<_, _> = paths
        .into_iter()
        .map(|(k, v)| (k, Value::Object(v)))
        .collect();
    let doc = json!({
        "openapi": "3.1.0",
        "info": {"title": "hya API v2", "summary": "Generated from proto/hya/v2 by cargo run -p xtask -- gen-api; do not edit by hand.", "version": "2.0.0"},
        "paths": Value::Object(paths),
        "components": {"schemas": Value::Object(schemas)},
    });
    fs::write(openapi, serde_json::to_string_pretty(&doc)?)?;
    ops.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    let vals: Vec<_> = ops.into_iter().map(|(_, _, v)| v).collect();
    Ok(fs::write(
        tui_ops,
        format!("{}\n", serde_json::to_string_pretty(&vals)?),
    )?)
}

fn json_schema_type(f: &FieldDoc) -> Value {
    let base = match f.kind.as_str() {
        "string" => json!({"type": "string"}),
        "bool" => json!({"type": "boolean"}),
        "bytes" => json!({"type": "string", "contentEncoding": "base64"}),
        "uint32" | "uint64" | "int32" | "int64" => json!({"type": "integer", "format": "int64"}),
        "float" | "double" => json!({"type": "number"}),
        "google.protobuf.Timestamp" => json!({"type": "string", "format": "date-time"}),
        "google.protobuf.Struct" => json!({"type": "object"}),
        other => match other
            .strip_prefix("map<")
            .and_then(|s| s.strip_suffix('>'))
            .and_then(|s| s.split_once(','))
        {
            Some((k, v)) => {
                let (k, v) = (k.trim(), v.trim());
                let prim = match v {
                    "bool" => json!({"type": "boolean"}),
                    "uint32" | "uint64" | "int32" | "int64" => {
                        json!({"type": "integer", "format": "int64"})
                    }
                    _ => json!({"type": "string"}),
                };
                json!({"type": "object", "additionalProperties": prim, "x-map-key": if k.is_empty() { "string" } else { k }})
            }
            None => json!({"$ref": format!("#/components/schemas/{other}")}),
        },
    };
    if f.label == "repeated" {
        json!({"type": "array", "items": base})
    } else {
        base
    }
}

fn write_grpc_routes(path: &Path, c: &Contract) -> Result<()> {
    let mut out = String::from(
        "// @generated by xtask gen-api; do not edit.\n// gRPC path, HTTP method, HTTP path, request, and response of each\n// unary rpc the gRPC binding answers through its HTTP route.\nroutes! {\n",
    );
    for s in &c.services {
        for r in &s.rpcs {
            if DIRECT_RPCS.contains(&r.name.as_str()) {
                continue;
            }
            if r.streaming || r.method == ANY_METHOD {
                bail!("{} needs a direct gRPC implementation", r.name);
            }
            let mut http_path = String::new();
            let mut rest = r.path.as_str();
            while let Some(start) = rest.find('{') {
                let end = rest[start..]
                    .find('}')
                    .context("unclosed route parameter")?
                    + start;
                write!(
                    http_path,
                    "{}{{{}}}",
                    &rest[..start],
                    heck::AsLowerCamelCase(&rest[start + 1..end])
                )?;
                rest = &rest[end + 1..];
            }
            http_path.push_str(rest);
            writeln!(
                out,
                "    \"/hya.v2.{}/{}\" {} {http_path:?} {} {};",
                s.name, r.name, r.method, r.input, r.output
            )?;
        }
    }
    out.push_str("}\n");
    Ok(fs::write(path, out)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_mapping_binds_every_method_and_collides_with_explicit_ones() -> Result<()> {
        let parse = |body| -> Result<Contract> {
            let dir = tempfile::tempdir()?;
            let proto = dir.path().join("demo.proto");
            fs::write(
                &proto,
                format!("syntax = \"proto3\";\npackage hya.v2;\n{body}"),
            )?;
            parse_contract(&[proto])
        };
        let ok = parse(
            "service Demo {\n  // hya.http: ANY /v2/demo/{path}\n  rpc Invoke(A) returns (B);\n  // hya.http: GET /v2/demo\n  rpc List(A) returns (B);\n}\n",
        )?;
        assert_eq!(ok.services[0].rpcs[0].method, "ANY");
        let Err(err) = parse(
            "service Demo {\n  // hya.http: ANY /v2/demo/{path}\n  rpc Invoke(A) returns (B);\n  // hya.http: PATCH /v2/demo/{path}\n  rpc Patch(A) returns (B);\n}\n",
        ) else {
            bail!("expected collision");
        };
        assert!(err.to_string().contains("duplicate HTTP mapping PATCH"));
        assert!(
            parse("service Demo {\n  // hya.http: HEAD /v2/demo\n  rpc Head(A) returns (B);\n}\n")
                .is_err()
        );
        Ok(())
    }
}
