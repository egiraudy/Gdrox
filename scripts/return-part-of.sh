#!/usr/bin/env bash
# Returns the tickets a just-merged "Part of #N" PR only stepped on to status:ready (#490). Such a
# PR does not close its ticket, so the ticket would stay status:in-review (assigned, no open PR)
# until the triage run notices. Leaves an issue alone when the PR also says "Fixes #N", when it is
# closed, when it is not in-review or in-progress, or when another open PR still names it.
# Usage: return-part-of.sh <PR number>   Needs GH_REPO and an authenticated `gh`.
# Called from tickets.yml (PR closed and merged) and from merge-gate.yml, whose merges start no
# workflows. Same strip rules and keywords as extract_fixes in tickets.yml and scripts/check-pr.sh:
# change them together. Tests stub `gh`: scripts/tests/return-part-of.test.sh.
set -euo pipefail
pr="${1:?usage: return-part-of.sh <PR>}"
[[ "$pr" =~ ^[0-9]+$ ]] || { echo "not a PR number: $pr" >&2; exit 1; }

# refs <part|fix>: issue numbers a PR body links that way, one per line. The body is untrusted: it
# only ever reaches perl on stdin.
refs() {
  perl -0ne '
    BEGIN { $k = shift }
    s/\r\n?/\n/g;
    s/<!--.*?-->//gs;
    s/^[ ]{0,3}(`{3,}|~{3,})[^\n]*(?:\n.*?(?:^[ ]{0,3}\1[ \t]*$|\z)|\z)//gms;
    s/^[ ]{0,3}>[^\n]*$//gm;
    s/(?<!`)(`+)(?!`)[^\n]*?(?<!`)\1(?!`)//g;
    $re = $k eq "part" ? qr/part of/i : qr/(?:fix(?:es|ed)?|close[sd]?|resolve[sd]?)/i;
    while (/(?:^|[^A-Za-z0-9_])$re #([0-9]+)/g) { print "$1\n"; }
  ' "$1" | sort -nu
}

out="$(gh api "repos/$GH_REPO/pulls/$pr" --jq '.merged, (.body // "")')"
[ "${out%%$'\n'*}" = true ] || { echo "#$pr: not merged, nothing to do"; exit 0; }
body="${out#*$'\n'}"

fixes="$(printf '%s' "$body" | refs fix)"
issues="$(printf '%s' "$body" | refs part)"
[ -n "$issues" ] || exit 0

open_prs="$(gh api --paginate "repos/$GH_REPO/pulls?state=open&per_page=100" \
  --jq '.[] | select((.head.repo.full_name // "") == "'"$GH_REPO"'") | [.number, (.body // "")] | @json')"

for n in $issues; do
  if printf '%s\n' "$fixes" | grep -qxF "$n"; then echo "#$n: also fixed by #$pr, left to GitHub"; continue; fi
  info="$(gh issue view "$n" --json state,labels,assignees 2>/dev/null)" || { echo "#$n: MISSING, left alone"; continue; }
  state="$(printf '%s' "$info" | jq -r '.state')"
  if [ "$state" != OPEN ]; then echo "#$n: $state, left alone"; continue; fi
  statuses="$(printf '%s' "$info" | jq -r '[.labels[].name | select(startswith("status:"))] | join(",")')"
  if [ "$statuses" != status:in-review ] && [ "$statuses" != status:in-progress ]; then
    echo "#$n: ${statuses:-no status}, left alone"; continue
  fi
  other=""
  while IFS= read -r prow; do
    [ -n "$prow" ] || continue
    [ "$(printf '%s' "$prow" | jq -r '.[0]')" != "$pr" ] || continue
    pbody="$(printf '%s' "$prow" | jq -r '.[1]')"
    if { printf '%s' "$pbody" | refs part; printf '%s' "$pbody" | refs fix; } | grep -qxF "$n"; then
      other="${other:+$other, }#$(printf '%s' "$prow" | jq -r '.[0]')"
    fi
  done <<< "$open_prs"
  if [ -n "$other" ]; then echo "#$n: still named by open PR $other, left alone"; continue; fi

  args=(--remove-label "$statuses" --add-label status:ready)
  while IFS= read -r a; do
    [ -n "$a" ] && args+=(--remove-assignee "$a")
  done <<< "$(printf '%s' "$info" | jq -r '.assignees[].login')"
  gh issue edit "$n" "${args[@]}" >/dev/null
  gh issue comment "$n" --body "PR #$pr merged as Part of #$n. Returned to status:ready and unassigned for the next slice." >/dev/null
  echo "#$n: status:ready (was $statuses)"
  # A label set with this token starts no workflow, so native-status won't run for it.
  gh api -X PATCH "repos/$GH_REPO/issues/$n" -f status='Todo' --silent \
    || echo "::warning::#$n: native status not set; the daily sweep retries"
done
