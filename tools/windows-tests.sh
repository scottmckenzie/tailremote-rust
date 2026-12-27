#!/usr/bin/env bash
# Usage: tools/windows-tests.sh
#        tools/windows-tests.sh --selftest <tailremote.exe>
# Runs on Windows, in Git Bash: builds every test of the workspace and runs them natively, then
# runs the self-test of the quick build. With --selftest it only runs and judges the self-test of
# a program that is already built, for one, the release build. Unlike tools/wine-tests.sh this
# uses the crypto of the shipped program (wincrypto, no net/test-crypto), which Wine cannot do.
# A machine with no graphics card has no hardware encoder, so the self-test must end by itself
# with exit code 1 and a complete report. Capture, conversion and the software encoder do work
# there and must go on to. Writes selftest-output.txt and selftest-report.txt to the repository
# root, for a job to keep; with --selftest the names have the program's folder in them, like
# selftest-release-output.txt.
set -euo pipefail
given=
if [ $# -eq 2 ] && [ "$1" = --selftest ] && [ -n "$2" ]; then
    given=$2
elif [ $# -ne 0 ]; then
    echo "Usage: tools/windows-tests.sh [--selftest <tailremote.exe>]" >&2
    exit 2
fi
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
# shellcheck source=tools/test-checks.sh
. tools/test-checks.sh
# A test program's own time limit, in seconds. Only a hang guard; the tests need far less.
limit=600

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failed=0

# Runs one program. What it prints goes to the output file. Sets `seconds` and `code`.
run_program() { # output file, time limit, program, arguments...
    local out=$1 secs=$2 program=$3 began ms
    shift 3
    began=$(date +%s%N)
    code=0
    # -k: a program that ignores the first signal is killed ten seconds later.
    timeout -k 10 "$secs" "$program" "$@" >"$out" 2>&1 || code=$?
    ms=$((($(date +%s%N) - began) / 1000000))
    seconds=$((ms / 1000)).$((ms % 1000 / 100))
}

show() { # output file: what the program printed, as far as it helps
    echo "---- output (last 300 lines) ----"
    tail -n 300 "$1"
    echo "---- end ----"
}

# Builds every test and runs it.
run_tests() {
    # The cache holds target/: a program from an earlier run must not be tested, here or by a later
    # step, when this build fails.
    rm -f target/quick/tailremote.exe
    rustc --version --verbose
    cargo --version
    host=$(rustc -vV | sed -n 's/^host: //p')
    [ "$host" = x86_64-pc-windows-msvc ] || {
        echo "windows-tests: this is for x86_64-pc-windows-msvc, the host is '$host'" >&2
        exit 1
    }

    # The native target is the host, so no --target: then the build scripts and the program are built
    # once, with the flags of .cargo/config.toml (C runtime linked in).
    cargo test --workspace --locked --features net/fake --profile quick --no-run 2>&1 |
        tee "$work/build.txt"
    mapfile -t programs < <(tr -d '\r' <"$work/build.txt" | sed -n 's/^ *Executable .* (\(.*\))$/\1/p')
    [ "${#programs[@]}" -gt 0 ] || {
        echo "windows-tests: the build made no test programs" >&2
        exit 1
    }
    echo "windows-tests: built ${#programs[@]} test programs"

    # One program after the other, so that a crash or a hang in one does not hide the rest.
    for exe in "${programs[@]}"; do
        exe=${exe//\\//}
        name=$(basename "$exe" .exe)
        name=${name%-*}
        out=$work/$name.txt
        run_program "$out" "$limit" "$exe"
        check_program "$name" "$out" "$code" "$seconds" "$limit" || {
            failed=1
            show "$out"
        }
        # Real Windows can do every test, so one that is left out hides something.
        if [ -n "$(skipped_tests "$out")" ]; then
            echo "FAIL $name: no test may be skipped on real Windows"
            failed=1
        fi
        # Figures of tests that pass: how often the flash window's first paint was lost, and how
        # fast the way from the screen to the encoded frame is.
        grep -aE 'flash starts|video chain|duplication, ' "$out" || true
    done
    check_all_found || failed=1
    echo "$total tests passed in all"
}

if [ -z "$given" ]; then
    run_tests
    exe=target/quick/tailremote.exe
    cargo build --locked --profile quick --bin tailremote 2>&1 | tail -n 5
    kept=selftest
else
    exe=$given
    kept=selftest-$(basename "$(dirname "$exe")")
fi

# The self-test. It must not leak the path of the program or the name of the user.
# Which build it was, by the folder that cargo put it in, so that the log says it.
build="$(basename "$(dirname "$exe")") build"
report=$(dirname "$exe")/selftest-report.txt
rm -f "$report" "$kept-report.txt" "$kept-output.txt"
run_program "$kept-output.txt" 120 "$exe" selftest

problems=$(selftest_problems "$code" 120 "$kept-output.txt" "$report")
# What a machine without a graphics card has shown it can do. Not in the shared rules: Wine can
# do none of it.
clean=$work/selftest-clean.txt
tr -d '\r' <"$kept-output.txt" >"$clean"
for check in 'capture wgc' 'capture dxgi' 'conversion'; do
    grep -q "PASS $check on " "$clean" || problems+=$'\n'"    no 'PASS $check'"
done
# The software encoder must run and begin with a keyframe that has parameter sets. Its speed is
# not judged: it takes most of a frame's time on this machine, which other jobs share.
sed -n '/starting H264 software encoder/,/[SL] H264 software encoder/p' "$clean" |
    grep -q 'first output is a keyframe: yes, with parameter sets: yes' ||
    problems+=$'\n'"    the software encoder gave no first keyframe with parameter sets"
[ ! -f "$report" ] || cp "$report" "$kept-report.txt"
# The whole report, whether it passes or not: what capture and the encoder did here is the news.
echo "---- selftest ($build): exit code $code after $seconds s ----"
cat "$kept-output.txt"
echo "---- $kept-report.txt ----"
cat "$kept-report.txt" 2>/dev/null || echo "(none)"
echo "---- end ----"
if [ -n "$problems" ]; then
    echo "FAIL selftest ($build):"
    echo "$problems"
    failed=1
else
    echo "PASS selftest ($build): ended by itself with exit code 1 and a complete report, in $seconds s"
fi

[ "$failed" -eq 0 ] || exit 1
if [ -z "$given" ]; then
    echo "windows-tests: ok"
else
    echo "windows-tests: only the self-test of the $build ran: ok"
fi
