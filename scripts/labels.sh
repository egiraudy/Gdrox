#!/usr/bin/env bash
# Creates or updates every issue label of the ticket workflow (docs/ticket-workflow.md).
# Safe to rerun. Needs the `gh` CLI, signed in with write access to the repository.
# The product name, area labels and severity descriptions come from .ticket-flow.json (scripts/config.sh).
# Usage: scripts/labels.sh [owner/repo]
set -euo pipefail
config="$(dirname "$0")/config.sh"
# Read before the first gh call, so a bad config changes no label.
areas="$("$config" '.areas | to_entries[] | "\(.key):\(.value.description)"')"
product="$("$config" '.product.name')"
severities="$("$config" '.product.severities | .P0, .P1, .P2, .P3')"
repo="${1:-$(gh repo view --json nameWithOwner --jq .nameWithOwner)}"

label() { gh label create "$1" --repo "$repo" --color "$2" --description "$3" --force >/dev/null; echo "  $1"; }

# Old labels renamed in place, so closed issues keep them under the new name.
rename() {
  if grep -qx "$1" <<<"$(gh label list --repo "$repo" --limit 200 --json name --jq '.[].name')"; then
    gh label edit "$1" --repo "$repo" --name "$2" >/dev/null && echo "  renamed $1 -> $2"
  fi
}
rename bug type:bug
rename enhancement type:feature
rename documentation type:docs
for unused in "help wanted" "good first issue" "question"; do
  gh label delete "$unused" --repo "$repo" --yes >/dev/null 2>&1 && echo "  deleted $unused" || true
done

echo "type:"
label type:bug          d73a4a "$product does something wrong"
label type:feature      a2eeef "New behavior a user can see"
label type:test         bfd4f2 "Tests only: coverage, mutation gaps, simulator scenarios"
label type:chore        c5def5 "Dependencies, tooling, refactors, cleanup"
label type:docs         0075ca "Docs and specs only"
label type:audit        5319e7 "Outside report: triaged into child tickets, never worked directly"
label type:manual-check fef2c0 "Only a person can check it (real Drive, account or hardware)"
label type:release      0e8a16 "Release process and release tasks"

echo "sev: (bugs only)"
{
  read -r p0; read -r p1; read -r p2; read -r p3
} <<<"$severities"
label sev:P0 b60205 "$p0"
label sev:P1 d93f0b "$p1"
label sev:P2 fbca04 "$p2"
label sev:P3 fef2c0 "$p3"

echo "area:"
while IFS= read -r a; do
  label "area:${a%%:*}" ededed "${a#*:}"
done <<<"$areas"

echo "status:"
label status:triage         fbca04 "New, not checked yet"
label status:backlog        bfd4f2 "Valid, but not now; the owner decides when"
label status:needs-info     f9d0c4 "Something required is missing; see the latest comment"
label status:needs-decision d876e3 "Waiting for an owner decision"
label status:ready          0e8a16 "Can be picked up"
label status:in-progress    1d76db "Claimed; a branch exists"
label status:in-review      5319e7 "A linked PR is open"
label status:blocked        b60205 "Waiting on another ticket (Blocked by #N)"

echo "lane:"
label lane:auto     c2e0c6 "An agent may build and merge once every gate passes"
label lane:agent-pr bfdadc "An agent builds; person merges (24h veto for sev:P2/P3 non-hard-stop)"
label lane:human    e99695 "A person does it or decides"

echo "approval:"
label approved 0e8a16 "Owner approved this feature to be built (only the owner adds it)"

echo "size:"
label size:S c2e0c6 "Under 150 changed lines"
label size:M fef2c0 "Under 600 changed lines"
label size:L f9d0c4 "Bigger: split before it is ready"

echo "tier: (an override; only the owner adds it)"
label tier:light    c2e0c6 "Build with the light tier, whatever the other labels say (only the owner adds it)"
label tier:standard fef2c0 "Build with the standard tier, whatever the other labels say (only the owner adds it)"
label tier:deep     f9d0c4 "Build with the deep tier, whatever the other labels say (only the owner adds it)"

echo "other:"
label breaking         b60205 "Changes a stored format, IPC protocol or CLI flag"
label hold             d93f0b "Veto/pause merge-gate auto-merge on this PR"
label source:user      ededed "Asked for by the owner"
label source:mutants   ededed "Found by a mutation run"
label source:audit-117 ededed "From audit #117"
label source:audit-226 ededed "From audit #226"
