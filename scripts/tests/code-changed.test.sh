#!/usr/bin/env bash
# Tests scripts/code-changed.sh (#551).
set -euo pipefail
cd "$(dirname "$0")/.."

check() { # expected, paths...
  local want="code=$1" got
  shift
  got="$(printf '%s\n' "$@" | ./code-changed.sh)"
  [ "$got" = "$want" ] || { echo "FAIL: $* gave $got, wanted $want"; exit 1; }
}

check false README.md docs/user-guide.md docs/images/a.png "specs/Gdrox architecture.md" CHANGELOG.md changelog.d/1-x.md
check true CHANGELOG.md crates/gdrox-core/src/db.rs
check true AGENTS.md
check true CLAUDE.md
check true TRADEMARKS.md
check true LICENSE
check true .agents/skills/triage/SKILL.md
check true crates/gdrox-core/README.md
[ "$(printf '' | ./code-changed.sh)" = code=true ] || { echo "FAIL: empty list"; exit 1; }
echo "code-changed: ok"
