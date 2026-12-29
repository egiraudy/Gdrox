#!/usr/bin/env bash
# Decides whether an owner-filed issue is complete enough to skip the daily triage run and go
# straight to status:ready (docs/ticket-workflow.md, Definition of Ready; #431).
# It only checks what a script can check. It never picks a label: the owner (or the triage skill)
# already set them, and this never lowers a lane.
# Reads ISSUE_LABELS (one label per line), ISSUE_BODY, ISSUE_AUTHOR and OWNER, and optionally
# ISSUE_COMMENTS (the owner's comments on the issue, only, separated by \x1e), from the environment, never from
# arguments: the body and comments are untrusted text.
# BLOCKERS_CLOSED=1 (set only by the unblock step of tickets.yml, which has just checked that every
# named blocker is closed) skips the "Blocked by #N" check, since those lines are now history.
# Prints every reason the issue stays in triage and exits 1 if there is any; exits 0 when it is ready.
# Usage: ISSUE_LABELS=... ISSUE_BODY=... scripts/check-ready.sh
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"

# Which areas are risky and where their tests live: .ticket-flow.json. Without it nothing is ready.
config="$("$here/config.sh" .)" || { echo "not ready: the project config (.ticket-flow.json) is missing or invalid"; exit 1; }
risky_areas="$(jq -r '.areas | to_entries[] | select(.value.risky) | "area:\(.key)"' <<<"$config")"

labels="${ISSUE_LABELS:-}"
body="$(printf '%s' "${ISSUE_BODY:-}" | "$here/strip-markdown.sh")"
# ISSUE_COMMENTS holds one comment per \x1e-separated record. Each is stripped on its own, so an
# unclosed code fence in one comment can't swallow a "Blocked by #N" in the next.
comments=""
while IFS= read -r -d $'\x1e' c || [ -n "$c" ]; do
  comments+="$(printf '%s' "$c" | "$here/strip-markdown.sh")"$'\n'
  c=""
done <<< "${ISSUE_COMMENTS:-}"
reasons=0

no() { echo "not ready: $1"; reasons=$((reasons + 1)); }
has() { grep -qxF "$1" <<<"$labels"; }
count() { printf '%s\n' "$labels" | grep -c "^$1" || true; }
# A heading line ("## Fix", "### Done when", "**Fix**") naming one of the alternatives.
heading() {
  printf '%s' "$body" | perl -0ne 'exit(/^[ ]{0,3}(?:\#{1,6}[ \t]*|\*\*[ \t]*)(?:'"$1"')\b/mi ? 0 : 1)'
}

# Only the owner's own issues are fast-tracked (the workflow also checks this before calling us).
author="$(printf '%s' "${ISSUE_AUTHOR:-}" | tr '[:upper:]' '[:lower:]')"
owner="$(printf '%s' "${OWNER:-}" | tr '[:upper:]' '[:lower:]')"
{ [ -n "$owner" ] && [ "$author" = "$owner" ]; } || no "the issue was not filed by the owner"

# Status: only a fresh issue (none yet, or the triage label) is placed here.
other_status="$(printf '%s\n' "$labels" | grep '^status:' | grep -vxF 'status:triage' || true)"
[ -z "$other_status" ] || no "it already has $(printf '%s' "$other_status" | tr '\n' ' ')"

# type: exactly one, and one an agent may build without a person deciding something first.
[ "$(count 'type:')" -eq 1 ] || no "it needs exactly one type: label"
for t in type:audit type:manual-check type:release; do
  ! has "$t" || no "$t is never fast-tracked"
done

# lane: exactly one, and not lane:human. This script never sets or lowers it.
[ "$(count 'lane:')" -eq 1 ] || no "it needs exactly one lane: label"
! has lane:human || no "lane:human is for a person"

grep -q '^area:' <<<"$labels" || no "it needs an area: label"

if has type:bug; then
  [ "$(count 'sev:')" -eq 1 ] || no "a bug needs exactly one sev: label"
fi

# size: S or M. An L must be split first.
{ [ "$(count 'size:')" -eq 1 ] && { has size:S || has size:M; }; } || no "it needs size:S or size:M"

! has hold || no "it carries the hold label"
if has type:feature && ! has approved; then no "a feature waits for the owner's approved label"; fi

heading 'Goal|What happens' || no "the body has no Goal or What happens section"
heading 'Fix|Proposal|Proposed fix' || no "the body has no Fix or Proposal section"
heading 'Done when' || no "the body has no Done when section"

# Bugs in risky areas need a repro: a test file where checks.extra wants one, or exact steps.
if has type:bug && [ -n "$risky_areas" ] && grep -qxF "$risky_areas" <<<"$labels"; then
  # "no repro yet" and "needs a repro" don't count as one.
  claims="$(printf '%s' "$body" | perl -0pe 's/\b(?:no|without|missing|needs?)\s+(?:a\s+)?repro\w*//gi')"
  jq -e --arg claims "$claims" '["repro", "steps to", (.checks.extra[].test // empty)]
      | any(.[]; . as $p | $claims | test($p; "i"))' <<<"$config" >/dev/null ||
    no "a bug in a risky area needs a repro (a test or exact steps)"
fi

# Same blocker syntax as extract_blockers in tickets.yml: change them together. The owner's
# comments count too: a "Blocked by #N" comment keeps the issue out however late a label arrives.
if [ "${BLOCKERS_CLOSED:-}" != 1 ] && grep -qiE '(^|[^[:alnum:]_])blocked[[:space:]]+by[[:space:]]+#[0-9]+' <<<"$body"$'\n'"$comments"; then
  no "the body or an owner comment names a blocker (Blocked by #N)"
fi

if [ "$reasons" -eq 0 ]; then
  echo "ready: labels and body satisfy the Definition of Ready."
fi
[ "$reasons" -eq 0 ]
