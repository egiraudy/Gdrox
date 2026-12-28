#!/usr/bin/env bash
# shellcheck disable=SC2015,SC2016 # Literal backticks in test bodies; in A && B || C the B is an echo that cannot fail.
# Tests for scripts/ticket-text.sh (#441). Run: scripts/tests/ticket-text.test.sh
set -uo pipefail
script="$(cd "$(dirname "$0")" && pwd)/../ticket-text.sh"
fails=0
# check <name> <mode> <text> <expected exit> <expected stdout>
check() {
  local out got
  out="$(printf '%s' "$3" | "$script" "$2")"; got=$?
  if [ "$got" -ne "$4" ] || [ "$out" != "$5" ]; then
    echo "FAIL $1: exit $got (want $4), output: $out"; fails=$((fails + 1))
  else echo "ok   $1"; fi
}
SPLIT=$'**Split into two sub-issues.**\n\nBlocked by #1\nBlocked by #2'
check "blockers on separate lines" blockers $'Blocked by #1\nBlocked by #2' 0 $'1\n2'
check "blockers in a list" blockers "Blocked by #3, #4 and #5" 0 $'3\n4\n5'
check "blocker in code is an example" blockers 'Use `Blocked by #9`.' 0 ""
check "blocker in a fence is an example" blockers $'```\nBlocked by #9\n```' 0 ""
check "blocker in a quote is an example" blockers "> Blocked by #9" 0 ""
check "umbrella" umbrella "$SPLIT" 0 ""
check "split into without a blocker is not an umbrella" umbrella "We could split into two PRs." 1 ""
check "split into in the middle of a sentence is not an umbrella" umbrella $'We could split into two PRs.\nBlocked by #1' 1 ""
check "split into as a heading" umbrella $'## Split into two\nBlocked by #1' 0 ""
check "blocker without split into is not an umbrella" umbrella "Blocked by #1" 1 ""
check "split into in code is an example" umbrella $'Use `Split into` like so.\nBlocked by #1' 1 ""
check "split into in a quote is an example" umbrella $'> Split into x\nBlocked by #1' 1 ""
check "split into in a fence is an example" umbrella $'```\nSplit into x\n```\nBlocked by #1' 1 ""
check "unknown mode" bogus "x" 2 ""
[ "$fails" -eq 0 ] && echo "all passed" || { echo "$fails failed"; exit 1; }
