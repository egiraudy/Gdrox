#!/usr/bin/env bash
# shellcheck disable=SC2015,SC2016 # Literal backticks in test bodies; in A && B || C the B is an echo that cannot fail.
# Tests for scripts/review-identity.sh (#443). Run: scripts/tests/review-identity.test.sh
set -uo pipefail
script="$(cd "$(dirname "$0")" && pwd)/../review-identity.sh"
fails=0
# check <name> <expected exit> <expected stdout> <text> <mode> [args]
check() {
  local name="$1" want="$2" wantout="$3" text="$4" out got
  shift 4
  out="$(printf '%s' "$text" | "$script" "$@")"; got=$?
  if [ "$got" -ne "$want" ] || [ "$out" != "$wantout" ]; then
    echo "FAIL $name: exit $got (want $want), output: $out"; fails=$((fails + 1))
  else echo "ok   $name"; fi
}
BODY=$'Fixes #1\n\nBuilder: local_abc123\n'
REV=$'Looks fine.\nReviewed: abc\nReviewer: local_def456\nVerdict: Ship.'
check "builder line" 0 "local_abc123" "$BODY" builder
check "no builder line" 0 "" "Fixes #1" builder
check "builder in a comment is an example" 0 "" $'<!-- Builder: x -->' builder
check "builder in code is an example" 0 "" 'Write `Builder: x`.' builder
check "builder in a fence is an example" 0 "" $'```\nBuilder: x\n```' builder
check "builder mid-line is not a line" 0 "" "see Builder: x" builder
check "reviewer line" 0 "local_def456" "$REV" reviewer
check "two reviewer lines name nobody" 0 "" $'Reviewer: a\nReviewer: b' reviewer
check "reviewer in a quote is an example" 0 "" "> Reviewer: a" reviewer
check "different reviewer counts" 0 "" "$REV" independent "local_abc123"
check "same session as the builder does not count" 1 "" $'Reviewer: local_abc123\nVerdict: Ship.' independent "local_abc123"
check "same as one of two builders does not count" 1 "" $'Reviewer: b' independent $'a\nb'
check "id that only contains the builder's still counts" 0 "" $'Reviewer: local_abc1234' independent "local_abc123"
check "no reviewer line does not count when a builder is named" 1 "" "Verdict: Ship." independent "local_abc123"
check "two reviewer lines do not count" 1 "" $'Reviewer: a\nReviewer: b' independent "local_abc123"
check "reviewer only in a fence does not count" 1 "" $'```\nReviewer: x\n```' independent "local_abc123"
check "no builder named: any review counts" 0 "" "Verdict: Ship." independent ""
check "unknown mode" 2 "" "x" bogus
[ "$fails" -eq 0 ] && echo "all passed" || { echo "$fails failed"; exit 1; }
