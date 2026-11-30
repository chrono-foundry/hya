#!/bin/sh
# hya release installer: download a published hya release for this machine,
# verify it against the release's SHA256SUMS, install it into one prefix,
# and add the selected bundle profile from the registry.
#
#   curl -fsSL https://hya.ed-aisys.com/install.sh | sh
#   curl -fsSL https://hya.ed-aisys.com/install.sh | sh -s -- --version 0.47.0 --prefix /opt/hya
#
# Releases do not carry this script: hya.ed-aisys.com/install.sh serves it from
# the repository's main branch, and `hya update` runs the copy compiled into
# the running hya for that hya's prefix.
#
# Environment (flags win over environment):
#   HYA_REPO          GitHub owner/repo of the releases     (chrono-foundry/hya)
#   HYA_RELEASES_URL  release base URL; must serve latest/download/SHA256SUMS
#                     and download/v<version>/<asset>       (https://github.com/$HYA_REPO/releases)
#   HYA_VERSION       version to install (`0.47.0` or `v0.47.0`; default: latest)
#   HYA_INSTALL_DIR   install prefix                        ($HOME/.local)
#   HYA_TARGET        override the detected target triple
#   HYA_PROFILE       distribution profile (default: default)
#   HYA_BARE          set to 1 to install core only
#   HYA_REGISTRY_URL  bundle registry URL, including file:// mirrors
#   HYA_INSTALL_SKIP_PROFILE  set to 1 when the updater manages bundles
set -eu

repo=${HYA_REPO:-chrono-foundry/hya}
releases=${HYA_RELEASES_URL:-https://github.com/$repo/releases}
releases=${releases%/}
version=${HYA_VERSION:-}
prefix=${HYA_INSTALL_DIR:-}
force=0
bare=0
profile_explicit=0
profile=${HYA_PROFILE:-default}
registry_url=${HYA_REGISTRY_URL:-}

usage() {
  cat <<'USAGE'
Usage: install.sh [--version VERSION] [--prefix DIR] [--force]
                  [--bare | --profile NAME] [--registry URL]

Install hya and its runtimes from a release, then install a bundle profile.

  --version VERSION  install this release (`0.47.0`, `v0.47.0`, or `v0.47.0-dev.1`;
                     default: the latest stable release)
  --prefix DIR       install into DIR/bin and DIR/lib/hya
                     (default: $HOME/.local)
  --force            reinstall even when this version is already installed
  --bare             install core only (also HYA_BARE=1)
  --profile NAME     install the named distribution profile (HYA_PROFILE; default: default)
  --registry URL     use this registry or file:// mirror (HYA_REGISTRY_URL)
  -h, --help         show this help

HYA_INSTALL_SKIP_PROFILE=1 skips registry installation for hya update.
USAGE
}

say() {
  printf '%s\n' "$*"
}

die() {
  printf 'hya-install: %s\n' "$*" >&2
  exit 1
}

shell_quote() {
  printf '%s\n' "$1" | sed 's/[\\`"$]/\\&/g; 1s/^/"/; $s/$/"/'
}

while [ $# -gt 0 ]; do
  case $1 in
    --version)
      [ $# -ge 2 ] || die "--version needs a value"
      version=$2
      shift 2
      ;;
    --version=*)
      version=${1#--version=}
      shift
      ;;
    --prefix)
      [ $# -ge 2 ] || die "--prefix needs a value"
      prefix=$2
      shift 2
      ;;
    --prefix=*)
      prefix=${1#--prefix=}
      shift
      ;;
    --force)
      force=1
      shift
      ;;
    --bare)
      bare=1
      shift
      ;;
    --profile)
      [ $# -ge 2 ] || die "--profile needs a value"
      profile=$2
      profile_explicit=1
      shift 2
      ;;
    --profile=*)
      profile=${1#--profile=}
      profile_explicit=1
      shift
      ;;
    --registry)
      [ $# -ge 2 ] || die "--registry needs a value"
      registry_url=$2
      shift 2
      ;;
    --registry=*)
      registry_url=${1#--registry=}
      shift
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      usage >&2
      die "unknown argument: $1"
      ;;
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
  if [ -n "${HYA_TARGET:-}" ]; then
    printf '%s\n' "$HYA_TARGET"
    return
  fi
  os=$(uname -s)
  arch=$(uname -m)
  case $os in
    Linux)
      case $arch in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) die "no hya release for Linux on $arch (x86_64 and aarch64 are published)" ;;
      esac
      if ldd --version 2>&1 | grep -qi musl; then
        die "hya releases are built for glibc Linux; this system uses musl"
      fi
      printf '%s-unknown-linux-gnu\n' "$arch"
      ;;
    Darwin)
      case $arch in
        arm64 | aarch64) ;;
        x86_64)
          # An x86_64 shell under Rosetta on Apple silicon still gets the native build.
          if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" != 1 ]; then
            die "no hya release for Intel Macs (Apple silicon is published)"
          fi
          ;;
        *) die "no hya release for macOS on $arch" ;;
      esac
      printf 'aarch64-apple-darwin\n'
      ;;
    *) die "no hya release for $os (Linux and macOS are published)" ;;
  esac
}

download() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --retry 3 -o "$2" "$1"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -O "$2" "$1"
  else
    die "curl or wget is required"
  fi
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    openssl dgst -sha256 -r "$1" | awk '{print $1}'
  fi
}

# `hya --version` prints `hya <version>`.
installed_version() {
  "$1" --version 2>/dev/null | awk 'NR == 1 { print $NF }'
}

installed_frontend_version() {
  awk -F '"' '/frontendVersion =/ { print $2; exit }' "$1"
}

target=$(detect_target)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/hya-install.XXXXXX")
stage=""
swapping=0
package_dir=""

rollback() {
  pkg_dir=$1
  old=$stage/old
  while IFS= read -r name; do
    if [ ! -e "$pkg_dir/bin/$name" ]; then
      rm -f "$prefix/bin/$name" || return 1
    fi
    if [ -e "$old/bin/$name" ]; then
      mv -f "$old/bin/$name" "$prefix/bin/$name" || return 1
    fi
  done <"$stage/bin.list"
  while IFS= read -r name; do
    if [ ! -e "$pkg_dir/lib/hya/$name" ]; then
      rm -rf "${prefix:?}/lib/hya/$name" || return 1
    fi
    if [ -e "$old/lib/$name" ]; then
      mv "$old/lib/$name" "$prefix/lib/hya/$name" || return 1
    fi
  done <"$stage/lib.list"
  while IFS= read -r name; do
    if [ ! -e "$pkg_dir/bundles/$name" ]; then
      rm -f "$prefix/bundles/$name" || return 1
    fi
  done <"$stage/bundles.list"
  for bundle in "$old"/bundles/hya-*.hyabundle; do
    [ -e "$bundle" ] || continue
    mv -f "$bundle" "$prefix/bundles/" || return 1
  done
}

on_exit() {
  status=$1
  trap - EXIT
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

if [ -n "$version" ]; then
  sums_url=$releases/download/v$version/SHA256SUMS
  label=v$version
else
  sums_url=$releases/latest/download/SHA256SUMS
  label=latest
fi
download "$sums_url" "$tmp/SHA256SUMS" || die "no hya release $label at $sums_url"

archive=""
expected=""
while read -r sum name; do
  name=${name#\*}
  name=${name#./}
  case $name in
    hya-[0-9]*-"$target".tar.gz)
      if [ -z "$version" ] || [ "$name" = "hya-$version-$target.tar.gz" ]; then
        archive=$name
        expected=$sum
      fi
      ;;
  esac
done <"$tmp/SHA256SUMS"
[ -n "$archive" ] || die "hya release $label has no archive for $target"
release=${archive#hya-}
release=${release%-"$target".tar.gz}

# The embedded updater uses a private staging prefix and probes the live version here.
installed_prefix=${HYA_INSTALL_CURRENT_PREFIX:-$prefix}
installed_version_file=$installed_prefix/lib/hya/tui/frontend-version.ts
if [ "$force" -eq 0 ] && [ -x "$installed_prefix/bin/hya" ] &&
  [ "$(installed_version "$installed_prefix/bin/hya" || true)" = "$release" ] &&
  { [ ! -f "$installed_version_file" ] || [ "$(installed_frontend_version "$installed_version_file" || true)" = "$release" ]; }; then
  say "hya $release is already installed in $installed_prefix (pass --force to reinstall)"
  exit 0
fi

say "Downloading hya $release for $target"
download "$releases/download/v$release/$archive" "$tmp/$archive" ||
  die "could not download $releases/download/v$release/$archive"
actual=$(sha256_of "$tmp/$archive")
[ "$actual" = "$expected" ] ||
  die "checksum mismatch for $archive: expected $expected, got $actual"

# Unpack beside the install so every placement is a same-filesystem rename.
mkdir -p "$prefix/bin" "$prefix/lib/hya"
stage=$prefix/.hya-install.$$
mkdir -p "$stage/new" "$stage/old/bin" "$stage/old/lib" "$stage/old/bundles"
tar -xzf "$tmp/$archive" -C "$stage/new"
package_dir=$stage/new/hya-$release-$target
[ -f "$package_dir/bin/hya" ] || die "$archive has no hya-$release-$target/bin/hya"
[ -x "$package_dir/lib/hya/bin/bun" ] || die "$archive has no hya-$release-$target/lib/hya/bin/bun"
for name in bun-adapter tui tui-web; do
  [ -e "$package_dir/lib/hya/$name" ] || die "$archive has no hya-$release-$target/lib/hya/$name"
done
(cd "$package_dir/bin" && for name in *; do if [ -e "$name" ]; then printf '%s\n' "$name"; fi; done) >"$stage/bin.list"
(cd "$package_dir/lib/hya" && for name in *; do if [ -e "$name" ]; then printf '%s\n' "$name"; fi; done) >"$stage/lib.list"
if [ "$bare" -eq 0 ] && [ -d "$package_dir/bundles" ]; then
  (cd "$package_dir/bundles" && for name in hya-*.hyabundle; do if [ -e "$name" ]; then printf '%s\n' "$name"; fi; done)
fi >"$stage/bundles.list"
if [ -s "$stage/bundles.list" ]; then
  mkdir -p "$prefix/bundles"
fi

swapping=1
while IFS= read -r name; do
  if [ -e "$prefix/bin/$name" ]; then
    mv -f "$prefix/bin/$name" "$stage/old/bin/$name"
  fi
  mv -f "$package_dir/bin/$name" "$prefix/bin/$name"
done <"$stage/bin.list"
while IFS= read -r name; do
  if [ -e "$prefix/lib/hya/$name" ]; then
    mv "$prefix/lib/hya/$name" "$stage/old/lib/$name"
  fi
  mv "$package_dir/lib/hya/$name" "$prefix/lib/hya/$name"
done <"$stage/lib.list"
# Earlier releases' first-party bundles are replaced as a set.
for bundle in "$prefix"/bundles/hya-*.hyabundle; do
  [ -e "$bundle" ] || continue
  mv -f "$bundle" "$stage/old/bundles/"
done
while IFS= read -r name; do
  mv -f "$package_dir/bundles/$name" "$prefix/bundles/$name"
done <"$stage/bundles.list"

placed=$(installed_version "$prefix/bin/hya" || true)
[ "$placed" = "$release" ] ||
  die "the installed hya reports version '${placed:-none}', expected $release"
if grep -Fx hya-migration "$stage/bin.list" >/dev/null 2>&1; then
  placed_migration=$(installed_version "$prefix/bin/hya-migration" || true)
  [ "$placed_migration" = "$release" ] ||
    die "the installed hya-migration reports version '${placed_migration:-none}', expected $release"
fi
version_file=$prefix/lib/hya/tui/frontend-version.ts
if [ -n "${HYA_INSTALL_CURRENT_PREFIX:-}" ] || [ -f "$version_file" ]; then
  placed_frontend=$(installed_frontend_version "$version_file" || true)
  [ "$placed_frontend" = "$release" ] ||
    die "the installed frontend reports version '${placed_frontend:-none}', expected $release"
fi
swapping=0

if [ -n "${HYA_INSTALL_CURRENT_PREFIX:-}" ]; then
  say "Staged hya $release for $installed_prefix"
  exit 0
fi
say "Installed hya $release to $prefix/bin/hya"
if [ "$bare" -eq 0 ] && [ "${HYA_INSTALL_SKIP_PROFILE:-0}" != 1 ]; then
  say "Installing hya bundle profile '$profile'..."
  if [ -z "$registry_url" ]; then
    set -- bundle install --profile "$profile" --require-official -y
  else
    set -- bundle install --profile "$profile" -y --registry "$registry_url"
  fi
  if ! "$prefix/bin/hya" "$@"; then
    printf '%s\n' "hya-install: profile installation failed. Hya core is installed at $prefix/bin/hya." >&2
    printf 'Retry when the registry is reachable:\n  %s bundle install --profile %s' \
      "$(shell_quote "$prefix/bin/hya")" "$(shell_quote "$profile")" >&2
    if [ -n "$registry_url" ]; then
      printf ' -y --registry %s' "$(shell_quote "$registry_url")" >&2
    else
      printf ' --require-official -y'
    fi
    printf '\nOr re-run the installer with --force --bare or with --force and HYA_REGISTRY_URL=file:///path/to/mirror.\n' >&2
    exit 1
  fi
fi
# Compare real directories: a PATH entry may reach <prefix>/bin through a
# symlink (macOS /tmp is /private/tmp).
real_bin=$(cd "$prefix/bin" && pwd -P)
on_path=0
old_ifs=$IFS
IFS=:
set -f
for dir in ${PATH:-}; do
  if [ -n "$dir" ] && [ "$(cd "$dir" 2>/dev/null && pwd -P)" = "$real_bin" ]; then
    on_path=1
  fi
done
set +f
IFS=$old_ifs
if [ "$on_path" -eq 0 ]; then
  say "Add $prefix/bin to PATH, for example: export PATH=\"$prefix/bin:\$PATH\""
fi
if "$prefix/bin/hya" server status >/dev/null 2>&1; then
  say "The running hya backend keeps its old version until you run: hya server restart"
fi
