# shellcheck shell=bash disable=SC2034
# Sourced by tools/wine-tests.sh and tools/windows-tests.sh, never run. What both judge the same
# way: how many tests each program must run, and what a complete self-test report looks like.
# Needs bash 4 and the repository root as the current directory.

# At least this many tests must run in each program, skipped ones included. An empty run must not
# pass. A program that is not listed still runs, but nothing says how many tests it must have. These
# are the counts of a Windows build with `net/fake`; tests for Linux only are not in them.
declare -A expected=([net]=55 [routes]=33 [session]=36 [protocol]=16 [tailremote]=27 [win]=153)
declare -A found=()
total=0

# Prints a line for each test that this machine cannot do. The test harness knows only passed and
# failed and counts them as passed, so they say it themselves (win/src/testing.rs).
skipped_tests() { # output file; what went to stderr may be in the same name with .err
    cat "$1" "$1.err" 2>/dev/null | tr -d '\r' | grep -ao 'SKIPPED [a-z0-9_]*: .*' | sort || true
}

# The same for what had to happen in time and only did so the second time. The tests try again only
# in Wine.
second_tries() { # output file, as above
    cat "$1" "$1.err" 2>/dev/null | tr -d '\r' | grep -ao 'SECOND TRY [a-z0-9_]*: .*' | sort || true
}

# Judges one test program and prints one line, and one for each skipped test, which do not count
# for `total`, and for each second try. Returns 1 if it failed.
check_program() { # name, output file, exit code, seconds, time limit
    local name=$1 out=$2 code=$3 seconds=$4 limit=$5 ran want skipped=0 lines
    # The last "test result" line is the program's own count.
    ran=$(sed -n 's/^test result: ok\. \([0-9][0-9]*\) passed.*/\1/p' "$out" | tail -n 1)
    want=${expected[$name]:-0}
    found[$name]=1
    if [ "$code" -eq 124 ]; then
        echo "FAIL $name: no end after $limit s"
    elif [ "$code" -ne 0 ]; then
        echo "FAIL $name: exit code $code after $seconds s"
    elif [ -z "$ran" ]; then
        echo "FAIL $name: no test result line"
    elif [ "$ran" -lt "$want" ]; then
        echo "FAIL $name: $ran tests ran, at least $want expected"
    else
        lines=$(skipped_tests "$out")
        [ -z "$lines" ] || skipped=$(wc -l <<<"$lines")
        ran=$((ran - skipped))
        echo "PASS $name: $ran tests in $seconds s$([ "$skipped" -eq 0 ] || echo ", $skipped skipped")"
        [ -z "$lines" ] || printf '    %s\n' "${lines//$'\n'/$'\n    '}"
        lines=$(second_tries "$out")
        [ -z "$lines" ] || printf '    %s\n' "${lines//$'\n'/$'\n    '}"
        total=$((total + ran))
        return 0
    fi
    return 1
}

# Says which listed program was not built or not run. Returns 1 if there is one.
check_all_found() {
    local name status=0
    for name in "${!expected[@]}"; do
        if [ -z "${found[$name]:-}" ]; then
            echo "FAIL $name: expected a test program of this name, the build made none"
            status=1
        fi
    done
    return $status
}

# Prints what is wrong with a self-test report, if anything.
judge() { # report file
    local file=$1 name here clean
    # Windows ends lines with CR LF.
    clean=$(mktemp)
    tr -d '\r' <"$file" >"$clean"
    [ -s "$clean" ] || echo "the report is empty"
    grep -q 'PASS list of displays' "$clean" || echo "no 'PASS list of displays'"
    while IFS= read -r name; do
        grep -qF -e "PASS $name:" -e "FAIL $name:" "$clean" || echo "no result for 'starting $name'"
    done < <(sed -n 's/^ *[0-9.]*s starting //p' "$clean")
    grep -qE '^ *[0-9.]+s (PASS|FAIL): ' "$clean" || echo "no closing line"
    # Git Bash writes the folder as /d/a/x too; the program would print D:/a/x.
    here=$(pwd -W 2>/dev/null || pwd)
    local leaks
    leaks=$({
        grep -nE -e "[A-Za-z]:\\\\" -e '/home/' -e '/root' -e '/tmp/' -e '/usr/' -e "\\\\Users\\\\" "$clean"
        grep -nF -e "$(pwd)" -e "$here" -e "$HOME" "$clean"
    } || true)
    [ -z "$leaks" ] || printf 'a path in the report:\n%s\n' "$leaks"
    grep -qiwF -e "$(id -un)" "$clean" && echo "the user name '$(id -un)' is in the report"
    rm -f "$clean"
    return 0
}

# Prints what is wrong with a self-test run: the time limit, the exit code (1 without a screen
# or hardware encoder), the output and the report file. Prints nothing if all is well.
selftest_problems() { # exit code, time limit in s, output file, report file
    local code=$1 limit=$2 out=$3 report=$4 problems=""
    if [ "$code" -eq 124 ]; then
        problems="the self-test did not end within $limit s"
    elif [ "$code" -ne 1 ]; then
        problems="exit code $code, but 1 is expected without a screen"
    fi
    problems+=$'\n'$(judge "$out")
    if [ -f "$report" ]; then
        problems+=$'\n'$(judge "$report" | sed 's/^/selftest-report.txt: /')
    else
        problems+=$'\nno selftest-report.txt beside the program'
    fi
    if [ -n "${problems//[$'\n ']/}" ]; then
        sed '/^$/d; s/^/    /' <<<"$problems" | head -n 12
    fi
}
