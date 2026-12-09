#!/usr/bin/env bash
# Single-pass workspace Clippy wrapper for Cargo (`RUSTC_WORKSPACE_WRAPPER`).
#
# Cargo invokes `$WRAPPER /path/to/rustc <args...>`.
# For workspace crates whose `src/` is compiled twice in `build-bin` (once as a
# normal target and once with `--test` for unit tests), the `--test` pass
# compiles and lints both production items and `#[cfg(test)]` modules, while
# plain `rustc` with `-D warnings` still checks the non-`--test` pass.
set -euo pipefail

rustc_bin="$1"
shift

has_test=0
crate_name=""
prev=""
for arg in "$@"; do
  if [[ "$prev" == "--crate-name" ]]; then
    crate_name="$arg"
  fi
  if [[ "$arg" == "--test" ]]; then
    has_test=1
  fi
  prev="$arg"
done

if [[ "$has_test" -eq 0 ]]; then
  case "$crate_name" in
    hya_backend|hya_abi_v3_conformance|hya_e2e|xtask)
      exec "$rustc_bin" "$@"
      ;;
  esac
fi

clippy_bin="${HYA_CLIPPY_DRIVER:-${rustc_bin%rustc}clippy-driver}"
exec "$clippy_bin" "$rustc_bin" "$@"
