#!/usr/bin/env bash
# shellcheck disable=SC2015 # A && B || C: B is an echo that cannot fail here.
# Tests for scripts/unblock.sh (#441), with a stub `gh` that keeps issues as files.
# Run: scripts/tests/unblock.test.sh
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin" "$work/issues"
export STUB="$work/issues" LOG="$work/log"

# The stub knows only the calls unblock.sh makes. Issue N lives in $STUB/N/{author,body,labels,state,
# comments}: labels one per line, comments one JSON array [user, created_at, body] per line.
cat > "$work/bin/gh" <<'STUBEOF'
#!/usr/bin/env bash
args=" $* "
case "$1 $2" in
  "api --paginate")
    if [[ "$args" == *"labels=status:blocked"* ]]; then
      for d in "$STUB"/*/; do n="$(basename "$d")"
        [ "$(cat "$d/state")" = open ] && grep -qxF status:blocked "$d/labels" &&
          jq -cn --argjson n "$n" --arg a "$(cat "$d/author")" --arg b "$(cat "$d/body")" '[$n,$a,$b]'
      done
      true
    else n="$(sed -E 's|.*/issues/([0-9]+)/comments.*|\1|' <<< "$3")"; cat "$STUB/$n/comments"; fi ;;
  "api -X") echo "PATCH $*" >> "$LOG" ;;
  "api repos/o/r/issues/"*)
    n="${2##*/}"; jq -cn --arg s "$(cat "$STUB/$n/state")" '{state:$s, closed_at:(if $s=="closed" then "2026-01-01T00:00:00Z" else null end)}' ;;
  "issue view")
    n="$3"
    if [[ "$args" == *"state,labels"* ]]; then
      { tr a-z A-Z < "$STUB/$n/state"; echo; grep '^status:' "$STUB/$n/labels"; } | paste -sd, -
    else grep -vxF status:blocked "$STUB/$n/labels"; fi ;;
  "issue edit")
    n="$3"; shift 3
    while [ $# -gt 0 ]; do
      case "$1" in
        --remove-label) grep -vxF "$2" "$STUB/$n/labels" > "$STUB/$n/l.tmp"; mv "$STUB/$n/l.tmp" "$STUB/$n/labels" ;;
        --add-label) echo "$2" >> "$STUB/$n/labels" ;;
      esac; shift 2
    done ;;
  "issue comment") echo "COMMENT $3: $5" >> "$LOG" ;;
  "issue close") echo closed > "$STUB/$3/state"; echo "CLOSE $3" >> "$LOG" ;;
  *) echo "unexpected gh $*" >&2; exit 1 ;;
esac
STUBEOF
chmod +x "$work/bin/gh"

READY_BODY=$'## Goal\nx\n## Fix\ny\n## Done when\nz\n'
# issue <n> <author> <state> <labels, comma separated> <body> [comment]
issue() {
  mkdir -p "$STUB/$1"; printf '%s' "$2" > "$STUB/$1/author"; printf '%s' "$3" > "$STUB/$1/state"
  tr , '\n' <<< "$4" > "$STUB/$1/labels"; printf '%s' "$5" > "$STUB/$1/body"; : > "$STUB/$1/comments"
  if [ -n "${6:-}" ]; then jq -cn --arg u "${7:-owner}" --arg b "$6" '[$u,"2026-01-02T00:00:00Z",$b]' > "$STUB/$1/comments"; fi
}
GOOD=type:chore,area:tooling,lane:agent-pr,size:S,status:blocked
issue 1 owner closed "" ""
issue 2 owner closed "" ""
issue 3 owner open "" ""
issue 10 owner open "$GOOD" "${READY_BODY}Blocked by #1"                       # complete: ready
issue 11 owner open "${GOOD/size:S/size:L}" "${READY_BODY}Blocked by #1"        # fails a check: triage
issue 12 owner open "$GOOD" "${READY_BODY}Blocked by #1"$'\nBlocked by #3'      # blocker #3 still open
issue 13 owner open "$GOOD" "$READY_BODY" $'Blocked by #1\nWe could split into two PRs.'  # split, but no blockers named with it: not an umbrella
issue 14 stranger open "$GOOD" "Blocked by #1" "Blocked by #2"                  # not the owner's: triage only
issue 20 owner open "type:feature,status:blocked" "" $'**Split into two sub-issues.**\nBlocked by #1\nBlocked by #2'  # umbrella
issue 21 owner open "$GOOD" "${READY_BODY}Blocked by #20"                       # waits on the umbrella

PATH="$work/bin:$PATH" GH_REPO=o/r OWNER=owner bash ${X:+-x} "$here/../unblock.sh" > "$work/out" 2>&1 || { echo "FAIL unblock.sh exited non-zero"; tail -25 "$work/out"; exit 1; }

fails=0
has() { grep -qxF "$2" "$STUB/$1/labels"; }
want() { # <name> <condition result 0/1>
  if [ "$2" -eq 0 ]; then echo "ok   $1"; else echo "FAIL $1"; fails=$((fails + 1)); fi
}
has 10 status:ready && ! has 10 status:blocked; want "complete ticket goes straight to ready" $?
grep -q "^PATCH .*issues/10 " "$LOG"; want "ready sets the native status" $?
grep -q "^COMMENT 10: Unblocked (#1 closed) and complete" "$LOG"; want "ready says why" $?
has 11 status:triage && ! has 11 status:ready; want "a failing check goes to triage" $?
has 12 status:blocked; want "a ticket with an open blocker stays blocked" $?
{ [ "$(cat "$STUB/13/state")" = open ] && has 13 status:ready; }; want "split into without named sub-issues is no umbrella" $?
has 14 status:triage && ! has 14 status:ready; want "someone else's ticket never goes to ready" $?
{ [ "$(cat "$STUB/20/state")" = closed ] && ! has 20 status:blocked; }; want "an umbrella closes" $?
has 21 status:ready; want "the ticket waiting on the umbrella is freed in the same run" $?

[ "$fails" -eq 0 ] && echo "all passed" || { echo "$fails failed"; cat "$work/out" "$LOG"; exit 1; }
