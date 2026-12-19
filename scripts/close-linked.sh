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
for n in "$@"; do
  state="$(gh api "repos/$GH_REPO/issues/$n" --jq .state)"
  if [ "$state" != open ]; then echo "#$n: already $state"; continue; fi
  gh issue close "$n" --reason completed --comment "Fixed by #$pr (merged by the merge gate, which GitHub does not close issues for)."
  echo "#$n: closed"
done
