#!/usr/bin/env bash
# shellcheck disable=SC2015,SC2181,SC2319 # want() takes the status of the test before it, on purpose.
# Tests for scripts/claim.sh (#496), with a stub `gh` that keeps one issue and its timeline in files.
# Run: scripts/tests/claim.test.sh
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
owner="$(cat "$here/../maintainer")"
work="$(mktemp -d)"; trap 'rm -rf "${work:?}"' EXIT
mkdir -p "$work/bin"
export STUB="$work" OWNER="$owner" GH_REPO=o/r CLAIM_WAIT=0

# The stub knows only the calls claim.sh makes; --jq filters run through the real jq. State:
# issue.json, timeline.json (oldest first) and next (the next comment id), changed under a lock.
# With $STUB/barrier, the first read of the issue waits until that many workers have made it, and
# every read returns the issue as it was at the start: each worker sees status:ready throughout, so
# only the order of the claims can stop the second one.
cat > "$work/bin/gh" <<'STUBEOF'
#!/usr/bin/env bash
set -euo pipefail
all="$*" f="" body="" prev=""
for a in "$@"; do
  [ "$prev" = --jq ] && f="$a"
  case "$a" in body=*) body="${a#body=}" ;; esac
  prev="$a"
done
# noclobber creates the file atomically in bash itself; mkdir let two workers in on the CI runner.
lock() { until (set -C; : > "$STUB/lock") 2>/dev/null; do sleep 0.01; done; }
unlock() { rm "${STUB:?}/lock"; }
change() { jq "${@:2}" "$STUB/$1" > "$STUB/tmp"; mv "$STUB/tmp" "$STUB/$1"; }
case "$all" in
  "api repos/o/r/issues/7 --jq "*)
    if [ -f "$STUB/barrier" ] && [ ! -f "$STUB/seen.$SESSION" ]; then
      : > "$STUB/seen.$SESSION"
      for _ in $(seq 500); do
        [ "$(find "$STUB" -name 'seen.*' | wc -l)" -lt "$(cat "$STUB/barrier")" ] || break; sleep 0.01
      done
    fi
    src=issue.json; [ ! -f "$STUB/barrier" ] || src=start.json
    lock; r="$(cat "$STUB/$src")"; unlock; jq -r "$f" <<< "$r" ;;
  "api repos/o/r/issues/7/comments --jq .id -f body="*)
    lock; id="$(cat "$STUB/next")"; echo $((id + 1)) > "$STUB/next"
    [ -f "$STUB/lag" ] || change timeline.json --arg b "$body" --argjson id "$id" --arg o "$OWNER" \
      '. + [{event: "commented", id: $id, user: {login: $o}, body: $b}]'
    [ ! -f "$STUB/park" ] || change issue.json '.labels = [{name: "status:backlog"}]'
    unlock; echo "$id" ;;
  "api --paginate repos/o/r/issues/7/timeline?per_page=100 --jq "*)
    lock; r="$(cat "$STUB/timeline.json")"; unlock; jq -r "$f" <<< "$r" ;;
  "api -X DELETE repos/o/r/issues/comments/"*)
    id="${4##*/}"; lock; change timeline.json --argjson id "$id" 'map(select(.id != $id))'; unlock ;;
  "api repos/o/r/issues/7/labels -f labels[]=status:in-progress --silent")
    [ ! -f "$STUB/nolabel" ] || exit 1
    lock; change issue.json '.labels += [{name: "status:in-progress"}]'; unlock ;;
  "api -X DELETE repos/o/r/issues/7/labels/status:ready --silent")
    lock; change issue.json '.labels |= map(select(.name != "status:ready"))'; unlock ;;
  "api repos/o/r/issues/7/assignees -f assignees[]=$OWNER --silent")
    lock; change issue.json --arg o "$OWNER" '.assignees = [{login: $o}]'; unlock ;;
  *) echo "unexpected gh $all" >&2; exit 1 ;;
esac
STUBEOF
chmod +x "$work/bin/gh"

fails=0
want() { if [ "$2" -eq 0 ]; then echo "ok   $1"; else echo "FAIL $1"; fails=$((fails + 1)); fi; }
ready='{"event":"labeled","label":{"name":"status:ready"}}'
comment() { jq -nc --argjson id "$1" --arg l "$2" --arg b "$3" '{event: "commented", id: $id, user: {login: $l}, body: $b}'; }
# reset <timeline event>...: a ready, unassigned issue by the owner with that history, in a fresh folder.
round=0
reset() {
  round=$((round + 1)); STUB="$work/$round"; mkdir "$STUB"
  jq -n --arg o "$owner" '{state: "open", user: {login: $o}, labels: [{name: "status:ready"}, {name: "type:bug"}], assignees: []}' > "$STUB/issue.json"
  printf '%s\n' "$@" | jq -s . > "$STUB/timeline.json"
  echo 100 > "$STUB/next"
}
set_issue() { jq "$1" "$STUB/issue.json" > "$STUB/i" && mv "$STUB/i" "$STUB/issue.json"; }
run() { SESSION="$1" PATH="$work/bin:$PATH" bash "$here/../claim.sh" 7 fix/7-x "$1" "Some Tool" > "$STUB/out.$1" 2>&1; }
is() { jq -e "$1" "$STUB/issue.json" >/dev/null; }
claims() { jq '[.[] | select(.event == "commented" and .id >= 100)] | length' "$STUB/timeline.json"; }

# Two workers at once.
for i in 1 2 3; do
  reset "$ready"; echo 2 > "$STUB/barrier"; cp "$STUB/issue.json" "$STUB/start.json"
  for w in a b; do ( run "$w"; echo $? > "$STUB/rc.$w" ) & done
  wait
  [ "$(sort "$STUB"/rc.* | tr '\n' ' ')" = "0 1 " ]; want "two simultaneous claims: one wins, one backs off (try $i)" $?
  winner="$(grep -lx 0 "$STUB"/rc.* | sed 's/.*\.//')"
  [ "$(claims)" -eq 1 ] && grep -qx "Session: $winner" <<< "$(jq -r '.[-1].body' "$STUB/timeline.json")"
  want "only the winner's claim stays in the thread (try $i)" $?
done
is '[.labels[].name] == ["type:bug", "status:in-progress"] and (.assignees | length) == 1'
want "the winner swaps the label and assigns the ticket" $?

# Which claims count.
old="$(comment 5 "$owner" 'Claimed: working on it in branch fix/7-old.')"
reset "$ready" "$old" "$ready"
run s; want "a claim from before the ticket last became ready does not count" $?
reset "$ready" "$old"
run s; rc=$?; [ "$rc" -eq 1 ] && [ "$(claims)" -eq 0 ] && is '.assignees == []'
want "an earlier claim made by hand, without a session id, still wins" $?
reset "$ready" "$(comment 5 stranger 'Claimed: mine.')"
run s; want "a stranger's claim does not count" $?
reset "$ready" "$(comment 5 "$owner" 'Not a claim. Claimed: is only quoted here.')"
run s; want "an owner comment that only mentions a claim does not count" $?

# Tickets nobody may claim: no comment is even posted.
refused() { run s; local rc=$?; [ "$rc" -eq 1 ] && [ "$(cat "$STUB/next")" -eq 100 ]; }
reset "$ready"; set_issue '.labels = [{name: "status:in-progress"}]'; refused; want "a ticket in progress is refused" $?
reset "$ready"; set_issue '.labels += [{name: "status:blocked"}]'; refused; want "a ticket with a second status is refused" $?
reset "$ready"; set_issue '.assignees = [{login: "x"}]'; refused; want "an assigned ticket is refused" $?
reset "$ready"; set_issue '.state = "closed"'; refused; want "a closed ticket is refused" $?
reset "$ready"; set_issue '.user.login = "stranger"'; refused; want "a stranger's ticket is refused" $?

# Failures never count as a win.
reset "$ready"; : > "$STUB/lag"
run s; rc=$?; [ "$rc" -eq 2 ] && is '.assignees == []'; want "a claim that never shows up in the timeline fails" $?
reset "$ready"; : > "$STUB/park"
run s; rc=$?; [ "$rc" -eq 1 ] && [ "$(claims)" -eq 0 ]; want "a ticket parked during the claim is let go" $?
reset "$ready"; : > "$STUB/nolabel"
run s; rc=$?; [ "$rc" -eq 2 ] && [ "$(claims)" -eq 1 ]; want "a failed label change is reported and keeps the claim" $?
reset "$ready"; run "two words"; [ $? -eq 2 ]; want "a bad session id is refused" $?

[ "$fails" -eq 0 ] && echo "all passed" || { echo "$fails failed"; tail -n +1 "$work"/*/out.*; exit 1; }
