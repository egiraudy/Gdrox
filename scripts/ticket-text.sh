#!/usr/bin/env bash
# Reads one issue body or comment on stdin and answers a question about it, ignoring HTML comments,
# fenced code, quoted lines and inline code (so an example never counts). Used by tickets.yml (#441).
#   blockers  print the issue number of every "Blocked by #N" (one per line)
#   umbrella  exit 0 if a line starts with "Split into" (markdown emphasis or a heading mark allowed)
#             AND the text names at least one blocker, else 1
# The same strip rules live in scripts/check-ready.sh and scripts/check-pr.sh: change them together.
set -euo pipefail
mode="${1:-}"
text="$(perl -0pe '
  s/\r\n?/\n/g;
  s/<!--.*?-->//gs;
  s/^[ ]{0,3}(`{3,}|~{3,})[^\n]*(?:\n.*?(?:^[ ]{0,3}\1[ \t]*$|\z)|\z)//gms;
  s/^[ ]{0,3}>[^\n]*$//gm;
  s/(?<!`)(`+)(?!`)[^\n]*?(?<!`)\1(?!`)//g;
')"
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
    printf '%s' "$text" | grep -qiE '^[[:space:]*_#-]*split[[:space:]]+into([^[:alnum:]_]|$)' &&
      [ -n "$(blockers)" ] ;;
  *) echo "usage: ticket-text.sh blockers|umbrella < text" >&2; exit 2 ;;
esac
