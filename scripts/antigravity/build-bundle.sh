#!/usr/bin/env bash
# cm-sessions: build only inside cm-test-isolated, never on the runtime lane.
set -euo pipefail
sha=${1:?usage: build-bundle.sh FULL_REVIEWED_SHA}
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
[[ $sha =~ ^[a-f0-9]{40}$ && $(git -C "$repo" rev-parse HEAD) = "$sha" && -z $(git -C "$repo" status --porcelain) ]] || { echo 'Build the exact committed clean checkout' >&2; exit 1; }
artifacts=$HOME/.local/share/antigravity-slice1
[[ -f $artifacts/OWNER.md ]] || { echo 'Label the private artifact root first' >&2; exit 1; }
export CARGO_TARGET_DIR="$artifacts/target" CARGO_BUILD_JOBS=2
cd "$repo"
scripts/cm-test-isolated cargo build --locked --offline -p cm-daemon --bin cm-daemon --jobs 2
[[ $(git rev-parse HEAD) = "$sha" && -z $(git status --porcelain) ]] || { echo 'Checkout changed during the build; refusing to package it' >&2; exit 1; }
mkdir -p "$artifacts/bundles"
cat > "$artifacts/bundles/OWNER.md" <<'OWNER'
session: AG-Slice1 / ts-18ed2f09573f58e4-c
created: 2026-12-01
purpose: exact-commit source and prebuilt runtime binary for transfer to a plain lane
keep: reviewed SHA.tar.gz and SHA.tar.gz.sha256 until runtime review
delete-after: slice 1 runtime review PASS
OWNER
bundle=$artifacts/bundles/$sha.tar.gz
[[ ! -e $bundle ]] || { echo 'Bundle already exists; leave it for its owner to inspect' >&2; exit 1; }
scratch=$(mktemp -d "$artifacts/bundle-build-XXXXXXXX")
cat > "$scratch/OWNER.md" <<'OWNER'
session: AG-Slice1 bundle build
created: 2026-12-01
purpose: disposable prebuilt binary packaging
keep: nothing
delete-after: build-bundle.sh exits
OWNER
trap 'rm -r -- "$scratch"' EXIT
mkdir "$scratch/bin"
cp "$CARGO_TARGET_DIR/debug/cm-daemon" "$scratch/bin/cm-daemon"
strip --strip-debug "$scratch/bin/cm-daemon"
ldd "$scratch/bin/cm-daemon" > "$scratch/RUNTIME_ABI.txt"
readelf --version-info "$scratch/bin/cm-daemon" | sed -n 's/.*Name: \(GLIBC_[^ ]*\).*/\1/p' | sort -Vu >> "$scratch/RUNTIME_ABI.txt"
git archive --format=tar.gz "$sha" > "$scratch/source.tar.gz"
printf '%s\n' "$sha" > "$scratch/STAGED_SHA"
(cd "$scratch" && sha256sum bin/cm-daemon source.tar.gz STAGED_SHA RUNTIME_ABI.txt > payload.sha256)
tar -czf "$bundle" -C "$scratch" bin source.tar.gz STAGED_SHA RUNTIME_ABI.txt payload.sha256
(cd "$artifacts/bundles" && sha256sum "$sha.tar.gz" > "$sha.tar.gz.sha256")
cat "$artifacts/bundles/$sha.tar.gz.sha256"
printf 'BUNDLE=%s\n' "$bundle"
