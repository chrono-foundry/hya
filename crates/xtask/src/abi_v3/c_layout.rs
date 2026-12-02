use std::fmt::Write as _;
use std::mem::{align_of, offset_of, size_of};
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use hya_native_v3_wire::ffi::*;

pub(super) fn check(include_dir: &Path, compiler: &str, lang: &str, std: &str) -> Result<()> {
    let mut source = String::from(
        "#include \"hya_bundle.h\"\n\
         #ifdef __cplusplus\n\
         #define ASSERT(e) static_assert((e), #e)\n\
         #define ALIGN(t) alignof(t)\n\
         #else\n\
         #define ASSERT(e) _Static_assert((e), #e)\n\
         #define ALIGN(t) _Alignof(t)\n\
         #endif\n",
    );
    macro_rules! layout {
        ($rust:ty, $c:ident; $($field:ident),+ $(,)?) => {
            writeln!(source, "ASSERT(sizeof({}) == {});", stringify!($c), size_of::<$rust>())?;
            writeln!(source, "ASSERT(ALIGN({}) == {});", stringify!($c), align_of::<$rust>())?;
            $(writeln!(source, "ASSERT(offsetof({}, {}) == {});",
                stringify!($c), stringify!($field), offset_of!($rust, $field))?;)+
        };
    }
    layout!(Bytes, hya_v3_bytes_t; ptr, len);
    layout!(Attachment, hya_v3_attachment_t; kind, bytes, slab_id, media);
    layout!(Attachments, hya_v3_attachments_t; ptr, len);
    layout!(Status, hya_v3_status_t; code, message, detail);
    layout!(CallHeader, hya_v3_call_header_t; struct_size, call_id, interface_id, method_id, encoding, deadline_mono_ns, budget_ns, context_token, request, attachments);
    layout!(ConduitDesc, hya_v3_conduit_desc_t; struct_size, direction, delivery_class, encoding, session_byte_cap, message_type, filter);
    layout!(ConduitGrant, hya_v3_conduit_grant_t; id, conduit_cap, max_record_bytes);
    layout!(ConduitRecord, hya_v3_conduit_record_t; kind, seq, conflation_key, payload, dropped, attachments);
    layout!(ConduitBatch, hya_v3_conduit_batch_t; ptr, len);
    layout!(ConduitPushResult, hya_v3_conduit_push_result_t; accepted, dropped, conflated, credit_bytes);
    layout!(ConduitCloseResult, hya_v3_conduit_close_result_t; undelivered_lossless);
    layout!(ConduitConfig, hya_v3_conduit_config_t; struct_size, direction, delivery_class, record_kind, session_byte_cap, global_byte_cap, session_record_cap, global_record_cap);
    layout!(ConduitRecordHeader, hya_v3_conduit_record_header_t; header_size, kind, flags, session_id, stream_id, conflation_key, seq, slab_id, slab_offset, payload_len);
    layout!(ConduitPushBatchResult, hya_v3_conduit_push_batch_result_t; consumed, dropped, conflated);
    layout!(ConduitRead, hya_v3_conduit_read_t; header, payload);
    layout!(HostTable, hya_v3_host_table_t; abi_major, struct_size, ctx, call, cancel, alloc_batch_buf, release_batch_buf, conduit_open, conduit_push, conduit_drain, conduit_close, log, grant, release_handles, release_batch_bufs, invoke, cancel_call, conduit_open_batch, conduit_push_batch, conduit_drain_batch);
    layout!(BundleTable, hya_v3_bundle_table_t; abi_major, struct_size, ctx, bootstrap_encoding, call, cancel, conduit_notify, grant, release_handles, finish, invoke, cancel_call);

    for (name, expected) in [
        ("HOST_TABLE_V3_0_SIZE", HOST_TABLE_V3_0_SIZE),
        ("BUNDLE_TABLE_V3_0_SIZE", BUNDLE_TABLE_V3_0_SIZE),
        ("CALL_HEADER_V3_0_SIZE", CALL_HEADER_V3_0_SIZE),
    ] {
        writeln!(source, "ASSERT(HYA_V3_{name} == {expected});")?;
    }
    let mut child = Command::new(compiler)
        .args([
            "-x",
            lang,
            &format!("-std={std}"),
            "-Wall",
            "-Wextra",
            "-Werror",
            "-pedantic",
            "-fsyntax-only",
            "-I",
        ])
        .arg(include_dir)
        .arg("-")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("start {compiler} for Native ABI v3 layout checks"))?;
    std::io::Write::write_all(
        &mut child.stdin.take().context("compiler stdin")?,
        source.as_bytes(),
    )?;
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success(),
        "{compiler}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn cxx_matches_rust_layout() -> Result<()> {
    let root = crate::gen_api::workspace_root()?;
    let header = root.join(crate::gen_native::HEADER);
    check(
        header.parent().context("C include directory")?,
        "c++",
        "c++",
        "c++17",
    )
}
