#!/usr/bin/env bash
# Run the Native ABI v3 peers from the repository root.
set -euo pipefail

mode=${1:-}
if [[ $# -gt 1 || ( -n "$mode" && $mode != --cross-compiler && $mode != --fetch-deps ) ]]; then
  echo "usage: bash .github/scripts/abi-v3-matrix.sh [--cross-compiler|--fetch-deps]" >&2
  exit 2
fi

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
export CARGO_INCREMENTAL=0
export CARGO_PROFILE_DEV_DEBUG=0
matrix="$CARGO_TARGET_DIR/abi-v3-matrix"
seed="$PWD/crates/hya-backend/tests/fixtures/abi-v3.0"
current="$PWD/crates/hya-backend/tests/fixtures/conformance.c"
header="$PWD/crates/hya-native-v3-wire/include"
pinned="$(awk -F '"' '/^channel =/{print $2; exit}' rust-toolchain.toml)"
msrv="1.91.0"
case "$(uname -s)" in
  Linux) lib=so ;;
  Darwin) lib=dylib ;;
  *) echo "Native ABI v3 matrix requires Linux or macOS" >&2; exit 2 ;;
esac
mkdir -p "$matrix/seed/wire" "$matrix/current"

compile_c() {
  local source=$1 include=$2 output=$3
  shift 3
  cc -std=c11 -Wall -Wextra -Werror -shared -fPIC -pthread \
    -I "$include" "$@" "$source" -o "$output"
}

run() {
  printf '\n+ %s\n' "$*"
  "$@"
}

expect_failure() {
  local diagnostic=$1 output status=0
  shift
  printf '\n+ %s (expect rejection)\n' "$*"
  output="$("$@" 2>&1)" || status=$?
  printf '%s\n' "$output"
  [[ $status -eq 1 && $output == *"$diagnostic"* ]]
}

# The seed uses its own locked dependency graph and v3.0 C and Rust declarations.
# Share Cargo's build cache, then keep copies of the resulting peers for all runs.
cp "$seed/Cargo.toml.in" "$matrix/seed/Cargo.toml"
cp "$seed/Cargo.lock" "$seed/conformance.rs" "$matrix/seed/"
tar -xJf "$seed/wire-source.tar.xz" -C "$matrix/seed/wire"
if [[ $mode == --fetch-deps ]]; then
  target="$(rustc "+$pinned" -vV | awk '/^host: /{print $2}')"
  run cargo "+$pinned" fetch --locked --target "$target"
  run cargo "+$pinned" fetch --locked --target "$target" --manifest-path "$matrix/seed/Cargo.toml"
  exit
fi
run cargo "+$pinned" build --locked --manifest-path "$matrix/seed/Cargo.toml"
cp "$CARGO_TARGET_DIR/debug/libhya_v3_0_conformance.$lib" "$matrix/seed/rust.$lib"
compile_c "$seed/conformance.c" "$seed" "$matrix/seed/c.$lib"
compile_c "$current" "$header" "$matrix/current/c.$lib"

run cargo "+$pinned" build --locked -p hya-backend --bin hya-abi-v3-conformance --example conformance_v3
cp "$CARGO_TARGET_DIR/debug/hya-abi-v3-conformance" "$matrix/current/host"
cp "$CARGO_TARGET_DIR/debug/examples/libconformance_v3.$lib" "$matrix/current/rust.$lib"
host="$matrix/current/host"
for peer in "$matrix/"{seed,current}/{c,rust}."$lib"; do
  run "$host" "$peer"
  run "$host" --host-profile additive "$peer"
done
for peer in "$matrix/current/"{c,rust}."$lib"; do
  run "$host" --host-profile v3.0-prefix "$peer"
  expect_failure "SessionStore revision 1 unavailable (host revision None" \
    "$host" --host-profile missing-required "$peer"
done

compile_c "$current" "$header" "$matrix/missing-call.$lib" -DCONFORMANCE_FAULT=MISSING_CALL
expect_failure "bundle table is missing a required conformance callback" "$host" "$matrix/missing-call.$lib"
compile_c "$current" "$header" "$matrix/requires-revision-2.$lib" -DCONFORMANCE_SESSION_MIN_REVISION=2
expect_failure "SessionStore revision 2 unavailable (host revision Some(1)" \
  "$host" --host-profile v3.0-prefix "$matrix/requires-revision-2.$lib"
run "$host" --host-profile additive "$matrix/requires-revision-2.$lib"

if [[ $mode == --cross-compiler ]]; then
  # The workspace pins nightly with -Zthreads; stable rejects -Z flags.
  run env RUSTFLAGS="${RUSTFLAGS//-Zthreads=8/}" cargo "+$msrv" build --locked -p hya-backend --bin hya-abi-v3-conformance --example conformance_v3
  cp "$CARGO_TARGET_DIR/debug/hya-abi-v3-conformance" "$matrix/host-msrv"
  cp "$CARGO_TARGET_DIR/debug/examples/libconformance_v3.$lib" "$matrix/rust-msrv.$lib"
  run "$host" "$matrix/rust-msrv.$lib"
  run "$matrix/host-msrv" "$matrix/current/rust.$lib"
fi
