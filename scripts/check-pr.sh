#!/usr/bin/env bash
# Checks a PR's title and body against the merge gates of docs/ticket-workflow.md.
# Reads PR_TITLE and PR_BODY from the environment (never from arguments: they are untrusted).
# Prints every problem found and exits 1 if there is any.
# Usage: PR_TITLE=... PR_BODY=... scripts/check-pr.sh
set -euo pipefail

title="${PR_TITLE:-}"
# HTML comments are template hints, not content: drop them (they may span lines).
body="$(printf '%s' "${PR_BODY:-}" | perl -0pe 's/<!--.*?-->//gs')"
problems=0

fail() { echo "::error::$1"; problems=$((problems + 1)); }

if ! printf '%s' "$title" | grep -qE '^(fix|feat|perf|test|docs|chore): [^ ]'; then
  fail "Title must be 'type: summary', with type one of fix, feat, perf, test, docs or chore."
fi

# The in-review job in .github/workflows/tickets.yml uses the same keywords: change both together.
if ! printf '%s' "$body" | grep -qiE '(^|[^[:alnum:]])(fix(es|ed)?|close[sd]?|resolve[sd]?|part of) #[0-9]+'; then
  fail "Body must link its issue: 'Fixes #N' (or 'Part of #N' for a step of a bigger ticket)."
fi

# Text on the Specs line itself, or a list right under it.
if ! printf '%s' "$body" | perl -0ne 'exit(/^[*_]*Specs:[*_]*[ \t]*(?:[*_]*[^\s*_]|\r?\n\s*[-*+] +\S)/m ? 0 : 1)'; then
  fail "Body must have a 'Specs:' line naming the spec sections changed, or 'n/a' and why."
fi

if [ "$problems" -eq 0 ]; then
  echo "Title, issue link and Specs line are all present."
fi
[ "$problems" -eq 0 ]
