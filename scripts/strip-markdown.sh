#!/usr/bin/env bash
# Reads issue, PR or comment text on stdin and writes it without the parts that are only examples or
# hidden: HTML comments, fenced code blocks (``` or ~~~, indented up to three spaces, closed or not),
# quoted lines and inline code. Windows line endings become \n. The text is untrusted: it only ever
# reaches perl on stdin.
# As on GitHub, a block closes at a fence of the same character at least as long as the opening one,
# and a backtick fence's opening line has no other backtick (else it is inline code) (#555).
# This is the only copy of the rule (#517): every script and workflow that reads ticket text calls it.
#   --keep-inline-code   leave inline code in place
# Tests: scripts/tests/strip-markdown.test.sh.
set -euo pipefail
# shellcheck disable=SC2016 # A perl regex, not a shell expansion.
inline='s/(?<!`)(`+)(?!`)[^\n]*?(?<!`)\1(?!`)//g;'
case "${1:-}" in
  "") ;;
  --keep-inline-code) inline="" ;;
  *) echo "usage: strip-markdown.sh [--keep-inline-code] < text" >&2; exit 2 ;;
esac
perl -0pe '
  s/\r\n?/\n/g;
  s/<!--.*?-->//gs;
  s/^[ ]{0,3}(([`~])\2{2,})(?!(?<=`)[^\n]*`)[^\n]*(?:\n.*?(?:^[ ]{0,3}\1\2*[ \t]*$|\z)|\z)//gms;
  s/^[ ]{0,3}>[^\n]*$//gm;
'"$inline"
