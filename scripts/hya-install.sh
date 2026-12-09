#!/bin/sh
# hya release installer: download, verify SHA256SUMS, install into one prefix,
# and install the selected bundle profile. Flags override HYA_* env vars.
set -eu

repo=${HYA_REPO:-chrono-foundry/hya}
releases=${HYA_RELEASES_URL:-https://github.com/$repo/releases}; releases=${releases%/}
version=${HYA_VERSION:-}; prefix=${HYA_INSTALL_DIR:-}
force=0; bare=0; profile_explicit=0
profile=${HYA_PROFILE:-default}; registry_url=${HYA_REGISTRY_URL:-}

usage() {
  cat <<'USAGE'
Usage: install.sh [--version VERSION] [--prefix DIR] [--force]
                  [--bare | --profile NAME] [--registry URL]

Install hya and its runtimes from a release, then install a bundle profile.
  --version VERSION  release to install (`0.47.0`, `v0.47.0`, or prerelease; default: latest)
  --prefix DIR       install into DIR/bin and DIR/lib/hya (default: $HOME/.local)
  --force            reinstall even when this version is already installed
  --bare             install core only (also HYA_BARE=1)
  --profile NAME     distribution profile (HYA_PROFILE; default: default)
  --registry URL     registry or file:// mirror (HYA_REGISTRY_URL)
  -h, --help         show this help
HYA_INSTALL_SKIP_PROFILE=1 skips registry installation for hya update.
HYA_SHA256SUMS_FILE names a local, already verified SHA256SUMS to use instead of
downloading it (hya update passes the Sigstore-verified file).
HYA_BUN_PATH and HYA_BUN_RELEASES_URL override pinned Bun 1.4.2 provisioning.
HYA_OPENTUI_PATH and HYA_OPENTUI_TARBALL_URL override pinned @opentui/core 0.5.12 provisioning.
USAGE
}

say() { printf '%s\n' "$*"; }
die() { printf 'hya-install: %s\n' "$*" >&2; exit 1; }
shell_quote() { printf '%s\n' "$1" | sed 's/[\\`"$]/\\&/g; 1s/^/"/; $s/$/"/'; }

while [ $# -gt 0 ]; do
  case $1 in
    --version) [ $# -ge 2 ] || die "--version needs a value"; version=$2; shift 2 ;;
    --version=*) version=${1#--version=}; shift ;;
    --prefix) [ $# -ge 2 ] || die "--prefix needs a value"; prefix=$2; shift 2 ;;
    --prefix=*) prefix=${1#--prefix=}; shift ;;
    --force) force=1; shift ;;
    --bare) bare=1; shift ;;
    --profile) [ $# -ge 2 ] || die "--profile needs a value"; profile=$2; profile_explicit=1; shift 2 ;;
    --profile=*) profile=${1#--profile=}; profile_explicit=1; shift ;;
    --registry) [ $# -ge 2 ] || die "--registry needs a value"; registry_url=$2; shift 2 ;;
    --registry=*) registry_url=${1#--registry=}; shift ;;
    -h | --help) usage; exit 0 ;;
    *) usage >&2; die "unknown argument: $1" ;;
  esac
done

if [ "$profile_explicit" -eq 1 ]; then
  [ "$bare" -eq 0 ] || die "--bare cannot be combined with --profile"
  [ -n "$profile" ] || die "--profile needs a value"
elif [ "${HYA_BARE:-0}" = 1 ]; then
  bare=1
fi

version=${version#v}
[ -n "$prefix" ] || prefix=${HOME:?HOME is not set; pass --prefix}/.local
prefix=${prefix%/}
[ -n "$prefix" ] || die "the install prefix cannot be /"

detect_target() {
  [ -z "${HYA_TARGET:-}" ] || { printf '%s\n' "$HYA_TARGET"; return; }
  os=$(uname -s); arch=$(uname -m)
  case $os in
    Linux)
      case $arch in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) die "no hya release for Linux on $arch (x86_64 and aarch64 are published)" ;;
      esac
      ! ldd --version 2>&1 | grep -qi musl || die "hya releases are built for glibc Linux; this system uses musl"
      printf '%s-unknown-linux-gnu\n' "$arch" ;;
    Darwin)
      case $arch in
        arm64 | aarch64) ;;
        x86_64) [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ] || die "no hya release for Intel Macs (Apple silicon is published)" ;;
        *) die "no hya release for macOS on $arch" ;;
      esac
      printf 'aarch64-apple-darwin\n' ;;
    *) die "no hya release for $os (Linux and macOS are published)" ;;
  esac
}

download() {
  if command -v curl >/dev/null 2>&1; then curl -fsSL --retry 3 -o "$2" "$1"
  elif command -v wget >/dev/null 2>&1; then wget -q -O "$2" "$1"
  else die "curl or wget is required"; fi
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then shasum -a 256 "$1" | awk '{print $1}'
  else openssl dgst -sha256 -r "$1" | awk '{print $1}'; fi
}

installed_version() { "$1" --version 2>/dev/null | awk 'NR == 1 { print $NF }'; }
installed_frontend_version() { awk -F '"' '/frontendVersion =/ { print $2; exit }' "$1"; }
bun_version_of() { "$1" --version 2>/dev/null | awk 'NR == 1 { gsub(/\r$/, ""); print $1 }'; }

extract_archive() {
  case $archive_ext in
    tar.xz)
      if ! tar -xJf "$1" -C "$2"; then
        if ! command -v xz >/dev/null 2>&1; then
          die "cannot extract $archive: xz is required for .tar.xz releases (install xz-utils / xz and retry)"
        fi
        die "failed to extract $archive"
      fi ;;
    tar.gz)
      tar -xzf "$1" -C "$2" || die "failed to extract $archive" ;;
    *)
      die "unsupported archive format: $archive" ;;
  esac
}

# BEGIN runtime pins (shipped as lib/hya/runtime-pins.sh in each release)
bun_version=1.4.2
opentui_version=0.5.12

# .github/actions/setup-bun/action.yml pins the same Bun SHA-256 values.
bun_asset_for_target() {
  case $1 in
    x86_64-unknown-linux-gnu)
      if [ -r /proc/cpuinfo ] && grep -qiw avx2 /proc/cpuinfo; then
        bun_zip=bun-linux-x64.zip
        bun_sha256=36368faef7527875d5ffa52e53cd48021741f2a83eb6208a8dd64068d422a913
        bun_entry=bun-linux-x64/bun
      else
        bun_zip=bun-linux-x64-baseline.zip
        bun_sha256=c678040f14fe0440eb839d37cbd0ce4c051a32da72806ac97de6a6aab6bf728f
        bun_entry=bun-linux-x64-baseline/bun
      fi ;;
    aarch64-unknown-linux-gnu)
      bun_zip=bun-linux-aarch64.zip
      bun_sha256=54328bbc2d9c8e0c9f892c544d66c57a83b84139e34909e5ee81758f1ac8fda7
      bun_entry=bun-linux-aarch64/bun ;;
    aarch64-apple-darwin)
      bun_zip=bun-darwin-aarch64.zip
      bun_sha256=90987a3a16d7db556d886ac3d551e7b6d3edf0a1cf43acaed622e8676be1d12f
      bun_entry=bun-darwin-aarch64/bun ;;
    *)
      die "no pinned Bun $bun_version archive for $1" ;;
  esac
}

opentui_asset_for_target() {
  case $1 in
    x86_64-unknown-linux-gnu)
      opentui_pkg=core-linux-x64
      opentui_lib=libopentui.so
      opentui_url=https://registry.npmjs.org/@opentui/core-linux-x64/-/core-linux-x64-$opentui_version.tgz
      opentui_sha256=38cd9b6be7923c076d778849b75a0ae6a82b571469c1187532022050d3f4dceb ;;
    aarch64-unknown-linux-gnu)
      opentui_pkg=core-linux-arm64
      opentui_lib=libopentui.so
      opentui_url=https://registry.npmjs.org/@opentui/core-linux-arm64/-/core-linux-arm64-$opentui_version.tgz
      opentui_sha256=e5b57c58a1278bfc3e3d6d2b450c6ad4fef6dad599e3957ec1daee70d8914ac8 ;;
    aarch64-apple-darwin)
      opentui_pkg=core-darwin-arm64
      opentui_lib=libopentui.dylib
      opentui_url=https://registry.npmjs.org/@opentui/core-darwin-arm64/-/core-darwin-arm64-$opentui_version.tgz
      opentui_sha256=7e84690918ea2c1c45225dcdefd5c0686422c15e9cbdf87bb6a4756b1dd3da70 ;;
    *)
      die "no pinned @opentui/core $opentui_version archive for $1" ;;
  esac
}
# END runtime pins

extract_bun_from_zip() {
  zip_file=$1; dest=$2; entry=$3
  if command -v unzip >/dev/null 2>&1; then
    unzip -p "$zip_file" "$entry" >"$dest" || die "failed to extract $entry from $bun_zip"
  elif command -v python3 >/dev/null 2>&1; then
    rm -rf "$tmp/bun-extract"
    mkdir -p "$tmp/bun-extract"
    python3 -m zipfile -e "$zip_file" "$tmp/bun-extract" || die "failed to extract $bun_zip with python3"
    [ -f "$tmp/bun-extract/$entry" ] || die "$bun_zip has no $entry"
    mv "$tmp/bun-extract/$entry" "$dest"
  elif command -v bsdtar >/dev/null 2>&1; then
    bsdtar -xOf "$zip_file" "$entry" >"$dest" || die "failed to extract $entry from $bun_zip"
  elif tar --version 2>/dev/null | grep -qi bsdtar; then
    tar -xOf "$zip_file" "$entry" >"$dest" || die "failed to extract $entry from $bun_zip"
  else
    die "unzip, python3, or bsdtar is required to extract $bun_zip"
  fi
}

provision_bun() {
  bun_dest=$package_dir/lib/hya/bin/bun
  mkdir -p "$package_dir/lib/hya/bin"
  if [ -x "$prefix/lib/hya/bin/bun" ] && [ "$(bun_version_of "$prefix/lib/hya/bin/bun" || true)" = "$bun_version" ]; then
    cp "$prefix/lib/hya/bin/bun" "$bun_dest"
    chmod 0755 "$bun_dest"
    return
  fi
  if [ -n "${HYA_BUN_PATH:-}" ]; then
    [ -x "$HYA_BUN_PATH" ] || die "HYA_BUN_PATH ($HYA_BUN_PATH) is not executable"
    got_bun=$(bun_version_of "$HYA_BUN_PATH" || true)
    [ "$got_bun" = "$bun_version" ] || die "HYA_BUN_PATH ($HYA_BUN_PATH) reports Bun version '${got_bun:-none}', expected $bun_version"
    cp "$HYA_BUN_PATH" "$bun_dest"
    chmod 0755 "$bun_dest"
    return
  fi
  if [ -n "${HYA_REUSE_BUN_PATH:-}" ] && [ -x "$HYA_REUSE_BUN_PATH" ] && [ "$(bun_version_of "$HYA_REUSE_BUN_PATH" || true)" = "$bun_version" ]; then
    cp "$HYA_REUSE_BUN_PATH" "$bun_dest"
    chmod 0755 "$bun_dest"
    return
  fi
  bun_asset_for_target "$target"
  bun_expected=$bun_sha256
  bun_releases=${HYA_BUN_RELEASES_URL:-https://github.com/oven-sh/bun/releases/download/bun-v$bun_version}; bun_releases=${bun_releases%/}
  if [ -n "${HYA_BUN_RELEASES_URL:-}" ] && [ -n "${HYA_BUN_SHA256:-}" ]; then
    bun_expected=$HYA_BUN_SHA256
  fi
  say "Downloading Bun $bun_version ($bun_zip)"
  download "$bun_releases/$bun_zip" "$tmp/$bun_zip" || die "could not download $bun_releases/$bun_zip"
  bun_actual=$(sha256_of "$tmp/$bun_zip")
  [ "$bun_actual" = "$bun_expected" ] || die "checksum mismatch for $bun_zip: expected $bun_expected, got $bun_actual"
  extract_bun_from_zip "$tmp/$bun_zip" "$bun_dest" "$bun_entry"
  chmod 0755 "$bun_dest"
  got_bun=$(bun_version_of "$bun_dest" || true)
  [ "$got_bun" = "$bun_version" ] || die "extracted $bun_zip reports Bun version '${got_bun:-none}', expected $bun_version"
}

json_version_of() {
  [ -f "$1" ] || return 1
  awk -F '"' '/"version"[[:space:]]*:/ { for (i = 1; i <= NF; i++) if ($i == "version") { print $(i + 2); exit } }' "$1"
}

copy_opentui_from() {
  src_lib=$1; dst_dir=$2
  src_dir=$(dirname "$src_lib")
  mkdir -p "$dst_dir"
  cp "$src_lib" "$dst_dir/$opentui_lib"
  for meta in "$src_dir"/package.json "$src_dir"/LICENSE* "$src_dir"/AUTHORS* "$src_dir"/PATENTS*; do
    [ -f "$meta" ] || continue
    cp "$meta" "$dst_dir/"
  done
  if [ "$(json_version_of "$dst_dir/package.json" || true)" != "$opentui_version" ]; then
    printf '{"name":"@opentui/%s","version":"%s"}\n' "$opentui_pkg" "$opentui_version" >"$dst_dir/package.json"
  fi
}

provision_opentui() {
  opentui_asset_for_target "$target"
  opentui_rel=lib/hya/tui/node_modules/@opentui/$opentui_pkg
  opentui_dest_dir=$package_dir/$opentui_rel
  opentui_dest=$opentui_dest_dir/$opentui_lib
  if [ -f "$opentui_dest" ]; then
    return
  fi
  if [ -f "$prefix/$opentui_rel/$opentui_lib" ] &&
    [ "$(json_version_of "$prefix/$opentui_rel/package.json" || true)" = "$opentui_version" ]; then
    copy_opentui_from "$prefix/$opentui_rel/$opentui_lib" "$opentui_dest_dir"
    return
  fi
  if [ -n "${HYA_OPENTUI_PATH:-}" ]; then
    [ -f "$HYA_OPENTUI_PATH" ] && [ -r "$HYA_OPENTUI_PATH" ] || die "HYA_OPENTUI_PATH ($HYA_OPENTUI_PATH) is not a readable file"
    copy_opentui_from "$HYA_OPENTUI_PATH" "$opentui_dest_dir"
    return
  fi
  if [ -n "${HYA_REUSE_OPENTUI_PATH:-}" ] && [ -f "$HYA_REUSE_OPENTUI_PATH" ] && [ -r "$HYA_REUSE_OPENTUI_PATH" ] &&
    [ "$(json_version_of "$(dirname "$HYA_REUSE_OPENTUI_PATH")/package.json" || true)" = "$opentui_version" ]; then
    copy_opentui_from "$HYA_REUSE_OPENTUI_PATH" "$opentui_dest_dir"
    return
  fi
  opentui_download_url=${HYA_OPENTUI_TARBALL_URL:-$opentui_url}
  opentui_expected=$opentui_sha256
  if [ -n "${HYA_OPENTUI_TARBALL_URL:-}" ] && [ -n "${HYA_OPENTUI_SHA256:-}" ]; then
    opentui_expected=$HYA_OPENTUI_SHA256
  fi
  opentui_tgz=$opentui_pkg-$opentui_version.tgz
  say "Downloading @opentui/$opentui_pkg $opentui_version"
  download "$opentui_download_url" "$tmp/$opentui_tgz" || die "could not download $opentui_download_url"
  opentui_actual=$(sha256_of "$tmp/$opentui_tgz")
  [ "$opentui_actual" = "$opentui_expected" ] || die "checksum mismatch for $opentui_tgz: expected $opentui_expected, got $opentui_actual"
  rm -rf "$tmp/opentui-extract"
  mkdir -p "$tmp/opentui-extract"
  tar -xzf "$tmp/$opentui_tgz" -C "$tmp/opentui-extract" || die "failed to extract $opentui_tgz"
  [ -f "$tmp/opentui-extract/package/$opentui_lib" ] || die "$opentui_tgz has no package/$opentui_lib"
  got_opentui=$(json_version_of "$tmp/opentui-extract/package/package.json" || true)
  [ "$got_opentui" = "$opentui_version" ] || die "$opentui_tgz reports @opentui/$opentui_pkg version '${got_opentui:-none}', expected $opentui_version"
  mkdir -p "$opentui_dest_dir"
  cp "$tmp/opentui-extract/package/$opentui_lib" "$opentui_dest_dir/$opentui_lib"
  for meta in "$tmp/opentui-extract/package"/package.json "$tmp/opentui-extract/package"/LICENSE* "$tmp/opentui-extract/package"/AUTHORS* "$tmp/opentui-extract/package"/PATENTS*; do
    [ -f "$meta" ] || continue
    cp "$meta" "$opentui_dest_dir/"
  done
}

target=$(detect_target)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/hya-install.XXXXXX")
stage=""; swapping=0; package_dir=""

rollback() {
  pkg_dir=$1; old=$stage/old
  while IFS= read -r name; do
    [ -e "$pkg_dir/bin/$name" ] || rm -f "$prefix/bin/$name" || return 1
    [ ! -e "$old/bin/$name" ] || mv -f "$old/bin/$name" "$prefix/bin/$name" || return 1
  done <"$stage/bin.list"
  while IFS= read -r name; do
    [ -e "$pkg_dir/lib/hya/$name" ] || rm -rf "${prefix:?}/lib/hya/$name" || return 1
    [ ! -e "$old/lib/$name" ] || mv "$old/lib/$name" "$prefix/lib/hya/$name" || return 1
  done <"$stage/lib.list"
  while IFS= read -r name; do
    [ -e "$pkg_dir/bundles/$name" ] || rm -f "$prefix/bundles/$name" || return 1
  done <"$stage/bundles.list"
  for bundle in "$old"/bundles/hya-*.hyabundle; do
    [ -e "$bundle" ] || continue
    mv -f "$bundle" "$prefix/bundles/" || return 1
  done
}

on_exit() {
  status=$1; trap - EXIT
  if [ "$status" -ne 0 ] && [ "$swapping" -eq 1 ]; then
    if (rollback "$package_dir"); then
      printf 'hya-install: restored the previous installation in %s\n' "$prefix" >&2
    else
      printf 'hya-install: rollback failed; the previous installation is in %s\n' "$stage/old" >&2
      stage=""
    fi
  fi
  [ -z "$stage" ] || rm -rf "$stage"
  rm -rf "$tmp"
  exit "$status"
}
trap 'on_exit $?' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if [ -n "$version" ]; then sums_url=$releases/download/v$version/SHA256SUMS; label=v$version
else sums_url=$releases/latest/download/SHA256SUMS; label=latest; fi
if [ -n "${HYA_SHA256SUMS_FILE:-}" ]; then cp "$HYA_SHA256SUMS_FILE" "$tmp/SHA256SUMS"
else download "$sums_url" "$tmp/SHA256SUMS" || die "no hya release $label at $sums_url"; fi

xz_archive=""; xz_expected=""
gz_archive=""; gz_expected=""
while read -r sum name; do
  name=${name#\*}; name=${name#./}
  case $name in
    hya-[0-9]*-"$target".tar.xz)
      if [ -z "$version" ] || [ "$name" = "hya-$version-$target.tar.xz" ]; then
        xz_archive=$name; xz_expected=$sum
      fi ;;
    hya-[0-9]*-"$target".tar.gz)
      if [ -z "$version" ] || [ "$name" = "hya-$version-$target.tar.gz" ]; then
        gz_archive=$name; gz_expected=$sum
      fi ;;
  esac
done <"$tmp/SHA256SUMS"
if [ -n "$xz_archive" ]; then
  archive=$xz_archive; expected=$xz_expected; archive_ext=tar.xz
elif [ -n "$gz_archive" ]; then
  archive=$gz_archive; expected=$gz_expected; archive_ext=tar.gz
else
  die "hya release $label has no archive for $target"
fi
release=${archive#hya-}; release=${release%-"$target.$archive_ext"}

installed_prefix=${HYA_INSTALL_CURRENT_PREFIX:-$prefix}
installed_version_file=$installed_prefix/lib/hya/tui/frontend-version.ts
if [ "$force" -eq 0 ] && [ -x "$installed_prefix/bin/hya" ] &&
  [ "$(installed_version "$installed_prefix/bin/hya" || true)" = "$release" ] &&
  { [ ! -f "$installed_version_file" ] || [ "$(installed_frontend_version "$installed_version_file" || true)" = "$release" ]; }; then
  say "hya $release is already installed in $installed_prefix (pass --force to reinstall)"
  exit 0
fi

say "Downloading hya $release for $target"
download "$releases/download/v$release/$archive" "$tmp/$archive" || die "could not download $releases/download/v$release/$archive"
actual=$(sha256_of "$tmp/$archive")
[ "$actual" = "$expected" ] || die "checksum mismatch for $archive: expected $expected, got $actual"

mkdir -p "$prefix/bin" "$prefix/lib/hya"
stage=$prefix/.hya-install.$$
mkdir -p "$stage/new" "$stage/old/bin" "$stage/old/lib" "$stage/old/bundles"
extract_archive "$tmp/$archive" "$stage/new"
package_dir=$stage/new/hya-$release-$target
[ -f "$package_dir/bin/hya" ] || die "$archive has no hya-$release-$target/bin/hya"
# The release's own runtime pins win: hya update runs the installer of the release it replaces.
[ ! -f "$package_dir/lib/hya/runtime-pins.sh" ] || . "$package_dir/lib/hya/runtime-pins.sh"
for name in bun-adapter tui tui-web; do
  [ -e "$package_dir/lib/hya/$name" ] || die "$archive has no hya-$release-$target/lib/hya/$name"
done
if [ ! -x "$package_dir/lib/hya/bin/bun" ]; then
  provision_bun
fi
[ -x "$package_dir/lib/hya/bin/bun" ] || die "$archive has no hya-$release-$target/lib/hya/bin/bun"
provision_opentui
[ -f "$opentui_dest" ] || die "$archive has no hya-$release-$target/$opentui_rel/$opentui_lib"
(cd "$package_dir/bin" && for name in *; do [ -e "$name" ] && printf '%s\n' "$name" || true; done) >"$stage/bin.list"
(cd "$package_dir/lib/hya" && for name in *; do [ -e "$name" ] && printf '%s\n' "$name" || true; done) >"$stage/lib.list"
if [ "$bare" -eq 0 ] && [ -d "$package_dir/bundles" ]; then
  (cd "$package_dir/bundles" && for name in hya-*.hyabundle; do [ -e "$name" ] && printf '%s\n' "$name" || true; done)
fi >"$stage/bundles.list"
[ ! -s "$stage/bundles.list" ] || mkdir -p "$prefix/bundles"

swapping=1
while IFS= read -r name; do
  [ ! -e "$prefix/bin/$name" ] || mv -f "$prefix/bin/$name" "$stage/old/bin/$name"
  mv -f "$package_dir/bin/$name" "$prefix/bin/$name"
done <"$stage/bin.list"
while IFS= read -r name; do
  [ ! -e "$prefix/lib/hya/$name" ] || mv "$prefix/lib/hya/$name" "$stage/old/lib/$name"
  mv "$package_dir/lib/hya/$name" "$prefix/lib/hya/$name"
done <"$stage/lib.list"
for bundle in "$prefix"/bundles/hya-*.hyabundle; do
  [ -e "$bundle" ] || continue
  mv -f "$bundle" "$stage/old/bundles/"
done
while IFS= read -r name; do
  mv -f "$package_dir/bundles/$name" "$prefix/bundles/$name"
done <"$stage/bundles.list"

placed=$(installed_version "$prefix/bin/hya" || true)
[ "$placed" = "$release" ] || die "the installed hya reports version '${placed:-none}', expected $release"
if grep -Fx hya-migration "$stage/bin.list" >/dev/null 2>&1; then
  placed_migration=$(installed_version "$prefix/bin/hya-migration" || true)
  [ "$placed_migration" = "$release" ] || die "the installed hya-migration reports version '${placed_migration:-none}', expected $release"
fi
version_file=$prefix/lib/hya/tui/frontend-version.ts
if [ -n "${HYA_INSTALL_CURRENT_PREFIX:-}" ] || [ -f "$version_file" ]; then
  placed_frontend=$(installed_frontend_version "$version_file" || true)
  [ "$placed_frontend" = "$release" ] || die "the installed frontend reports version '${placed_frontend:-none}', expected $release"
fi
swapping=0

if [ -n "${HYA_INSTALL_CURRENT_PREFIX:-}" ]; then
  say "Staged hya $release for $installed_prefix"
  exit 0
fi
say "Installed hya $release to $prefix/bin/hya"
if [ "$bare" -eq 0 ] && [ "${HYA_INSTALL_SKIP_PROFILE:-0}" != 1 ]; then
  say "Installing hya bundle profile '$profile'..."
  if [ -z "$registry_url" ]; then set -- bundle install --profile "$profile" --require-official -y
  else set -- bundle install --profile "$profile" -y --registry "$registry_url"; fi
  if ! "$prefix/bin/hya" "$@"; then
    printf '%s\n' "hya-install: profile installation failed. Hya core is installed at $prefix/bin/hya." >&2
    printf 'Retry when the registry is reachable:\n  %s bundle install --profile %s' \
      "$(shell_quote "$prefix/bin/hya")" "$(shell_quote "$profile")" >&2
    if [ -n "$registry_url" ]; then printf ' -y --registry %s' "$(shell_quote "$registry_url")" >&2
    else printf ' --require-official -y' >&2; fi
    printf '\nOr re-run the installer with --force --bare or with --force and HYA_REGISTRY_URL=file:///path/to/mirror.\n' >&2
    exit 1
  fi
fi

real_bin=$(cd "$prefix/bin" && pwd -P); on_path=0; old_ifs=$IFS; IFS=:; set -f
for dir in ${PATH:-}; do
  [ -n "$dir" ] && [ "$(cd "$dir" 2>/dev/null && pwd -P)" = "$real_bin" ] && on_path=1 || true
done
set +f; IFS=$old_ifs
[ "$on_path" -eq 1 ] || say "Add $prefix/bin to PATH, for example: export PATH=\"$prefix/bin:\$PATH\""
! "$prefix/bin/hya" server status >/dev/null 2>&1 || say "The running hya backend keeps its old version until you run: hya server restart"
