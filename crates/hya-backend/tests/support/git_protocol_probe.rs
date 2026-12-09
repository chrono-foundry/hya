//! Observe host Git's transport policy with lazy-fetch suppression disabled.

use std::future::Future;
use std::os::unix::fs::PermissionsExt;

#[allow(clippy::expect_used, clippy::unwrap_used)]
pub async fn check(test_path: &str, exercise: impl Future<Output = ()>) {
    if std::env::var_os("HYA_TEST_GIT_PROTOCOL_LOG").is_some() {
        exercise.await;
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let shim = dir.path().join("git");
    let log = dir.path().join("protocols");
    std::fs::write(
        &shim,
        r#"#!/bin/sh
unset GIT_NO_LAZY_FETCH
if [ "$1" = "-c" ] && [ "$2" = "core.fsmonitor=false" ]; then
    printf '%s\n' "${GIT_ALLOW_PROTOCOL-<unset>}" >> "$HYA_TEST_GIT_PROTOCOL_LOG"
fi
PATH="$HYA_TEST_ORIGINAL_GIT_PATH"
exec git "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let original_path = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(
        std::iter::once(dir.path().to_path_buf()).chain(std::env::split_paths(&original_path)),
    )
    .unwrap();
    let (_, test_name) = test_path.split_once("::").unwrap();
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture"])
        .env("PATH", path)
        .env("HYA_TEST_ORIGINAL_GIT_PATH", original_path)
        .env("HYA_TEST_GIT_PROTOCOL_LOG", &log)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{test_name} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let protocols = std::fs::read_to_string(log).expect("host Git did not reach the wrapper");
    assert!(
        !protocols.is_empty() && protocols.lines().all(|value| value == "!"),
        "expected Git's transport allowlist to be \"!\", got {protocols:?}",
    );
}
