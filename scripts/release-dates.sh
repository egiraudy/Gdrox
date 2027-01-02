#!/usr/bin/env bash
# Publish dates for the releases lock-changes.sh prints (#581). Reads "name version" lines on stdin and
# prints a JSON list of {name, version, created_at, yanked} from crates.io. A release it cannot look up
# is left out, so merge-eligibility.sh sends the PR to a person. Tests: release-dates.test.sh (stubs curl).
set -euo pipefail
out='[]'
while read -r name version; do
  [[ "$name" =~ ^[A-Za-z0-9_-]+$ && "$version" =~ ^[0-9A-Za-z.+-]+$ ]] || continue
  sleep "${REGISTRY_WAIT:-1}" # crates.io asks crawlers for at most one request a second
  release="$(curl -fsS --max-time 20 -A "ticket-workflow-merge-gate" "https://crates.io/api/v1/crates/$name/$version" </dev/null \
    | jq -c --arg name "$name" --arg version "$version" '.version | {$name, $version, created_at, yanked}')" || continue
  out="$(jq -c --argjson r "$release" '. + [$r]' <<<"$out")"
done
printf '%s\n' "$out"
