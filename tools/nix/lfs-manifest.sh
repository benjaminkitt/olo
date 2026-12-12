#!/usr/bin/env bash
# Writes nix/lfs.json: each Git LFS file Olo's Nix build uses (everything
# stored in LFS but the docs' pictures, the journal and the wallpapers),
# with its SHA-256 and size from its pointer and the commit that last
# changed it. The flake fetches each by that commit from GitHub's media
# host, so a build fetches about 100 MB rather than the whole LFS store
# (2 GB, most of it wallpapers), and needs no git-lfs.
#
#   tools/nix/lfs-manifest.sh           write nix/lfs.json for HEAD
#   tools/nix/lfs-manifest.sh --check   exit 1 if nix/lfs.json is stale
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

manifest() {
    git ls-files ':(attr:filter=lfs)' | grep -vE '^(docs/|data/wallpapers/)' | sort | while read -r path; do
        pointer=$(git cat-file -p "HEAD:$path")
        oid=$(sed -n 's/^oid sha256://p' <<<"$pointer")
        size=$(sed -n 's/^size //p' <<<"$pointer")
        rev=$(git log -1 --format=%H HEAD -- "$path")
        if [ -z "$oid" ] || [ -z "$size" ]; then
            echo "$path: not an LFS pointer in HEAD" >&2
            exit 1
        fi
        jq -n --arg path "$path" --arg rev "$rev" --arg sha256 "$oid" --argjson size "$size" \
            '{($path): {rev: $rev, sha256: $sha256, size: $size}}'
    done | jq -s 'add // {}'
}

if [ "${1:-}" = "--check" ]; then
    if ! diff -u nix/lfs.json <(manifest); then
        echo "nix/lfs.json is stale: run tools/nix/lfs-manifest.sh" >&2
        exit 1
    fi
else
    manifest > nix/lfs.json
fi
