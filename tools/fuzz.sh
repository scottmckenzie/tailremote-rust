#!/usr/bin/env bash
# Runs both fuzz targets side by side for 45 seconds each. Needs cargo-fuzz and the nightly
# toolchain, see tools/ci-setup.sh fuzz. A crash is kept in <crate>/fuzz/artifacts.
set -euo pipefail

# Pinned: nightly changes daily and can break the fuzz build. ci-setup.sh asks for this name.
nightly="nightly-2026-12-23"
if [ "${1:-}" = --toolchain ]; then
    echo "$nightly"
    exit 0
fi

cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
seconds=45

echo "$(rustc +"$nightly" --version), $(cargo fuzz --version)"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
stamp() { echo "[$((SECONDS))s] $*"; }

# Builds, then fuzzes, one target; says when each starts, because the build can take much longer
# than the fuzzing on a slow machine. Everything cargo and libFuzzer print goes to a file.
one() { # crate, target
    local log=$work/$1-$2.txt
    cd "$1/fuzz"
    stamp "$1 $2: building"
    cargo +"$nightly" fuzz build "$2" >"$log" 2>&1 || return 1
    stamp "$1 $2: built, fuzzing for $seconds s"
    # -timeout: the default is 20 minutes, which would hide a hang.
    cargo +"$nightly" fuzz run "$2" -- -max_total_time="$seconds" -timeout=20 >>"$log" 2>&1
}

pids=()
names=()
for target in protocol:input net:http; do
    one "${target%%:*}" "${target##*:}" &
    pids+=("$!")
    names+=("${target%%:*}-${target##*:}")
done

failed=0
for i in "${!pids[@]}"; do
    if wait "${pids[$i]}"; then
        stamp "PASS ${names[$i]}: $(grep -E '^Done [0-9]+ runs' "$work/${names[$i]}.txt" | tail -n 1)"
    else
        stamp "FAIL ${names[$i]}: output follows"
        tail -n 200 "$work/${names[$i]}.txt"
        failed=1
    fi
done
[ "$failed" -eq 0 ] || exit 1
echo "fuzz: ok"
