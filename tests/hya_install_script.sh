#!/usr/bin/env bash
# Contract tests for the curl-pipe release installer (`scripts/hya-install.sh`)
# that installs unified `v<version>` releases (`hya-<version>-<target>.tar.gz`).
set -Eeuo pipefail

root="$(cd "$(dirname "$0")/.." && pwd -P)"
installer="$root/scripts/hya-install.sh"
scratch="$(mktemp -d "${TMPDIR:-/tmp}/hya-install-test.XXXXXX")"
trap 'rm -rf "${scratch:?}"' EXIT
target=x86_64-unknown-linux-gnu
releases="$scratch/releases"
prefix="$scratch/prefix"
export profile_log="$scratch/profile.log"
unset HYA_PROFILE HYA_BARE HYA_REGISTRY_URL HYA_INSTALL_SKIP_PROFILE
mkdir -p "$releases"

fail() { printf 'hya installer contract: %s\n' "$*" >&2; exit 1; }
sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$@"; else shasum -a 256 "$@"; fi
}

make_release() {
  local version=$1 reported=${2:-$1} corrupt=${3:-0} frontend_reported=${4:-$1}
  local package="hya-${version}-${target}" archive="$releases/hya-${version}-${target}.tar.gz"
  rm -rf "${scratch:?}/$package"
  mkdir -p \
    "$scratch/$package/bin" \
    "$scratch/$package/lib/hya/bin" \
    "$scratch/$package/lib/hya/bun-adapter/src" \
    "$scratch/$package/lib/hya/code-mode" \
    "$scratch/$package/lib/hya/tui/src" \
    "$scratch/$package/lib/hya/tui/node_modules" \
    "$scratch/$package/lib/hya/tui-web/src" \
    "$scratch/$package/lib/hya/tui-web/web" \
    "$scratch/$package/lib/hya/tui-web/node_modules" \
    "$scratch/$package/lib/hya/tui-sdk/src"
  cat >"$scratch/$package/bin/hya" <<EOF
#!/bin/sh
case "\${1:-}" in
  --version) printf 'hya %s\\n' '$reported' ;;
  bundle)
    printf '%s\\n' "\$0" "\$@" >"\$profile_log"
    exit "\${PROFILE_STATUS:-0}"
    ;;
  serve) exit 1 ;;
  *) printf 'hya\\n' ;;
esac
EOF
  chmod 755 "$scratch/$package/bin/hya"
  cat >"$scratch/$package/bin/hya-migration" <<EOF
#!/bin/sh
case "\${1:-}" in
  --version) printf 'hya-migration %s\\n' '$reported' ;;
  *) printf 'hya-migration\\n' ;;
esac
EOF
  chmod 755 "$scratch/$package/bin/hya-migration"
  cat >"$scratch/$package/lib/hya/bin/bun" <<EOF
#!/bin/sh
if [ "\${1:-}" = --version ]; then printf '1.4.2\\n'; else printf 'bun\\n'; fi
EOF
  chmod 755 "$scratch/$package/lib/hya/bin/bun"
  printf '%s\n' backend >"$scratch/$package/lib/hya/bun-adapter/src/main.ts"
  printf '%s\n' '{"name":"@hya/code-mode"}' >"$scratch/$package/lib/hya/code-mode/package.json"
  printf '%s\n' code-mode >"$scratch/$package/lib/hya/code-mode/runtime.ts"
  if [[ ${5:-0} == 1 ]]; then
    mkdir -p "$scratch/$package/lib/hya/claude-adapter/src"
    printf '%s\n' claude >"$scratch/$package/lib/hya/claude-adapter/src/main.ts"
  fi
  printf 'export const frontendVersion = "%s"\n' "$frontend_reported" >"$scratch/$package/lib/hya/tui/frontend-version.ts"
  printf '%s\n' tui >"$scratch/$package/lib/hya/tui/src/main.ts"
  printf '%s\n' web >"$scratch/$package/lib/hya/tui-web/src/main.ts"
  printf '%s\n' sdk >"$scratch/$package/lib/hya/tui-sdk/src/main.ts"
  printf '%s\n' '<html></html>' >"$scratch/$package/lib/hya/tui-web/web/index.html"
  if [[ ${6:-0} != 1 ]]; then
    mkdir -p "$scratch/$package/bundles"
    printf '%s\n' "$version" >"$scratch/$package/bundles/hya-coding-extras.hyabundle"
  fi
  tar -czf "$archive" -C "$scratch" "$package"
  mkdir -p "$releases/download/v$version"
  cp "$archive" "$releases/download/v$version/"
  (cd "$releases/download/v$version" && sha256 "./$(basename "$archive")" > SHA256SUMS)
  if [[ "$corrupt" == 1 ]]; then printf '%s\n' corrupt >>"$releases/download/v$version/$(basename "$archive")"; fi
}

publish_latest() {
  local version=$1
  mkdir -p "$releases/latest/download"
  cp "$releases/download/v$version/SHA256SUMS" "$releases/latest/download/SHA256SUMS"
}

install_into() {
  local dest=$1
  shift
  env HYA_RELEASES_URL="file://$releases" HYA_TARGET="$target" HOME="$scratch/home" \
    sh "$installer" --prefix "$dest" "$@"
}

frontend_version_of() { awk -F '"' '/frontendVersion =/ { print $2; exit }' "$1/lib/hya/tui/frontend-version.ts"; }

assert_profile() {
  local dest=$1 profile=$2
  shift 2
  if [[ $# -eq 0 ]]; then
    set -- --require-official -y
  else
    set -- -y "$@"
  fi
  diff -u <(printf '%s\n' "$dest/bin/hya" bundle install --profile "$profile" "$@") "$profile_log" ||
    fail 'profile invocation differs from expected arguments'
}

# Unified install places binary, bundles, Bun, adapter, TUI, WebUI, and TUI SDK while preserving foreign files.
make_release 9.9.1
publish_latest 9.9.1
mkdir -p "$prefix/lib/hya/claude-adapter" "$prefix/bundles"
printf keep >"$prefix/lib/hya/claude-adapter/marker"
printf mine >"$prefix/bundles/my-own.hyabundle"
out="$(install_into "$prefix" 2>&1)" || fail "unified install failed: $out"
assert_profile "$prefix" default
[[ "$("$prefix/bin/hya" --version)" == 'hya 9.9.1' ]] || fail 'version mismatch'
[[ "$("$prefix/bin/hya-migration" --version)" == 'hya-migration 9.9.1' ]] || fail 'hya-migration version mismatch'
[[ "$(frontend_version_of "$prefix")" == '9.9.1' ]] || fail 'frontend version mismatch'
[[ -x "$prefix/lib/hya/bin/bun" ]] || fail 'missing packaged Bun'
[[ -f "$prefix/lib/hya/bun-adapter/src/main.ts" && -f "$prefix/lib/hya/code-mode/runtime.ts" && -f "$prefix/lib/hya/tui/src/main.ts" && -f "$prefix/lib/hya/tui-web/src/main.ts" && -f "$prefix/lib/hya/tui-sdk/src/main.ts" ]] || fail 'missing runtime payload'
[[ "$(cat "$prefix/lib/hya/claude-adapter/marker")" == keep ]] || fail 'foreign lib entry changed'
[[ "$(cat "$prefix/bundles/my-own.hyabundle")" == mine ]] || fail 'foreign bundle changed'

# Releases that contain the Claude adapter install it as part of the payload.
# Older archives above still install and preserve an existing adapter.
make_release 9.9.5 9.9.5 0 9.9.5 1
out="$(install_into "$scratch/with-claude" --version 9.9.5 2>&1)" || fail "Claude adapter install failed: $out"
[[ $(<"$scratch/with-claude/lib/hya/claude-adapter/src/main.ts") == claude ]] || fail 'missing release Claude adapter'

# Reinstall is a no-op; --force replaces the payload.
touch "$prefix/lib/hya/bun-adapter/untouched"
: >"$profile_log"
out="$(install_into "$prefix" 2>&1)" || fail "repeat install failed: $out"
grep -q 'hya 9.9.1 is already installed' <<<"$out" || fail "no-op was not reported: $out"
[[ -e "$prefix/lib/hya/bun-adapter/untouched" ]] || fail 'no-op replaced files'
[[ ! -s "$profile_log" ]] || fail 'no-op ran profile installation'
out="$(install_into "$prefix" --force 2>&1)" || fail "force install failed: $out"
[[ ! -e "$prefix/lib/hya/bun-adapter/untouched" ]] || fail 'force did not replace files'
assert_profile "$prefix" default

# Checksum failure must not touch the installed release.
make_release 9.9.2 9.9.2 1
if out="$(install_into "$prefix" --version 9.9.2 2>&1)"; then fail 'corrupt release installed'; fi
grep -qi checksum <<<"$out" || fail "checksum error is unclear: $out"
[[ "$("$prefix/bin/hya" --version)" == 'hya 9.9.1' ]] || fail 'checksum failure changed installation'

# A release whose binary or frontend reports the wrong version is rolled back.
make_release 9.9.3 0.0.1
if out="$(install_into "$prefix" --version v9.9.3 2>&1)"; then fail 'misreporting binary installed'; fi
grep -q 'restored the previous installation' <<<"$out" || fail "rollback was not reported: $out"
[[ "$("$prefix/bin/hya" --version)" == 'hya 9.9.1' ]] || fail 'rollback did not restore hya'
[[ "$("$prefix/bin/hya-migration" --version)" == 'hya-migration 9.9.1' ]] || fail 'rollback did not restore hya-migration'
[[ "$(cat "$prefix/bundles/hya-coding-extras.hyabundle")" == 9.9.1 ]] || fail 'rollback did not restore bundles'

make_release 9.9.4 9.9.4 0 0.0.2
if out="$(install_into "$prefix" --version 9.9.4 2>&1)"; then fail 'misreporting frontend installed'; fi
grep -q 'restored the previous installation' <<<"$out" || fail "frontend rollback was not reported: $out"
[[ "$("$prefix/bin/hya" --version)" == 'hya 9.9.1' ]] || fail 'frontend rollback did not restore hya'
[[ "$(frontend_version_of "$prefix")" == '9.9.1' ]] || fail 'frontend rollback did not restore frontend'

# Pre-release versions (`vx.x.x-dev.x` and `x.x.x-dev.x`) install when pinned with --version, while latest stays stable.
make_release 9.10.0-dev.1
out="$(install_into "$scratch/prerelease" --version v9.10.0-dev.1 2>&1)" || fail "prerelease install failed: $out"
[[ "$("$scratch/prerelease/bin/hya" --version)" == 'hya 9.10.0-dev.1' ]] || fail 'prerelease version mismatch'
[[ "$(frontend_version_of "$scratch/prerelease")" == '9.10.0-dev.1' ]] || fail 'prerelease frontend mismatch'

# Retired split flags, unknown versions, and unknown targets fail without changes.
if out="$(install_into "$prefix" --backend-only 2>&1)"; then fail 'retired --backend-only accepted'; fi
if out="$(install_into "$prefix" --tui-only 2>&1)"; then fail 'retired --tui-only accepted'; fi
if out="$(install_into "$prefix" --version 1.0.0 2>&1)"; then fail 'unknown version installed'; fi
grep -q 1.0.0 <<<"$out" || fail 'unknown version error omitted version'
if out="$(env HYA_RELEASES_URL="file://$releases" HYA_TARGET=riscv64gc-unknown-linux-gnu \
  sh "$installer" --prefix "$prefix" 2>&1)"; then fail 'unknown target installed'; fi
grep -q riscv64gc-unknown-linux-gnu <<<"$out" || fail 'unknown target error omitted target'
[[ "$("$prefix/bin/hya" --version)" == 'hya 9.9.1' ]] || fail 'failed installs changed installation'

: >"$profile_log"
out="$(HYA_PROFILE=providers install_into "$scratch/bare" --bare 2>&1)" || fail "bare install failed: $out"
[[ ! -e "$scratch/bare/bundles" ]] || fail 'bare created a bundles directory'
out="$(HYA_BARE=1 install_into "$scratch/bare-env" 2>&1)" || fail "HYA_BARE install failed: $out"
out="$(HYA_INSTALL_SKIP_PROFILE=1 install_into "$scratch/update" 2>&1)" || fail "update install failed: $out"
[[ -f "$scratch/update/bundles/hya-coding-extras.hyabundle" ]] || fail 'update lost archive bundle'
[[ ! -s "$profile_log" ]] || fail 'profile installation ran with an opt-out'
if out="$(install_into "$scratch/conflict" --bare --profile default 2>&1)"; then fail 'conflicting flags accepted'; fi
grep -q -- '--bare cannot be combined with --profile' <<<"$out" || fail "unclear conflict error: $out"

out="$(HYA_PROFILE=providers HYA_REGISTRY_URL=file:///mirror install_into "$scratch/profile-env" 2>&1)" ||
  fail "profile and registry environment install failed: $out"
assert_profile "$scratch/profile-env" providers --registry file:///mirror
out="$(HYA_PROFILE=providers HYA_REGISTRY_URL=file:///other HYA_BARE=1 \
  install_into "$scratch/profile-flags" --profile minimal --registry file:///mirror 2>&1)" ||
  fail "profile and registry flags install failed: $out"
assert_profile "$scratch/profile-flags" minimal --registry file:///mirror

make_release 9.9.6 9.9.6 0 9.9.6 0 1
(
  cd "$releases/download/v9.9.6"
  sdk="hya-abi-sdk-v2-123456789abcdef0-$target.tar.gz"
  printf 'sdk\n' >"$sdk"
  sha256 "./$sdk" >>SHA256SUMS
)
publish_latest 9.9.6
out="$(install_into "$scratch/slim" --profile=tui --registry='file:///my mirror' 2>&1)" ||
  fail "slim archive install failed: $out"
assert_profile "$scratch/slim" tui --registry 'file:///my mirror'
[[ "$("$scratch/slim/bin/hya" --version)" == 'hya 9.9.6' ]] || fail 'slim archive version mismatch'
[[ ! -e "$scratch/slim/bundles" ]] || fail 'slim install created a bundles directory'

make_release 9.9.7 0.0.1 0 9.9.7 0 1
: >"$profile_log"
if out="$(install_into "$prefix" --version 9.9.7 2>&1)"; then fail 'misreporting slim archive installed'; fi
grep -q 'restored the previous installation' <<<"$out" || fail "slim rollback was not reported: $out"
[[ "$("$prefix/bin/hya" --version)" == 'hya 9.9.1' ]] || fail 'slim rollback did not restore hya'
[[ "$(cat "$prefix/bundles/hya-coding-extras.hyabundle")" == 9.9.1 ]] || fail 'slim rollback did not restore bundles'
[[ ! -s "$profile_log" ]] || fail 'slim rollback ran profile installation'

if out="$(PROFILE_STATUS=1 install_into "$prefix" --version 9.9.6 --registry 'file:///mirror/$release' 2>&1)"; then
  fail 'bundle installation failure returned success'
fi
grep -Fq "Hya core is installed at $prefix/bin/hya" <<<"$out" || fail "missing installed core notice: $out"
grep -Fq "\"$prefix/bin/hya\""' bundle install --profile "default" -y --registry "file:///mirror/\$release"' <<<"$out" ||
  fail "missing profile retry command: $out"
grep -Fq -- '--force --bare' <<<"$out" || fail "missing bare recovery: $out"
grep -Fq 'HYA_REGISTRY_URL=file:///path/to/mirror' <<<"$out" || fail "missing mirror recovery: $out"
[[ "$("$prefix/bin/hya" --version)" == 'hya 9.9.6' ]] || fail 'profile failure rolled back verified core'
[[ "$(cat "$prefix/bundles/my-own.hyabundle")" == mine ]] || fail 'slim archive removed a foreign bundle'

printf 'hya installer contract: ok\n'
