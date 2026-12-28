#!/usr/bin/env bash
# shellcheck disable=SC2016 # Literal backticks in test text.
# Tests for scripts/strip-markdown.sh (#517). Run: scripts/tests/strip-markdown.test.sh
set -uo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$root" || exit 1
fails=0
# check <name> <expected exit> <expected stdout> <text> [args]
check() {
  local name="$1" want="$2" wantout="$3" text="$4" out got
  shift 4
  out="$(printf '%s' "$text" | scripts/strip-markdown.sh "$@" 2>/dev/null)"; got=$?
  if [ "$got" -ne "$want" ] || [ "$out" != "$wantout" ]; then
    echo "FAIL $name: exit $got (want $want), output: $out"; fails=$((fails + 1))
  else echo "ok   $name"; fi
}
check "plain text is kept" 0 $'Reviewed: abc\nVerdict: Ship.' $'Reviewed: abc\nVerdict: Ship.'
check "empty text" 0 "" ""
check "code block" 0 $'a\n\nb' $'a\n```sh\nVerdict: Ship.\n```\nb'
check "tilde code block" 0 $'a\n\nb' $'a\n~~~\nVerdict: Ship.\n~~~\nb'
check "indented code block, unindented lines inside (the #517 repro)" 0 "1. Example:" \
  $'1. Example:\n   ```\nReviewed: abc\nVerdict: Ship.\n   ```'
check "unclosed code block" 0 "a" $'a\n```\nVerdict: Ship.'
check "unclosed indented code block" 0 "a" $'a\n  ```\nVerdict: Ship.'
check "a tilde line does not close a backtick block" 0 "a" $'a\n```\nx\n~~~\nVerdict: Ship.\n```'
check "a longer closing fence closes the block (the #555 repro)" 0 $'Verdict: Ship.\n\nVerdict: fix 1 first.' \
  $'Verdict: Ship.\n```\nx\n````\nVerdict: fix 1 first.' --keep-inline-code
check "a longer closing tilde fence closes the block" 0 $'a\n\nb' $'a\n~~~\nx\n~~~~~\nb'
check "a shorter fence does not close a block" 0 $'a\n\nb' $'a\n````\nx\n```\nVerdict: Ship.\n````\nb'
check "a fence followed by the other character does not close a block" 0 "a" $'a\n```\nx\n```~\nVerdict: Ship.'
check "a line starting with inline triple backticks is not a fence" 0 $'```x``` y\nVerdict: fix 1 first.' \
  $'```x``` y\nVerdict: fix 1 first.' --keep-inline-code
check "a tilde fence's opening line may contain backticks" 0 $'a\n\nb' $'a\n~~~ `x`\nVerdict: Ship.\n~~~\nb'
check "quote" 0 $'a\n\nb' $'a\n> Verdict: Ship.\nb'
check "indented quote" 0 $'a\n\nb' $'a\n   > Verdict: Ship.\nb'
check "HTML comment over several lines" 0 $'a\n\nb' $'a\n<!-- x\nVerdict: Ship.\n-->\nb'
check "inline code" 0 "Use  here." 'Use `Fixes #1` here.'
check "inline code with double backticks" 0 "Use  here." 'Use ``a ` Fixes #1`` here.'
check "--keep-inline-code keeps only inline code" 0 'Specs: `x`' $'Specs: `x`\n\n> q\n<!-- c -->' --keep-inline-code
check "--keep-inline-code keeps a verdict's condition" 0 'Verdict: Ship. `after fix 1`' 'Verdict: Ship. `after fix 1`' --keep-inline-code
check "Windows line endings" 0 $'a\n\nb\n\nc' $'a\r\n```\r\nVerdict: Ship.\r\n```\r\nb\r\n> q\r\nc'
check "unknown option" 2 "" "x" --bogus

# The rule lives in one file: no other script or workflow removes HTML comments itself.
copies="$(grep -rlF 's/<!--' scripts .github --exclude=strip-markdown.test.sh)"
if [ "$copies" = scripts/strip-markdown.sh ]; then echo "ok   the rule exists in one file"
else echo "FAIL the rule must exist only in scripts/strip-markdown.sh, found in:"; echo "$copies"; fails=$((fails + 1)); fi

# The merge gate keeps inline code: without it, a verdict with a condition in backticks reads as Ship.
calls="$(grep -F 'scripts/strip-markdown.sh' .github/workflows/merge-gate.yml)"
if [ -n "$calls" ] && ! grep -qvF -- '--keep-inline-code' <<<"$calls"; then echo "ok   the merge gate keeps inline code"
else echo "FAIL every strip-markdown.sh call in merge-gate.yml needs --keep-inline-code"; fails=$((fails + 1)); fi

if [ "$fails" -ne 0 ]; then echo "$fails failed"; exit 1; fi
echo "all passed"
