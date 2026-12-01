#!/usr/bin/env bash
# Deliberate local install of the official, unmodified 1.5.21 CLI; never agy install.
set -euo pipefail
install_dir=${1:?usage: install-pinned.sh /absolute/private/bin/1.5.21}
[[ $install_dir = /* ]] || { echo 'install directory must be absolute' >&2; exit 1; }
manifest=$(dirname -- "${BASH_SOURCE[0]}")/manifest.json
archive_url=$(jq -er .url "$manifest")
archive_sha512=$(jq -er .sha512 "$manifest")
[[ $(jq -er .version "$manifest") = 1.5.21 ]] || { echo 'manifest version does not match pinned CLI' >&2; exit 1; }
mkdir -p "$install_dir"
if [[ ! -f $install_dir/OWNER.md ]]; then
  cat > "$install_dir/OWNER.md" <<'OWNER'
session: AG-Slice1 pinned CLI installer
created: 2026-12-01
purpose: official unmodified Antigravity CLI 1.5.21 for offline acceptance
keep: agy, OWNER.md
delete-after: slice 1 review PASS
OWNER
fi
archive=$(mktemp "$install_dir/download.XXXXXX")
trap 'rm -f -- "$archive"' EXIT
curl --fail --silent --show-error --location "$archive_url" -o "$archive"
printf '%s  %s\n' "$archive_sha512" "$archive" | sha512sum -c -
tar -xzf "$archive" -C "$install_dir" antigravity
mv -- "$install_dir/antigravity" "$install_dir/agy"
chmod 755 "$install_dir/agy"
