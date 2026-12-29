#!/usr/bin/env bash
# shellcheck disable=SC2015 # A && B || C: B is an echo that cannot fail here.
# Tests for scripts/check-ready.sh (#431). Run: scripts/tests/check-ready.test.sh
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
script="$here/../check-ready.sh"
fails=0

GOOD_LABELS=$'type:chore\narea:tooling\nlane:agent-pr\nsize:S\nsource:user\nstatus:triage'
GOOD_BODY=$'## Goal\nDo it.\n\n## Fix\nLike so.\n\n## Done when\n- [ ] it works'

# run <name> <expected exit> <expected output fragment> <labels> <body> [comments] [author]
run() {
  local name="$1" want="$2" frag="$3" out got
  out="$(ISSUE_LABELS="$4" ISSUE_BODY="$5" ISSUE_COMMENTS="${6:-}" ISSUE_AUTHOR="${7-Owner}" OWNER=owner "$script" 2>&1)"; got=$?
  if [ "$got" -ne "$want" ] || ! grep -qF -- "$frag" <<<"$out"; then
    echo "FAIL $name: exit $got (want $want), output: $out"; fails=$((fails + 1))
  else
    echo "ok   $name"
  fi
}

run "complete chore" 0 "ready:" "$GOOD_LABELS" "$GOOD_BODY"
run "no status yet" 0 "ready:" "${GOOD_LABELS%$'\nstatus:triage'}" "$GOOD_BODY"
run "What happens and Proposal count" 0 "ready:" "$GOOD_LABELS" $'### What happens\nx\n### Proposal\ny\n**Done when**\nz'
run "already ready" 1 "already has status:ready" "${GOOD_LABELS/status:triage/status:ready}" "$GOOD_BODY"
run "blocked status" 1 "already has status:blocked" "${GOOD_LABELS/status:triage/status:blocked}" "$GOOD_BODY"
run "no area" 1 "needs an area:" "${GOOD_LABELS/area:tooling$'\n'/}" "$GOOD_BODY"
run "no lane" 1 "exactly one lane:" "${GOOD_LABELS/lane:agent-pr$'\n'/}" "$GOOD_BODY"
run "two lanes" 1 "exactly one lane:" "$GOOD_LABELS"$'\nlane:auto' "$GOOD_BODY"
run "lane:human" 1 "lane:human is for a person" "${GOOD_LABELS/lane:agent-pr/lane:human}" "$GOOD_BODY"
run "no type" 1 "exactly one type:" "${GOOD_LABELS/type:chore$'\n'/}" "$GOOD_BODY"
run "audit" 1 "type:audit is never" "${GOOD_LABELS/type:chore/type:audit}" "$GOOD_BODY"
run "manual check" 1 "type:manual-check is never" "${GOOD_LABELS/type:chore/type:manual-check}" "$GOOD_BODY"
run "size L" 1 "size:S or size:M" "${GOOD_LABELS/size:S/size:L}" "$GOOD_BODY"
run "no size" 1 "size:S or size:M" "${GOOD_LABELS/size:S$'\n'/}" "$GOOD_BODY"
run "hold" 1 "hold label" "$GOOD_LABELS"$'\nhold' "$GOOD_BODY"
run "no Goal" 1 "no Goal or What happens" "$GOOD_LABELS" $'## Fix\nx\n## Done when\ny'
run "no Fix" 1 "no Fix or Proposal" "$GOOD_LABELS" $'## Goal\nx\n## Done when\ny'
run "no Done when" 1 "no Done when" "$GOOD_LABELS" $'## Goal\nx\n## Fix\ny'
run "heading only inside a code block" 1 "no Done when" "$GOOD_LABELS" $'## Goal\nx\n## Fix\ny\n```\n## Done when\n```'
run "heading only in a comment" 1 "no Done when" "$GOOD_LABELS" $'## Goal\nx\n## Fix\ny\n<!-- ## Done when -->'
run "heading only in a quote" 1 "no Done when" "$GOOD_LABELS" $'## Goal\nx\n## Fix\ny\n> ## Done when'
run "unapproved feature" 1 "approved label" "${GOOD_LABELS/type:chore/type:feature}" "$GOOD_BODY"
run "approved feature" 0 "ready:" "${GOOD_LABELS/type:chore/type:feature}"$'\napproved' "$GOOD_BODY"
run "bug without sev" 1 "needs exactly one sev:" "${GOOD_LABELS/type:chore/type:bug}" "$GOOD_BODY"
run "safety bug without repro" 1 "needs a repro" $'type:bug\nsev:P1\narea:executor\nlane:agent-pr\nsize:S' "$GOOD_BODY"
run "safety bug with repro" 0 "ready:" $'type:bug\nsev:P1\narea:executor\nlane:agent-pr\nsize:S' "$GOOD_BODY"$'\nRepro: crates/gdrox-sim/tests/x.rs'
run "non-safety bug needs no repro" 0 "ready:" $'type:bug\nsev:P3\narea:cli\nlane:agent-pr\nsize:S' "$GOOD_BODY"
run "Blocked by" 1 "Blocked by #N" "$GOOD_LABELS" "$GOOD_BODY"$'\nBlocked by #12'
run "Blocked by in code is an example" 0 "ready:" "$GOOD_LABELS" "$GOOD_BODY"$'\nUse `Blocked by #12` to block.'
run "Blocked by in an owner comment" 1 "owner comment names a blocker" "$GOOD_LABELS" "$GOOD_BODY" $'Waiting.\nBlocked by #12'
run "Blocked by in a comment's code is an example" 0 "ready:" "$GOOD_LABELS" "$GOOD_BODY" $'Use `Blocked by #12`.'
run "unclosed fence in one comment does not hide a blocker in the next" 1 "owner comment names a blocker" "$GOOD_LABELS" "$GOOD_BODY" $'```\nunclosed\x1eBlocked by #12'
# BLOCKERS_CLOSED=1: the unblock step has checked every blocker is closed, so the lines are history.
got="$(BLOCKERS_CLOSED=1 ISSUE_LABELS="$GOOD_LABELS" ISSUE_BODY="$GOOD_BODY"$'\nBlocked by #12' ISSUE_COMMENTS=$'Blocked by #13' ISSUE_AUTHOR=Owner OWNER=owner "$script" 2>&1)"; rc=$?
if [ "$rc" -eq 0 ] && grep -qF "ready:" <<< "$got"; then echo "ok   closed blockers are ignored"; else echo "FAIL closed blockers: $rc $got"; fails=$((fails + 1)); fi
got="$(BLOCKERS_CLOSED=1 ISSUE_LABELS="${GOOD_LABELS/size:S/size:L}" ISSUE_BODY="$GOOD_BODY"$'\nBlocked by #12' ISSUE_AUTHOR=Owner OWNER=owner "$script" 2>&1)"; rc=$?
if [ "$rc" -eq 1 ] && grep -qF "size:S or size:M" <<< "$got"; then echo "ok   closed blockers do not hide other failures"; else echo "FAIL other failures: $rc $got"; fails=$((fails + 1)); fi
run "issue by someone else" 1 "not filed by the owner" "$GOOD_LABELS" "$GOOD_BODY" "" stranger
run "no author given" 1 "not filed by the owner" "$GOOD_LABELS" "$GOOD_BODY" "" ""
run "author compared ignoring case" 0 "ready:" "$GOOD_LABELS" "$GOOD_BODY" "" OWNER
run "safety bug saying no repro yet" 1 "needs a repro" $'type:bug\nsev:P1\narea:executor\nlane:agent-pr\nsize:S' "$GOOD_BODY"$'\nNo repro yet.'
run "several reasons are all listed" 1 "no Done when" "${GOOD_LABELS/size:S/size:L}" $'## Goal\nx\n## Fix\ny'

# Risky areas and test paths come from the project config (#520).
SAFETY_LABELS=$'type:bug\nsev:P1\narea:executor\nlane:agent-pr\nsize:S'
run "safety bug naming only a simulator test" 0 "ready:" "$SAFETY_LABELS" "$GOOD_BODY"$'\nSee crates/gdrox-sim/tests/x.rs'
run "safety bug with steps" 0 "ready:" "$SAFETY_LABELS" "$GOOD_BODY"$'\nSteps to see it: rename a file.'
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
export TICKET_FLOW_CONFIG="$work/c.json"
run "missing config" 1 "config (.ticket-flow.json) is missing or invalid" "$GOOD_LABELS" "$GOOD_BODY"
jq '.areas |= map_values(.risky = false) | .areas.cli.risky = true | .checks.extra = []' "$here/../../.ticket-flow.json" > "$TICKET_FLOW_CONFIG"
run "an area the config calls risky" 1 "needs a repro" "${SAFETY_LABELS/executor/cli}" "$GOOD_BODY"
run "an area the config calls safe" 0 "ready:" "$SAFETY_LABELS" "$GOOD_BODY"
run "a test path the config doesn't name is no repro" 1 "needs a repro" "${SAFETY_LABELS/executor/cli}" "$GOOD_BODY"$'\nSee crates/gdrox-sim/tests/x.rs'
unset TICKET_FLOW_CONFIG

[ "$fails" -eq 0 ] && echo "all passed" || { echo "$fails failed"; exit 1; }
