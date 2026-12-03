//! Integration tests for `hya-backend`, built as one binary; each module covers one area.

mod bare_launch;
mod bare_runtime;
mod bridge_cli;
mod bundle_api;
mod bundle_cli;
mod common;
mod compat_agent_cli;
mod config_cli;
mod db_ownership;
mod db_writers;
mod installed_cli;
mod loop_cli;
mod lsp_runtime;
mod permissions_cli;
mod profiles;
mod provider_cli;
mod proxy_cli;
mod relay_doctor;
mod serve_daemon;
mod serve_grpc;
mod serve_lock;
mod serve_relay;
mod sessions_cli;
mod workflow_cli;

#[test]
fn abi_info_reports_the_running_binary_identity() -> anyhow::Result<()> {
    let hya = common::hya_bin();
    let output = std::process::Command::new(&hya)
        .args(["abi", "info", "--json"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let info: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(info["hya_version"], hya_version::VERSION);
    assert_eq!(info["target"], hya_runtime_abi::TARGET_TRIPLE);
    assert_eq!(info["rustc"], hya_runtime_abi::RUSTC_VERSION);
    assert_eq!(info["abi_version"], hya_runtime_abi::ABI_VERSION_V2);
    assert_eq!(info["abi_major"], hya_tool_loader::ABI_VERSION_V3);
    for &(interface, id, revision) in hya_tool_loader::ABI_V3_REVISIONS {
        assert_eq!(info["interfaces"][interface], id);
        assert_eq!(info["revisions"][interface], revision);
    }
    assert_eq!(info["abi_digest"], hya_runtime_abi::abi_digest_v2_hex());
    assert_eq!(info["abi_id"], hya_runtime_abi::abi_id_v2());

    let output = std::process::Command::new(&hya)
        .args(["abi", "info"])
        .output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout
            .lines()
            .any(|line| line == format!("abi_id={}", hya_runtime_abi::abi_id_v2()))
    );
    Ok(())
}
