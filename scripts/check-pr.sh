#!/usr/bin/env bash
# Checks a PR's title and body against the merge gates of docs/ticket-workflow.md.
# Reads PR_TITLE and PR_BODY from the environment (never from arguments: they are untrusted).
# Prints every problem found and exits 1 if there is any.
# Usage: PR_TITLE=... PR_BODY=... scripts/check-pr.sh
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"

title="${PR_TITLE:-}"
# Inline code stays: a Specs or Changelog line may be nothing but `a file name`.
body="$(printf '%s' "${PR_BODY:-}" | "$here/strip-markdown.sh" --keep-inline-code)"
problems=0

fail() { echo "::error::$1"; problems=$((problems + 1)); }

if ! grep -qE '^(fix|feat|perf|test|docs|chore): [^ ]' <<<"$title"; then
  fail "Title must be 'type: summary', with type one of fix, feat, perf, test, docs or chore."
fi

# Inline code never links. Same keywords as the in-review job in .github/workflows/tickets.yml,
# plus "part of": change both together.
link_body="$(printf '%s' "${PR_BODY:-}" | "$here/strip-markdown.sh")"
if ! grep -qiE '(^|[^[:alnum:]_])(fix(es|ed)?|close[sd]?|resolve[sd]?|part of) #[0-9]+' <<<"$link_body"; then
  fail "Body must link its issue: 'Fixes #N' (or 'Part of #N' for a step of a bigger ticket)."
fi

# Text on the Specs line itself, or a list right under it.
if ! printf '%s' "$body" | perl -0ne 'exit(/^[*_]*Specs:[*_]*[ \t]*(?:[*_]*[^\s*_]|\r?\n\s*[-*+] +\S)/m ? 0 : 1)'; then
  fail "Body must have a 'Specs:' line naming the spec sections changed, or 'n/a' and why."
fi

# Same shape as the Specs line: text on the line itself, or a list right under it.
if ! printf '%s' "$body" | perl -0ne 'exit(/^[*_]*Changelog:[*_]*[ \t]*(?:[*_]*[^\s*_]|\r?\n\s*[-*+] +\S)/m ? 0 : 1)'; then
  fail "Body must have a 'Changelog:' line naming the CHANGELOG.md section you added a line to."
fi

if [ "$problems" -eq 0 ]; then
  echo "Title, issue link, Specs line and Changelog line are all present."
fi
[ "$problems" -eq 0 ]
