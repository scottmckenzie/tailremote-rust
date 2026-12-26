# shellcheck shell=bash disable=SC2034
# Sourced by the scripts that use cargo-xwin, never run. The one place for what it fetches from
# Microsoft: the version of cargo-xwin, of the Windows SDK and of the C runtime (MSVC). Change
# them here only; the cache key of the fetch (tools/xwin-fetch.sh --key) follows.
#
# XWIN_ARCH is what is fetched and used: the machine's own type, or what the caller set before
# sourcing (the `windows` job always wants x86_64, whatever machine it runs on). cargo-xwin takes
# the three XWIN_* names from the environment, so every cargo xwin command must run after this
# file, or it fetches again what it does not find.
CARGO_XWIN_VERSION=0.25.0
export XWIN_SDK_VERSION=10.0.26100
export XWIN_CRT_VERSION=14.44.17.14
if [ -z "${XWIN_ARCH:-}" ]; then
    case "$(uname -m)" in
    x86_64) XWIN_ARCH=x86_64 ;;
    aarch64 | arm64) XWIN_ARCH=aarch64 ;;
    *) echo "xwin-env: no Windows target for $(uname -m)" >&2; return 1 ;;
    esac
fi
export XWIN_ARCH
# The names of the two caches (CI): the program, and Microsoft's files for this machine type.
XWIN_PROGRAM_KEY=cargo-xwin-$CARGO_XWIN_VERSION-$(uname -m)
XWIN_FILES_KEY=xwin-$CARGO_XWIN_VERSION-sdk$XWIN_SDK_VERSION-crt$XWIN_CRT_VERSION-$XWIN_ARCH
