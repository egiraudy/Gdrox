#!/usr/bin/env bash
# Tests require_universal in scripts/build-macos-app.sh (#513) with a fake lipo, so it runs on Linux too.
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

[[ "$failures" -eq 0 ]] && echo "build-universal: all tests passed"
