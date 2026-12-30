#!/usr/bin/env bash
# Claims a status:ready ticket so that only one of several workers gets it (#496). Every agent uses
# the owner's one account, so neither the label nor the assignee can tell two workers apart. The
# claim comment can: GitHub puts comments in one order, and the first claim since the ticket last
# became status:ready wins. Claims from before that (a stale claim, a merged slice) don't count.
# Usage: claim.sh <issue> <branch> <session id> <tool, for example "Claude Code (<model>)">
# Exit 0: the ticket is yours. 1: it isn't, pick another. 2: something failed, read the message;
# don't build. Uses only the REST API, which is all a cloud session has. Needs an authenticated `gh`.
# Tests stub `gh`: scripts/tests/claim.test.sh.
set -euo pipefail
[ $# -eq 4 ] || { echo "usage: claim.sh <issue> <branch> <session id> <tool>" >&2; exit 2; }
n="$1" branch="$2" session="$3" tool="$4"
[[ "$n" =~ ^[0-9]+$ ]] || { echo "not an issue number: $n" >&2; exit 2; }
[[ "$session" =~ ^[A-Za-z0-9_.:-]+$ ]] || { echo "not a session id: $session" >&2; exit 2; }
owner="$(cat "$(dirname "$0")/maintainer")"
issue="repos/${GH_REPO:-"{owner}/{repo}"}/issues"
die() { echo "#$n: $*" >&2; exit 2; }

# Prints why the ticket can't be claimed, or nothing.
unready() {
  gh api "$issue/$n" --jq '
    if .state != "open" or .pull_request != null then "not an open issue"
    elif (.user.login | ascii_downcase) != ("'"$owner"'" | ascii_downcase) then "not opened by the owner"
    elif [.labels[].name | select(startswith("status:"))] != ["status:ready"] then "not status:ready"
    elif .assignees != [] then "already assigned"
    else empty end'
}

why="$(unready)" || die "could not read the issue"
[ -z "$why" ] || { echo "#$n: $why"; exit 1; }

mine="$(gh api "$issue/$n/comments" --jq .id -f body="Claimed: working on it in branch $branch.

Session: $session

Claimed by $tool on behalf of the maintainer.")" || die "could not post the claim"
# Only ever this script's own comment, so a claim that lost doesn't stay in the thread.
withdraw() {
  gh api -X DELETE "$issue/comments/$mine" --silent || echo "#$n: could not delete claim comment $mine" >&2
}

# The timeline has comments and label changes in one order. Wait first, so a claim posted just
# before this one shows up; and never decide from a timeline that doesn't have this claim yet.
first=""
for _ in 1 2 3 4 5; do
  sleep "${CLAIM_WAIT:-3}"
  events="$(gh api --paginate "$issue/$n/timeline?per_page=100" --jq '.[]
    | if .event == "labeled" and .label.name == "status:ready" then "ready"
      elif .event == "commented" and (.user.login | ascii_downcase) == ("'"$owner"'" | ascii_downcase)
        and ((.body // "") | startswith("Claimed:")) then "claim \(.id)"
      else empty end')" || continue
  claims="$(awk '$1 == "ready" { c = ""; next } { c = c $2 "\n" } END { printf "%s", c }' <<< "$events")"
  if grep -qxF "$mine" <<< "$claims"; then first="${claims%%$'\n'*}"; break; fi
done
[ -n "$first" ] || { withdraw; die "could not confirm the claim, so withdrew it"; }
if [ "$first" != "$mine" ]; then
  withdraw
  echo "#$n: claimed first by another worker (comment $first)"; exit 1
fi

# The owner may have parked or closed the ticket meanwhile.
why="$(unready)" || { withdraw; die "could not re-read the issue, so withdrew the claim"; }
[ -z "$why" ] || { withdraw; echo "#$n: $why"; exit 1; }

{ gh api "$issue/$n/labels" -f 'labels[]=status:in-progress' --silent &&
  gh api -X DELETE "$issue/$n/labels/status:ready" --silent &&
  gh api "$issue/$n/assignees" -f "assignees[]=$owner" --silent; } ||
  die "the claim is yours (comment $mine), but the labels or the assignee are not all set: finish them by hand"
echo "#$n: claimed (comment $mine)"
