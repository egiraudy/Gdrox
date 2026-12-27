#!/usr/bin/env bash
# Tests choose_universal and require_universal in scripts/build-macos-app.sh (#513) with a fake lipo, so
# it runs on Linux too.
set -euo pipefail

# shellcheck source=scripts/build-macos-app.sh
source "$(dirname "${BASH_SOURCE[0]}")/../build-macos-app.sh"

lipo() { # -archs <file>: the "binary" is a text file that lists its chips
  cat "$2"
}

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
echo "x86_64 arm64" >"$tmp/both"
echo "arm64" >"$tmp/silicon"
echo "x86_64" >"$tmp/intel"
echo "x86_64h arm64e" >"$tmp/lookalike"

failures=0
expect() { # <pass|fail> <files...>
  local want="$1" got=pass
  shift
  require_universal "$@" 2>/dev/null || got=fail
  if [[ "$got" != "$want" ]]; then
    echo "FAIL: $* gave $got, expected $want"
    failures=$((failures + 1))
  fi
}

expect pass "$tmp/both"
expect pass "$tmp/both" "$tmp/both"
expect fail "$tmp/silicon"
expect fail "$tmp/intel"
expect fail "$tmp/lookalike"
expect fail "$tmp/silicon" "$tmp/both" # a bad one is caught wherever it is in the list
expect fail "$tmp/both" "$tmp/intel"

choose() { # <GDROX_UNIVERSAL> <signing identity> <1|0|refused>
  local got
  got="$(choose_universal "$1" "$2" 2>/dev/null)" || got=refused
  if [[ "$got" != "$3" ]]; then
    echo "FAIL: GDROX_UNIVERSAL='$1' identity='$2' gave '$got', expected $3"
    failures=$((failures + 1))
  fi
}

choose "" "" 0
choose "" "Developer ID" 1
choose 1 "" 1
choose 0 "Developer ID" 0
choose true "Developer ID" refused # would silently ship one chip to every Mac
choose yes "" refused

[[ "$failures" -eq 0 ]] && echo "build-universal: all tests passed"
