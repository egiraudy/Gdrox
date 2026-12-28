#!/usr/bin/env bash
# Reads one issue body or comment on stdin and answers a question about it, ignoring HTML comments,
# fenced code, quoted lines and inline code (scripts/strip-markdown.sh), so an example never counts.
# Used by tickets.yml (#441).
#   blockers  print the issue number of every "Blocked by #N" (one per line)
#   umbrella  exit 0 if a line starts with "Split into" (markdown emphasis or a heading mark allowed)
#             AND the text names at least one blocker, else 1
set -euo pipefail
mode="${1:-}"
text="$("$(dirname "$0")/strip-markdown.sh")"
blockers() {
  printf '%s' "$text" | perl -0ne '
    while (/(?:^|[^A-Za-z0-9_])blocked[ \t]+by[ \t]+(#[0-9]+(?:[ \t]*(?:,[ \t]*(?:(?:and|&)[ \t]+)?(?:by[ \t]+)?|(?:and|&)[ \t]+(?:by[ \t]+)?|\/[ \t]*)#[0-9]+)*)/gi) {
      my $span = $1;
      while ($span =~ /#([0-9]+)/g) { print "$1\n"; }
    }'
}
case "$mode" in
  blockers) blockers ;;
  umbrella)
    grep -qiE '^[[:space:]*_#-]*split[[:space:]]+into([^[:alnum:]_]|$)' <<<"$text" &&
      [ -n "$(blockers)" ] ;;
  *) echo "usage: ticket-text.sh blockers|umbrella < text" >&2; exit 2 ;;
esac
