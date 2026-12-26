#!/usr/bin/env bash
# Builds the Windows program as it ships and checks it: no test-only crypto, compressed size at
# most 2 MiB, and no DLL that Windows does not ship. Run it by hand from anywhere in the repo.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

# Always x86-64, also on an ARM64 runner: that is what users run.
target=x86_64-pc-windows-msvc
# The same Microsoft files as the fetch step of the job, which fetched only these.
export XWIN_ARCH=x86_64
# shellcheck source=tools/xwin-env.sh
. tools/xwin-env.sh
limit=2097152
exe=target/$target/release/tailremote.exe

# Every DLL the program may import, all in Windows itself, `api-ms-win-*` API sets included. A new
# import fails the build on purpose: add its name here after checking that a plain Windows 10 has it.
# - winmm: timeBeginPeriod, without which Windows' waits are up to 16 ms too long.
# - ws2_32, iphlpapi: the web server's and WebRTC's sockets, and the addresses of this PC.
# - bcrypt, bcryptprimitives, crypt32, ncrypt, rpcrt4: WebRTC's encryption with its certificate and
#   the name of its key, and random numbers.
allowed=' api-ms-win-core-synch-l1-2-0 api-ms-win-core-winrt-l1-1-0 api-ms-win-shcore-scaling-l1-1-1
bcrypt bcryptprimitives combase crypt32 d3d11 d3dcompiler_47 dxgi gdi32 iphlpapi kernel32 mfplat ncrypt
ntdll ole32 oleaut32 rpcrt4 user32 winmm ws2_32 '

die() {
    echo "size: $*" >&2
    exit 1
}

echo "target $target, $(rustc --version), $(cargo xwin --version)"

# `net`'s feature test-crypto brings rust-crypto into Windows test builds. The shipped program must
# keep wincrypto. Looking for wincrypto first shows that the listing itself works.
crates=$(cargo tree --locked -p host --target "$target" --prefix none --format '{p}')
grep -q '^str0m-wincrypto ' <<<"$crates" || die "str0m-wincrypto is not in the program's crates"
if grep -E '^(str0m-rust-crypto|aws-lc-rs|aws-lc-sys) ' <<<"$crates"; then
    die "test-only crypto is in the program's crates"
fi
echo "crates: wincrypto, no rust-crypto"

cargo xwin build --release --locked --target "$target" -p host

[ -f "$exe" ] || die "$exe was not built"
bytes=$(stat -c %s "$exe")
packed=$(xz -9e -c "$exe" | wc -c)
echo "program: $bytes bytes, $packed bytes with xz -9e (limit $limit)"
[ "$packed" -le "$limit" ] || die "$packed bytes compressed is over the limit of $limit"

if command -v llvm-objdump >/dev/null; then
    objdump=llvm-objdump
else
    die "llvm-objdump is missing (Debian: apt-get install llvm)"
fi
dlls=$("$objdump" -p "$exe" | sed -n 's/^ *DLL Name: *//p' | tr '[:upper:]' '[:lower:]' | sort -u)
[ -n "$dlls" ] || die "no imported DLLs found: reading $exe failed"
bad=0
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
echo "size: ok"
