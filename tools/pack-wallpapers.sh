#!/bin/bash
# Run from the release tree. Copy times change on every build, and so
# would the checksum the updater uses to skip an unchanged pack.
set -euo pipefail
if [[ -e .git || $1 == --check ]]; then
    if [[ $(git rev-parse --is-shallow-repository 2>/dev/null) != false ]]; then
        echo "The wallpaper pack needs the full Git history. Use a full checkout." >&2
        exit 1
    fi
    stamp=$(git log -1 --format=%ct HEAD -- data/wallpapers 2>/dev/null) || stamp=
    if [[ ! $stamp =~ ^[0-9]+$ ]]; then
        echo "Git couldn't find a commit time for data/wallpapers at HEAD." >&2
        exit 1
    fi
    if [[ $1 == --check ]]; then exit 0; fi
else
    stamp=${SOURCE_DATE_EPOCH:-}
    if [[ ! $stamp =~ ^[0-9]+$ ]]; then
        echo "No wallpaper commit time is available. Set SOURCE_DATE_EPOCH in seconds." >&2
        exit 1
    fi
fi
write_tar() {
    tar -C "$1" --owner=0 --group=0 --numeric-owner --sort=name --mtime="@$stamp" -cf - olo
}
if [[ $1 == --tar ]]; then
    write_tar "$2"
else
    write_tar "$1" | zstd -q -3 -T0 -o "$2" -f
fi
