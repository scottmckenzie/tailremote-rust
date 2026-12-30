#!/usr/bin/env bash
# Usage: tools/size.sh
#        tools/size.sh --check <tailremote.exe>
# Builds the program as it ships and checks it: no test-only crypto, compressed size at most
# 2 MiB, no DLL that Windows does not ship, and no path of the machine that built it. On Linux it
# builds with cargo-xwin, on Windows (in Git Bash) with cargo alone. With --check it only checks a
# program that is already built, wherever that was. Run it by hand from anywhere in the repo.
set -euo pipefail
given=
if [ $# -eq 2 ] && [ "$1" = --check ] && [ -f "$2" ]; then
    given=$(realpath "$2")
elif [ $# -ne 0 ]; then
    echo "Usage: tools/size.sh [--check <tailremote.exe>]" >&2
    exit 2
fi
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

# Always x86-64, also on an ARM64 runner: that is what users run.
target=x86_64-pc-windows-msvc
limit=2097152

# Every DLL the program may import, all in Windows itself, `api-ms-win-*` API sets included. A new
# import fails the build on purpose: add its name here after checking that a plain Windows 10 has it.
# - winmm: timeBeginPeriod, without which Windows' waits are up to 16 ms too long.
# - ws2_32, iphlpapi: the web server's and WebRTC's sockets, and the addresses of this PC.
# - bcrypt, bcryptprimitives, crypt32, ncrypt, rpcrt4: WebRTC's encryption with its certificate and
#   the name of its key, and random numbers.
# - advapi32: the right to raise the priority of graphics work.
allowed=' advapi32 api-ms-win-core-synch-l1-2-0 api-ms-win-core-winrt-l1-1-0 api-ms-win-shcore-scaling-l1-1-1
bcrypt bcryptprimitives combase crypt32 d3d11 d3dcompiler_47 dxgi gdi32 iphlpapi kernel32 mfplat ncrypt
ntdll ole32 oleaut32 rpcrt4 user32 winmm ws2_32 '

die() {
    echo "size: $*" >&2
    exit 1
}

# As cargo and the compiler write it: on Windows with a drive letter and backslashes.
native() {
    if command -v cygpath >/dev/null; then cygpath -w "$1"; else echo "$1"; fi
}

build() {
    # `net`'s feature test-crypto brings rust-crypto into Windows test builds. The shipped program
    # must keep wincrypto. Looking for wincrypto first shows that the listing itself works.
    local crates
    crates=$(cargo tree --locked -p host --target "$target" --prefix none --format '{p}')
    grep -q '^str0m-wincrypto ' <<<"$crates" || die "str0m-wincrypto is not in the program's crates"
    if grep -E '^(str0m-rust-crypto|aws-lc-rs|aws-lc-sys) ' <<<"$crates"; then
        die "test-only crypto is in the program's crates"
    fi
    echo "crates: wincrypto, no rust-crypto"

    # The texts of crashes name source files, and those of the libraries with their whole path.
    # The last pair that fits counts. Given like this the flags are added to those in
    # .cargo/config.toml; RUSTFLAGS would replace them, and `+crt-static` with them.
    local cargo_home=${CARGO_HOME:-$HOME/.cargo} flags="" pair
    for pair in "$(native "$HOME")=home" "$(native "$cargo_home")=cargo" "$(native "$PWD")=tailremote"; do
        flags+="'--remap-path-prefix=$pair', "
    done
    flags="target.$target.rustflags=[$flags]"

    # An older program must not be left for the next step when the build fails.
    rm -f "$exe"
    if [ -n "$on_windows" ]; then
        # Git Bash changes arguments that look like paths to it.
        MSYS2_ARG_CONV_EXCL='*' cargo build --release --locked --bin tailremote --config "$flags"
    else
        cargo xwin build --release --locked --target "$target" --bin tailremote --config "$flags"
    fi
    [ -f "$exe" ] || die "$exe was not built"
}

# Python has the same library as xz, for a Windows machine without xz.
packed_size() {
    if command -v xz >/dev/null; then
        xz -9e -c "$1" | wc -c
    else
        python -c 'import lzma, sys
data = open(sys.argv[1], "rb").read()
print(len(lzma.compress(data, preset=9 | lzma.PRESET_EXTREME)))' "$1" | tr -d '\r'
    fi
}

check_size() {
    local bytes packed
    bytes=$(stat -c %s "$exe")
    packed=$(packed_size "$exe")
    echo "program: $bytes bytes, $packed bytes with xz -9e (limit $limit)"
    [ "$packed" -le "$limit" ] || die "$packed bytes compressed is over the limit of $limit"
}

check_imports() {
    local objdump="" rust tool dll name dlls bad=0
    rust=$(rustc --print target-libdir)
    if command -v cygpath >/dev/null; then rust=$(cygpath -u "$rust"); fi
    # The last one is rustup's component llvm-tools.
    for tool in llvm-objdump "$rust/../bin/llvm-objdump"; do
        if command -v "$tool" >/dev/null; then
            objdump=$tool
            break
        fi
    done
    [ -n "$objdump" ] ||
        die "llvm-objdump is missing (Debian: apt-get install llvm; rustup: component add llvm-tools)"
    dlls=$("$objdump" -p "$exe" | tr -d '\r' | sed -n 's/^ *DLL Name: *//p' | tr '[:upper:]' '[:lower:]' | sort -u)
    [ -n "$dlls" ] || die "no imported DLLs found: reading $exe failed"
    for dll in $dlls; do
        name=${dll%.dll}
        case " $(tr '\n' ' ' <<<"$allowed") " in
        *" $name "*) ;;
        *)
            echo "size: imports $dll, which is not on the list of allowed DLLs (allowed= in tools/size.sh)" >&2
            bad=1
            ;;
        esac
    done
    [ "$bad" -eq 0 ] || exit 1
    echo "imports: $(tr '\n' ' ' <<<"$dlls")"
}

# They tell who built the program and how their folders are named. Windows' own can be written as
# D:\a\b, D:/a/b and, in Git Bash, /d/a/b/. Addresses such as http://a/b/c have two slashes first.
check_paths() {
    local own found name='[A-Za-z0-9_. -]'
    own=$(printf '%s\n' "$HOME" "$PWD" "$(native "$HOME")" "$(native "$PWD")" | sort -u)
    found=$(
        texts | LC_ALL=C grep -F -e "$own" || true
        texts | LC_ALL=C grep -E -e '/(home|root|Users)/' \
            -e "[A-Za-z]:[\\/]$name+[\\/]$name" -e "(^|[^/])/[a-z]/$name+/$name+/" || true
    )
    [ -z "$found" ] ||
        die "paths of the machine that built it are in the program:"$'\n'"$(sort -u <<<"$found" | cut -c1-200 | head -n 10)"
    echo "paths: none of the machine that built it"
}

# The program's texts, one or more to a line. Without the zeros those in UTF-16 are among them.
texts() {
    tr -d '\0' <"$exe" | LC_ALL=C tr -c '[:print:]' '\n'
}

on_windows=
case "$(uname -s)" in
MINGW* | MSYS*) on_windows=1 ;;
esac
if [ -n "$given" ]; then
    exe=$given
elif [ -n "$on_windows" ]; then
    exe=target/release/tailremote.exe
    echo "target $target, $(rustc --version)"
    build
else
    # The same Microsoft files as the fetch step of the job, which fetched only these.
    export XWIN_ARCH=x86_64
    # shellcheck source=tools/xwin-env.sh
    . tools/xwin-env.sh
    exe=target/$target/release/tailremote.exe
    echo "target $target, $(rustc --version), $(cargo xwin --version)"
    build
fi
check_size
check_imports
check_paths
echo "size: ok"
