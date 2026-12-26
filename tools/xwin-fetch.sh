#!/usr/bin/env bash
# Fetches Microsoft's C runtime and Windows SDK for cargo-xwin, only for one machine type, in a
# step of its own so that a job can save the result before it builds anything. Says when it
# starts, once a minute how much has arrived, and when it ends. cargo-xwin itself does nothing if
# it is all there.
# Microsoft's licence does not allow passing these files on: they are fetched from Microsoft by
# each run or restored from this repository's own cache, and are never put into the repository,
# an artifact or an image.
# Usage: tools/xwin-fetch.sh [x86_64|aarch64|native]
set -euo pipefail

usage() {
    echo "usage: tools/xwin-fetch.sh [x86_64|aarch64|native]" >&2
    exit 2
}

cd "$(dirname "$0")/.."
case "${1:-native}" in
native) ;;
x86_64 | aarch64) export XWIN_ARCH=$1 ;;
*) usage ;;
esac
# shellcheck source=tools/xwin-env.sh
. tools/xwin-env.sh

dir=${XWIN_CACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/cargo-xwin}

echo "xwin-fetch: starting, Windows SDK $XWIN_SDK_VERSION and MSVC CRT $XWIN_CRT_VERSION for $XWIN_ARCH, cargo-xwin $CARGO_XWIN_VERSION, $(nproc) CPUs"
start=$SECONDS
(
    while sleep 60; do
        echo "xwin-fetch: $((SECONDS - start)) s, $(du -sm "$dir" 2>/dev/null | cut -f1) MB in $dir so far"
    done
) &
ticker=$!
trap 'kill "$ticker" 2>/dev/null || true' EXIT
cargo xwin cache xwin
echo "xwin-fetch: done after $((SECONDS - start)) s, $(du -sm "$dir" | cut -f1) MB in $dir"
