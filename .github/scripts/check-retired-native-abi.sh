#!/usr/bin/env bash
# Scan working-tree source and CI inputs, including new unignored files.
set -eu
cd "$(git rev-parse --show-toplevel)"

pattern='hya_native_(abi|register|with_runtime|share_deadline)_v2|export_native_bundle_''v2|abi_(contract_)?digest_''v2|abi-contract[.]lock'
if git grep -nI --untracked -E "$pattern" -- crates packages .github scripts ':!crates/hya-backend/src/migration'; then
  echo "Retired native ABI references remain" >&2
  exit 1
else
  status=$?
  if [ "$status" -ne 1 ]; then
    exit "$status"
  fi
fi
echo "No retired native ABI references in active code or config"
