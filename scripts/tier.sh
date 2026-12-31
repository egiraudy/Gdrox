#!/usr/bin/env bash
# Decides how strong an agent a ticket gets: light, standard or deep (docs/ticket-workflow.md, Tiers; #523).
# Reads ISSUE_LABELS (one label per line) from the environment. The risky areas come from
# .ticket-flow.json (scripts/config.sh); without a valid config it prints no tier and exits 1.
# The tier says who builds or reviews, never the lane or what may merge.
# Usage: ISSUE_LABELS=... scripts/tier.sh              the tier that builds the ticket
#        ISSUE_LABELS=... scripts/tier.sh --fixes <n>  the tier for the next fix of a PR that has had <n>
#                                                      "Verdict: fix" reviews: one tier up from 2 on
#        ISSUE_LABELS=... scripts/tier.sh --review     the tier that reviews the PR
# Tests: scripts/tests/tier.test.sh
set -euo pipefail
usage() { echo "usage: ISSUE_LABELS=... tier.sh [--fixes <n> | --review]" >&2; exit 2; }

fixes=0 review=""
case "$#:${1:-}" in
  0:) ;;
  1:--review) review=1 ;;
  2:--fixes) fixes="$2"; [[ "$fixes" =~ ^[0-9]{1,4}$ ]] || usage ;;
  *) usage ;;
esac

labels="${ISSUE_LABELS:-}"
risky_areas="$("$(dirname "$0")/config.sh" '.areas | to_entries[] | select(.value.risky) | "area:\(.key)"')"

has() { grep -qxF "$1" <<<"$labels"; }
types="$(grep '^type:' <<<"$labels" | sort -u || true)"
risky=""
if [ -n "$risky_areas" ] && grep -qxF "$risky_areas" <<<"$labels"; then risky=1; fi
severe=""
if has sev:P0 || has sev:P1; then severe=1; fi

# A review ignores the override and what built the PR.
if [ -n "$review" ]; then
  if [ -n "$risky$severe" ]; then echo deep; else echo standard; fi
  exit 0
fi

# The owner's override. If there are several, the strongest wins.
if has tier:deep; then tier=deep
elif has tier:standard; then tier=standard
elif has tier:light; then tier=light
# The table in docs/ticket-workflow.md: the first matching row wins.
elif [ -n "$severe" ]; then tier=deep
elif [ -n "$risky" ] && { [ -z "$types" ] || grep -qvxE 'type:(docs|test)' <<<"$types"; }; then tier=deep
elif [ "$types" = type:docs ]; then tier=light
elif [ "$types" = type:chore ] && has size:S; then tier=light
else tier=standard
fi

if [ "$((10#$fixes))" -ge 2 ]; then
  case "$tier" in light) tier=standard ;; *) tier=deep ;; esac
fi
echo "$tier"
