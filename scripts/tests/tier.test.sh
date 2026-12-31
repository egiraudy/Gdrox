#!/usr/bin/env bash
# Tests for scripts/tier.sh and the agent file of each tier (#523).
# Run: scripts/tests/tier.test.sh
set -uo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
fails=0

# tier <name> <expected> "<labels, space separated>" [options for tier.sh]
tier() {
  local name="$1" want="$2" labels="$3" got; shift 3
  got="$(ISSUE_LABELS="$(tr ' ' '\n' <<<"$labels")" "$root/scripts/tier.sh" "$@" 2>&1)"
  if [ "$got" = "$want" ]; then echo "ok   $name"
  else echo "FAIL $name: wanted $want, got $got"; fails=$((fails + 1)); fi
}

# --- deep: P0 or P1, or a risky area that is not docs or tests only
tier "P0" deep "type:bug sev:P0 area:cli size:S"
tier "P1" deep "type:bug sev:P1 area:mac-app size:S"
tier "P1 docs" deep "type:docs sev:P1 area:docs size:S"
tier "a mild bug in a risky area" deep "type:bug sev:P3 area:planner size:S"
tier "a small chore in a risky area" deep "type:chore area:db size:S"
tier "a risky area next to a safe one" deep "type:feature area:cli area:fs size:M"
tier "docs and code in a risky area" deep "type:docs type:chore area:db size:S"
# --- light: docs, small chores
tier "docs" light "type:docs area:docs size:M"
tier "docs in a risky area" light "type:docs area:planner size:S"
tier "a small chore" light "type:chore area:tooling size:S"
# --- standard: everything else
tier "a bigger chore" standard "type:chore area:tooling size:M"
tier "a mild bug in a safe area" standard "type:bug sev:P2 area:cli size:S"
tier "tests in a risky area" standard "type:test area:planner size:S"
tier "a feature in a safe area" standard "type:feature approved area:mac-app size:S"
# --- missing labels
tier "no labels" standard ""
tier "no type" standard "area:cli size:S"
tier "a chore with no size" standard "type:chore area:tooling"
tier "a risky area with no type" deep "area:planner"
tier "a label that only starts like a risky area" standard "type:bug sev:P2 area:db-tools"
# --- the owner's override
tier "override down" light "type:bug sev:P0 area:planner tier:light"
tier "override to standard" standard "type:docs area:docs tier:standard"
tier "override up" deep "type:docs area:docs tier:deep"
tier "conflicting overrides: the strongest wins" deep "type:docs tier:light tier:deep"
tier "conflicting overrides, whatever the order" standard "type:docs tier:standard tier:light"
tier "an unknown override is ignored" light "type:docs tier:huge"
# --- two "Verdict: fix" reviews move the next fix up one tier
tier "one fix review" light "type:docs" --fixes 1
tier "two fix reviews: light" standard "type:docs" --fixes 2
tier "two fix reviews: standard" deep "type:test" --fixes 2
tier "two fix reviews: deep stays" deep "sev:P0" --fixes 2
tier "more fix reviews: still one tier up" standard "type:docs" --fixes 5
tier "two fix reviews on top of an override" standard "sev:P0 tier:light" --fixes 2
# --- reviews
tier "review of a risky area" deep "type:chore area:db size:S" --review
tier "review of docs in a risky area" deep "type:docs area:db" --review
tier "review of a P1" deep "type:bug sev:P1 area:cli" --review
tier "review of docs" standard "type:docs area:docs" --review
tier "review ignores an override down" deep "type:bug sev:P0 tier:light" --review
tier "review ignores an override up" standard "type:docs tier:deep" --review

# --- bad input: no tier on stdout
refused() {
  local name="$1" want="$2" out rc; shift 2
  out="$("$@" 2>/dev/null)"; rc=$?
  if [ "$rc" -eq "$want" ] && [ -z "$out" ]; then echo "ok   $name"
  else echo "FAIL $name: exit $rc, stdout '$out'"; fails=$((fails + 1)); fi
}
refused "--fixes with no number" 2 "$root/scripts/tier.sh" --fixes
refused "--fixes with text" 2 "$root/scripts/tier.sh" --fixes two
refused "an unknown option" 2 "$root/scripts/tier.sh" --deep
echo '{}' > "$work/bad.json"
refused "a bad config" 1 env TICKET_FLOW_CONFIG="$work/bad.json" ISSUE_LABELS=type:docs "$root/scripts/tier.sh"

# --- each tier's agent file asks for the model and effort in the workflow page's table
while read -r t model effort; do
  file="$root/.claude/agents/tier-$t.md"
  front="$(awk '/^---$/ { n++; next } n == 1' "$file")"
  if grep -qxF "name: tier-$t" <<<"$front" && grep -qxF "model: $model" <<<"$front" &&
    grep -qxF "effort: $effort" <<<"$front" &&
    grep -qi "^| \*\*$t\*\* |.*| $model, $effort |$" "$root/docs/ticket-workflow.md"; then echo "ok   agent file: $t"
  else echo "FAIL agent file or tier table: $t should be $model, $effort"; fails=$((fails + 1)); fi
done <<'AGENTS'
light sonnet medium
standard opus medium
deep opus high
AGENTS

[ "$fails" -eq 0 ] && echo "tier.test.sh: all passed"
exit "$((fails > 0))"
