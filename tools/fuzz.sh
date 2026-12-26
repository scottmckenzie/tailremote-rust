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
pids=()
names=()
for target in protocol:input net:http; do
    crate=${target%%:*}
    name=${target##*:}
    # -timeout: the default is 20 minutes, which would hide a hang.
    (cd "$crate/fuzz" && cargo +"$nightly" fuzz run "$name" -- \
        -max_total_time="$seconds" -timeout=20) >"$work/$crate-$name.txt" 2>&1 &
    pids+=("$!")
    names+=("$crate-$name")
done

failed=0
for i in "${!pids[@]}"; do
    if wait "${pids[$i]}"; then
        echo "PASS ${names[$i]}: $(grep -E '^Done [0-9]+ runs' "$work/${names[$i]}.txt" | tail -n 1)"
    else
        echo "FAIL ${names[$i]}: output follows"
        tail -n 200 "$work/${names[$i]}.txt"
        failed=1
    fi
done
[ "$failed" -eq 0 ] || exit 1
echo "fuzz: ok"
