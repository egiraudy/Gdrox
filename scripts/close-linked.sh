#!/usr/bin/env bash
# Closes the issues a just-merged PR fixes (#455). GitHub closes them itself when a person merges,
# but not when the merge gate merges with the workflow token, so the gate calls this after its merge.
# Usage: close-linked.sh <PR number> <issue number>...   Needs GH_REPO and an authenticated `gh`.
# An issue that is already closed is left alone. Tests stub `gh`: scripts/tests/close-linked.test.sh.
set -euo pipefail
pr="${1:?usage: close-linked.sh <PR> <issue>...}"; shift
for n in "$@"; do
  [[ "$n" =~ ^[0-9]+$ ]] || { echo "not an issue number: $n" >&2; exit 1; }
done
# Try every issue even when one fails, then exit non-zero so the gate warns.
failed=0
for n in "$@"; do
  if ! state="$(gh api "repos/$GH_REPO/issues/$n" --jq .state)"; then echo "#$n: could not read it" >&2; failed=1; continue; fi
  if [ "$state" != open ]; then echo "#$n: already $state"; continue; fi
  if gh issue close "$n" --reason completed --comment "Fixed by #$pr (merged by the merge gate, which GitHub does not close issues for)."; then
    echo "#$n: closed"
  else
    echo "#$n: could not close it" >&2; failed=1
  fi
done
exit "$failed"
