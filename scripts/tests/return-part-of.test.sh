#!/usr/bin/env bash
# shellcheck disable=SC2015,SC2181,SC2319 # want() takes the status of the test before it, on purpose.
# Tests for scripts/return-part-of.sh (#490), with a stub `gh` that serves JSON files and logs writes.
# Run: scripts/tests/return-part-of.test.sh
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin" "$work/issues" "$work/prs"
export STUB="$work" LOG="$work/log"

# The stub knows only the calls return-part-of.sh makes. PR N is $STUB/prs/N.json, the open PRs are
# $STUB/open.json, issue N is $STUB/issues/N.json; --jq filters run through the real jq.
cat > "$work/bin/gh" <<'STUBEOF'
#!/usr/bin/env bash
jqf() { local f="" a; for a in "$@"; do [ "$f" = next ] && { f="$a"; break; }; [ "$a" = --jq ] && f=next; done; echo "$f"; }
case "$1 $2 $3" in
  "api repos/o/r/pulls/"*) jq -r "$(jqf "$@")" "$STUB/prs/${2##*/}.json" ;;
  "api --paginate repos/o/r/pulls?state=open&per_page=100") jq -r "$(jqf "$@")" "$STUB/open.json" ;;
  "issue view "*) [ -f "$STUB/issues/$3.json" ] && cat "$STUB/issues/$3.json" || exit 1 ;;
  "issue edit "*|"issue comment "*|"api -X PATCH") echo "$*" >> "$LOG" ;;
  *) echo "unexpected gh $*" >&2; exit 1 ;;
esac
STUBEOF
chmod +x "$work/bin/gh"

issue() { printf '{"state":"%s","labels":[{"name":"type:test"},{"name":"%s"}],"assignees":[{"login":"me"}]}' "$2" "$3" > "$work/issues/$1.json"; }
pr() { jq -n --argjson m "$2" --arg b "$3" '{merged:$m, body:$b}' > "$work/prs/$1.json"; }
run() { : > "$LOG"; PATH="$work/bin:$PATH" GH_REPO=o/r bash "$here/../return-part-of.sh" "$@" > "$work/out" 2>&1; }
echo '[]' > "$work/open.json"

fails=0
want() { if [ "$2" -eq 0 ]; then echo "ok   $1"; else echo "FAIL $1"; fails=$((fails + 1)); fi; }
wrote() { grep -q "$1" "$LOG"; }

issue 10 OPEN status:in-review
pr 100 true $'Part of #10\n\nSpecs: n/a'
run 100
wrote "issue edit 10 --remove-label status:in-review --add-label status:ready --remove-assignee me"; want "a merged Part of PR returns an in-review ticket to ready and unassigns it" $?
wrote "issue comment 10 .*#100"; want "it comments once and names the PR" $?
wrote "api -X PATCH repos/o/r/issues/10 -f status=Todo"; want "it sets the native status to Todo" $?

issue 11 OPEN status:in-progress
pr 101 true 'part of #11'
run 101; wrote "issue edit 11 --remove-label status:in-progress --add-label status:ready"; want "an in-progress ticket also returns to ready" $?

issue 12 OPEN status:in-review
pr 102 true $'Fixes #12\nPart of #12'
run 102; rc=$?; [ "$rc" -eq 0 ] && [ ! -s "$LOG" ]; want "a ticket the PR also Fixes is left to GitHub" $?

pr 103 false 'Part of #10'
run 103; rc=$?; [ "$rc" -eq 0 ] && [ ! -s "$LOG" ]; want "an unmerged PR changes nothing" $?

issue 13 CLOSED status:in-review
pr 104 true 'Part of #13'
run 104; rc=$?; [ "$rc" -eq 0 ] && [ ! -s "$LOG" ]; want "a closed ticket is left alone" $?

issue 14 OPEN status:ready
pr 105 true 'Part of #14'
run 105; rc=$?; [ "$rc" -eq 0 ] && [ ! -s "$LOG" ]; want "a ticket that is already ready is left alone" $?

issue 15 OPEN status:in-review
pr 106 true 'Part of #15'
echo '[{"number":107,"body":"Part of #15","head":{"repo":{"full_name":"o/r"}}},{"number":106,"body":"Part of #15","head":{"repo":{"full_name":"o/r"}}}]' > "$work/open.json"
run 106; rc=$?; [ "$rc" -eq 0 ] && [ ! -s "$LOG" ]; want "another open PR naming the ticket keeps it in review" $?
echo '[{"number":108,"body":"Part of #99","head":{"repo":{"full_name":"o/r"}}}]' > "$work/open.json"
run 106; rc=$?; [ "$rc" -eq 0 ] && wrote "issue edit 15"; want "an open PR for another ticket does not" $?
echo '[{"number":111,"body":"Part of #15","head":{"repo":{"full_name":"stranger/r"}}}]' > "$work/open.json"
run 106; rc=$?; [ "$rc" -eq 0 ] && wrote "issue edit 15"; want "an open fork PR naming the ticket does not keep it" $?
echo '[]' > "$work/open.json"

pr 109 true $'Mentions `Part of #10` in code and\n\n```\nPart of #11\n```\n> Part of #12'
run 109; rc=$?; [ "$rc" -eq 0 ] && [ ! -s "$LOG" ]; want "a Part of inside code, a fence or a quote does not count" $?

pr 110 true $'Part of #10 and Part of #11'
issue 10 OPEN status:in-review; issue 11 OPEN status:in-review
run 110; [ "$(grep -c '^issue edit' "$LOG")" -eq 2 ]; want "every named ticket is returned, not only the first" $?

run abc; [ $? -ne 0 ]; want "a non-numeric PR is refused" $?

[ "$fails" -eq 0 ] && echo "all passed" || { echo "$fails failed"; cat "$work/out" "$LOG"; exit 1; }
