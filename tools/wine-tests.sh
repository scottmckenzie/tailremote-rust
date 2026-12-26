#!/usr/bin/env bash
# Usage: tools/wine-tests.sh [--build-only]
# Builds every test of the workspace for Windows and runs them under Wine, then runs the
# program's self-test. Wine has no screen capture and no hardware encoder, so the self-test must
# end by itself with exit code 1 and a complete report. Needs wine, xvfb, cargo-xwin and rustup.
# On an ARM64 machine this builds for ARM64 Windows, which Debian's wine runs as it is.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

# Wine and the self-test's window need a display. One for the whole script.
if [ -z "${DISPLAY:-}" ]; then
    exec xvfb-run -a "$0" "$@"
fi

case "$(uname -m)" in
x86_64) target=x86_64-pc-windows-msvc ;;
aarch64 | arm64)
    target=aarch64-pc-windows-msvc
    # The x86-64 build already links the C runtime in (.cargo/config.toml). Do the same here, so
    # that no program needs a runtime DLL that Wine may lack.
    export CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUSTFLAGS="${CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUSTFLAGS:--C target-feature=+crt-static}"
    ;;
*)
    echo "wine-tests: no Windows target for $(uname -m)" >&2
    exit 1
    ;;
esac

# The same Microsoft files as the fetch step of the job, which fetched only this machine's type.
export XWIN_ARCH=${target%%-*}
# shellcheck source=tools/xwin-env.sh
. tools/xwin-env.sh

# shellcheck source=tools/test-checks.sh
. tools/test-checks.sh
# The program's own time limit, in seconds.
limit=300

# --build-only stops after the build, so that a job can save target/ before the tests run.
build_only=false
[ "${1:-}" = --build-only ] && build_only=true

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failed=0

echo "machine $(uname -m), target $target"
rustc --version
cargo xwin --version
wine --version 2>/dev/null
rustup target add "$target"

# net/test-crypto: Wine cannot make the DTLS certificate of str0m's Windows crypto.
cargo xwin test --workspace --locked --features net/fake,net/test-crypto --target "$target" \
    --profile quick --no-run 2>&1 | tee "$work/build.txt"
mapfile -t programs < <(sed -n 's/^ *Executable .* (\(.*\))$/\1/p' "$work/build.txt")
[ "${#programs[@]}" -gt 0 ] || {
    echo "wine-tests: the build made no test programs" >&2
    exit 1
}
if $build_only; then
    echo "wine-tests: built ${#programs[@]} test programs"
    exit 0
fi

# Wine makes its prefix on the first run. Say how long that takes and what it printed.
export WINEDEBUG="${WINEDEBUG:-fixme-all}"
start=$SECONDS
timeout 300 wineboot --init >"$work/wineboot.txt" 2>&1 || {
    cat "$work/wineboot.txt"
    echo "wine-tests: wineboot failed" >&2
    exit 1
}
wineserver -w
echo "wine prefix ready after $((SECONDS - start)) s"

# Runs one program under Wine. What it prints goes to the output file, what Wine says to the same
# name with .err. Sets `seconds` and `code`.
# The code comes from cmd, which asks Windows for it. The one that Linux gets is sometimes wrong when
# other threads start or stop while the program ends: 0 instead of 1, or a crash in Wine after the
# last test.
run_wine() { # output file, time limit, program, arguments...
    local out=$1 secs=$2 command="${3//\//\\}" began ms
    shift 3
    began=$(date +%s%N)
    code=0
    timeout "$secs" wine cmd /v:on /c "$command $* & exit !errorlevel!" \
        >"$out" 2>"$out.err" || code=$?
    ms=$((($(date +%s%N) - began) / 1000000))
    seconds=$((ms / 1000)).$((ms % 1000 / 100))
}

show() { # output file: what the program printed and what Wine said, as far as it helps
    echo "---- output (last 300 lines) ----"
    tail -n 300 "$1"
    echo "---- Wine's messages (last 100 lines) ----"
    tail -n 100 "$1.err"
    echo "---- end ----"
}

for exe in "${programs[@]}"; do
    name=$(basename "$exe" .exe)
    name=${name%-*}
    out=$work/$name.txt
    run_wine "$out" "$limit" "$exe"
    check_program "$name" "$out" "$code" "$seconds" "$limit" || {
        failed=1
        show "$out"
    }
done
check_all_found || failed=1
echo "$total tests passed in all"

# The self-test. It must not leak the path of the program or the name of the user.
exe=target/$target/quick/tailremote.exe
report=$(dirname "$exe")/selftest-report.txt
rm -f "$report"
run_wine "$work/selftest.txt" 120 "$exe" selftest

problems=$(selftest_problems "$code" 120 "$work/selftest.txt" "$report")
if [ -n "$problems" ]; then
    echo "FAIL selftest:"
    echo "$problems"
    failed=1
    show "$work/selftest.txt"
else
    echo "PASS selftest: ended by itself with exit code 1 and a complete report, in $seconds s"
    cat "$work/selftest.txt"
fi

[ "$failed" -eq 0 ] || exit 1
echo "wine-tests: ok"
