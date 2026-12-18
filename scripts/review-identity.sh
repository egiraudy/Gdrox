#!/usr/bin/env bash
# Who built a PR and who reviewed it, for the review-gate in .github/workflows/merge-gate.yml (#443).
# Every agent comments through the owner's one account, so the gate tells a self-written review from
# an independent one by a session id: the PR body says `Builder: <id>`, the review says `Reviewer: <id>`.
# Reads one PR body or review comment on stdin; ignores HTML comments, fenced code, quoted lines and
# inline code (the strip rules of scripts/ticket-text.sh: change them together).
#   builder              print every `Builder: <id>` id (one per line)
#   reviewer             print the `Reviewer: <id>` id, only when there is exactly one such line
#   independent <ids>    stdin is a review, <ids> the builder ids (newline separated, may be empty):
#                        exit 0 when the review counts: no builder is named, or the review has one
#                        Reviewer line and its id is none of the builders'. Else exit 1.
# An id is letters, digits and `_ . : -`. Tests: scripts/tests/review-identity.test.sh.
set -euo pipefail
mode="${1:-}"
text="$(perl -0pe '
  s/\r\n?/\n/g;
  s/<!--.*?-->//gs;
  s/^[ ]{0,3}(`{3,}|~{3,})[^\n]*(?:\n.*?(?:^[ ]{0,3}\1[ \t]*$|\z)|\z)//gms;
  s/^[ ]{0,3}>[^\n]*$//gm;
  s/(?<!`)(`+)(?!`)[^\n]*?(?<!`)\1(?!`)//g;
')"
ids() {
  printf '%s\n' "$text" | perl -ne 'print "$1\n" if /^'"$1"':[ \t]*([A-Za-z0-9_.:-]+)[ \t]*$/'
}
case "$mode" in
  builder) ids Builder ;;
  reviewer) r="$(ids Reviewer)"; [ "$(printf '%s' "$r" | grep -c .)" -eq 1 ] && printf '%s\n' "$r" || true ;;
  independent)
    [ -n "$(printf '%s' "${2:-}" | grep . || true)" ] || exit 0
    r="$(ids Reviewer)"
    [ "$(printf '%s' "$r" | grep -c .)" -eq 1 ] || exit 1
    ! printf '%s\n' "${2:-}" | grep -qxF -- "$r" ;;
  *) echo "usage: review-identity.sh builder|reviewer|independent <builder ids> < text" >&2; exit 2 ;;
esac
