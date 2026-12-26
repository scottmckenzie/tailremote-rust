#!/usr/bin/env bash
# Installs what one CI job needs, on the runner's node:lts-trixie container (Debian 13, root,
# no sudo) or on an x86-64 runner where the job user is not root. Safe to run twice.
# Usage: tools/ci-setup.sh test|fuzz|windows|wine
set -euo pipefail

# Every download is pinned to a version and checked against the checksum of its machine's build.
RUSTUP_VERSION=1.29.4
XWIN_VERSION=0.25.0
FUZZ_VERSION=0.13.2

die() {
    echo "ci-setup: $*" >&2
    exit 1
}

role=${1:-}
case "$role" in
test | fuzz | windows | wine) ;;
*) die "usage: tools/ci-setup.sh test|fuzz|windows|wine" ;;
esac

machine=$(uname -m)
case "$machine" in
x86_64) arch=x86_64 ;;
aarch64 | arm64) arch=aarch64 ;;
*) die "no download is pinned for $machine" ;;
esac
sha_of() { # tool
    case "$1-$arch" in
    rustup-x86_64) echo dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13 ;;
    rustup-aarch64) echo 62688ed6e38d7331725d3d7d6029811188350be85d74f07f6edf22929a8a9125 ;;
    xwin-x86_64) echo 0f09f9df77889309550cf868f38172b3adc103f6509078c1130c145fc3016a85 ;;
    xwin-aarch64) echo 879a31f9ca6b6384a2ceb5f041265487d1e26bf73beb482e9b756ff52a8fe706 ;;
    esac
}

cd "$(dirname "$0")/.."
bin=$HOME/.cargo/bin
export PATH="$bin:$PATH"
# Later steps of the job find the tools through this file.
if [ -n "${GITHUB_PATH:-}" ]; then
    echo "$bin" >>"$GITHUB_PATH"
fi

sudo_if_needed() {
    if [ "$(id -u)" -eq 0 ]; then
        "$@"
    else
        sudo "$@"
    fi
}

packages=()
case "$role" in
# The C runtime of the Windows SDK comes with cargo-xwin. C code needs clang, the linker lld.
windows) packages=(clang lld llvm xz-utils) ;;
wine) packages=(clang lld llvm xz-utils wine xvfb xauth libgl1-mesa-dri libglx-mesa0) ;;
esac
if [ ${#packages[@]} -gt 0 ]; then
    command -v apt-get >/dev/null || die "apt-get is needed to install: ${packages[*]}"
    sudo_if_needed env DEBIAN_FRONTEND=noninteractive apt-get update -qq
    sudo_if_needed env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
        "${packages[@]}"
fi

download() { # url, file, sha256
    curl --proto '=https' --tlsv1.2 -sSfL --retry 3 -o "$2" "$1"
    echo "$3  $2" | sha256sum -c --quiet - || die "checksum of $1 differs"
}

if ! command -v rustup >/dev/null; then
    tmp=$(mktemp -d)
    download "https://static.rust-lang.org/rustup/archive/$RUSTUP_VERSION/$machine-unknown-linux-gnu/rustup-init" \
        "$tmp/rustup-init" "$(sha_of rustup)"
    chmod +x "$tmp/rustup-init"
    "$tmp/rustup-init" -y --profile minimal --default-toolchain none --no-modify-path
    rm -rf "$tmp"
fi
# The toolchain, its components and the Windows target come from rust-toolchain.toml.
rustup toolchain install --profile minimal
rustup show active-toolchain

if [ "$role" = windows ] || [ "$role" = wine ]; then
    if [ "$(cargo xwin --version 2>/dev/null || true)" != "cargo-xwin-xwin $XWIN_VERSION" ]; then
        tmp=$(mktemp -d)
        file=cargo-xwin-v$XWIN_VERSION.$machine-unknown-linux-musl.tar.gz
        download "https://github.com/rust-cross/cargo-xwin/releases/download/v$XWIN_VERSION/$file" \
            "$tmp/$file" "$(sha_of xwin)"
        mkdir -p "$bin"
        tar -xzf "$tmp/$file" -C "$bin" cargo-xwin
        rm -rf "$tmp"
    fi
    cargo xwin --version
fi

if [ "$role" = fuzz ]; then
    rustup toolchain install "$(tools/fuzz.sh --toolchain)" --profile minimal
    if [ "$(cargo fuzz --version 2>/dev/null || true)" != "cargo-fuzz $FUZZ_VERSION" ]; then
        cargo install cargo-fuzz --version "$FUZZ_VERSION" --locked
    fi
fi

echo "ci-setup $role done on $machine:"
rustc --version
cargo --version
