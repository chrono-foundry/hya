#!/usr/bin/env bash
# Disposable Cargo fixture; no network and no GitHub cache writes.
set -euo pipefail
script="$(git rev-parse --show-toplevel)/.github/scripts/workspace_cache.py"
export TMPDIR="${TMPDIR:-${RUNNER_TEMP:-/tmp}}"
lab=$(mktemp -d "${TMPDIR%/}/hya-workspace-cache.XXXXXXXX")
trap 'rm -rf -- "$lab"' EXIT
mkdir -p "$lab/src" "$lab/tmp"
# Leaving the checkout loses rust-toolchain.toml. Keep setup-rust's selection.
repo_cargo=$(rustup which cargo)
active=$(rustup show active-toolchain)
export RUSTUP_TOOLCHAIN="${active%% *}"
cd "$lab/src"
test "$(rustup which cargo)" = "$repo_cargo"
export RUNNER_TEMP="$lab/tmp" GITHUB_OUTPUT="$lab/output" CARGO_TARGET_DIR="$PWD/target"
export CARGO_INCREMENTAL=0 CARGO_TERM_COLOR=never GITHUB_REF=refs/heads/main
export WORKSPACE_CACHE_COMPAT
WORKSPACE_CACHE_COMPAT=$(printf '%064d' 1)
export MATCHED_KEY= WORKSPACE_CACHE_PUBLISH=true
unset RUSTC_WORKSPACE_WRAPPER RUSTC_WRAPPER
git init -q -b main
git config user.email ci@example.invalid
git config user.name CI
printf '[workspace]\nmembers=["backend","engine","api","relay-net","tools"]\nresolver="3"\n' > Cargo.toml
for crate in backend engine api relay-net tools; do
  mkdir -p "$crate/src"
  printf '[package]\nname="hya-%s"\nversion="0.1.0"\nedition="2021"\n' "$crate" > "$crate/Cargo.toml"
  echo 'pub fn value() -> u8 { 1 }' > "$crate/src/lib.rs"
done
mkdir -p engine/src/bin
echo 'fn main() {}' > engine/src/bin/xtask.rs
mkdir -p proto/hya/v2/sub proto/hya/relay/v1
echo 2 > proto/hya/v2/sub/a.proto
echo 3 > proto/hya/relay/v1/a.proto
for item in 'api v2' 'relay-net relay/v1'; do
  read -r crate proto <<< "$item"
  cat > "$crate/build.rs" <<EOF
use std::{fs, path::Path};

fn total(path: &Path) -> u8 {
    fs::read_dir(path).unwrap().map(|entry| {
        let path = entry.unwrap().path();
        if path.is_dir() {
            total(&path)
        } else {
            fs::read_to_string(path).unwrap().trim().parse::<u8>().unwrap()
        }
    }).sum()
}

fn main() {
    let path = Path::new("../proto/hya/$proto");
    println!("cargo:rerun-if-changed={}", path.display());
    println!("cargo:rustc-env=PROTO_TOTAL={}", total(path));
}
EOF
  echo 'pub fn value() -> u8 { env!("PROTO_TOTAL").parse().unwrap() }' > "$crate/src/lib.rs"
done
cat >> backend/Cargo.toml <<'EOF'
[[bin]]
name="hya"
path="src/main.rs"
[dependencies]
hya-engine={path="../engine"}
hya-api={path="../api"}
hya-relay-net={path="../relay-net"}
hya-tools={path="../tools"}
EOF
echo 'fn main() { println!("{}", hya_api::value()+hya_relay_net::value()+hya_engine::value()+hya_tools::value()); }' > backend/src/main.rs
echo /target > .gitignore
cargo generate-lockfile --offline
git add .
git commit -qm 'test: seed main'
build() {
  python3 "$script" clear-outputs
  cargo build --offline --locked --workspace --bins --lib 2>&1 | tee "$lab/build.log"
  cargo test --offline --locked --no-run -p hya-backend --lib 2>&1 | tee -a "$lab/build.log"
  cargo test --offline --locked --no-run --workspace 2>&1 | tee -a "$lab/build.log"
}
prepare() {
  : > "$GITHUB_OUTPUT"
  python3 "$script" prepare
  grep -qx "registry_only=$1" "$GITHUB_OUTPUT"
  grep -qx "publish=$WORKSPACE_CACHE_PUBLISH" "$GITHUB_OUTPUT"
}
cache="$RUNNER_TEMP/hya-workspace"
save() {
  python3 "$script" snapshot
  test "$(target/debug/hya)" = "$1"
  test -x target/debug/xtask
  # Exercise the compressed cap without making CI generate a large archive.
  python3 -B - "$script" "$cache" <<'PYTHON'
from pathlib import Path
import runpy
import sys

check_budget = runpy.run_path(sys.argv[1])["check_budget"]
try:
    check_budget(Path(sys.argv[2]), limit=1)
except RuntimeError as error:
    assert "exceeds compressed budget" in str(error)
else:
    raise AssertionError("oversize snapshot accepted")
PYTHON
  test -f "$cache/debug/libhya_engine.rlib"
  test ! -e "$cache/debug/hya"
  test ! -e "$cache/debug/libhya_backend.rlib"
  tar --format=posix -cf "$lab/cache.tar" -C "$RUNNER_TEMP" hya-workspace
  rm -r -- "$cache" target
}
restore() {
  if [[ -d target ]]; then rm -r -- target; fi
  tar -xf "$lab/cache.tar" -C "$RUNNER_TEMP"
  git ls-files -z | xargs -0 touch
  find proto -type d -exec touch {} +
  export MATCHED_KEY=fixture
}
assert_compiled() { grep -q "Compiling hya-$1 " "$lab/build.log"; }
assert_fresh() { ! grep -q "Compiling hya-$1 " "$lab/build.log"; }

# Main miss refreshes compiled dependencies; no workspace timestamps restored.
prepare false
build
test "$(target/debug/hya)" = 7
save 7
# A second main uses the previous snapshot, rebuilds tools/backend, and republishes.
echo 'pub fn value() -> u8 { 2 }' > tools/src/lib.rs
git commit -qam 'test: change tools only'
restore
prepare true
build
assert_compiled tools
assert_compiled backend
assert_fresh api
assert_fresh relay-net
assert_fresh engine
test "$(target/debug/hya)" = 8
save 8
# PR fallback and a restored but incompatible cache both keep the dependency path.
export GITHUB_REF=refs/pull/1/merge MATCHED_KEY= WORKSPACE_CACHE_PUBLISH=false
prepare false
test ! -e target
restore
WORKSPACE_CACHE_COMPAT=$(printf '%064d' 2) prepare false
test ! -e target
# A tools-only PR changes the lockfile too. Cargo must reuse both proto crates.
sed 's/version="0.1.0"/version="0.2.0"/' tools/Cargo.toml > tools/new
mv tools/new tools/Cargo.toml
cargo generate-lockfile --offline
git commit -qam 'test: bump tools in the lockfile'
restore
prepare true
build
assert_compiled tools
assert_compiled backend
assert_fresh api
assert_fresh relay-net
test "$(target/debug/hya)" = 8
test ! -e "$RUNNER_TEMP/.hya-mtime.json"
# Change, then add, then delete a nested proto; unrelated relay stays fresh.
echo 4 > proto/hya/v2/sub/a.proto
git commit -qam 'test: modify a proto'
restore
prepare true
build
assert_compiled api
assert_fresh relay-net
test "$(target/debug/hya)" = 10
echo 1 > proto/hya/v2/sub/b.proto
git add proto
git commit -qm 'test: add a proto'
restore
prepare true
build
assert_compiled api
assert_fresh relay-net
test "$(target/debug/hya)" = 11
git rm -q proto/hya/relay/v1/a.proto
git commit -qm 'test: delete relay proto'
mkdir -p proto/hya/relay/v1
restore
prepare true
build
assert_compiled api
assert_compiled relay-net
test "$(target/debug/hya)" = 8
# --bins skips a target whose required feature is off, even on a successful build.
cat >> engine/Cargo.toml <<'EOF'
[features]
cli=[]
[[bin]]
name="xtask"
required-features=["cli"]
EOF
git commit -qam 'test: gate xtask behind a disabled feature'
restore
prepare true
test -x target/debug/xtask
build
CARGO_TARGET_DIR="$lab/cold" build
test ! -e "$lab/cold/debug/xtask"
test ! -e target/debug/xtask
cargo build --offline --locked --workspace --bins --features hya-engine/cli
test -x target/debug/xtask
echo 'PASS: cold main and PR, incompatible cache, second main publish, tools-only PR with lockfile change, proto modify/add/delete, and feature-gated xtask'
