#!/usr/bin/env bash
# shellcheck disable=SC2015,SC2181,SC2319 # want() takes the status of the test before it, on purpose.
# Tests for scripts/close-linked.sh (#455), with a stub `gh` that keeps issues as files.
# Run: scripts/tests/close-linked.test.sh
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin" "$work/issues"
export STUB="$work/issues" LOG="$work/log"

# The stub knows only the calls close-linked.sh makes. Issue N lives in $STUB/N/state.
cat > "$work/bin/gh" <<'STUBEOF'
#!/usr/bin/env bash
case "$1 $2" in
  "api repos/o/r/issues/"*) cat "$STUB/${2##*/}/state" ;;
  "issue close") [ "$3" = 4 ] && exit 1; echo closed > "$STUB/$3/state"; echo "CLOSE $* " >> "$LOG" ;;
  *) echo "unexpected gh $*" >&2; exit 1 ;;
esac
STUBEOF
chmod +x "$work/bin/gh"

# The shape of #342 and #351: a merged PR, one linked issue that is still open.
mkdir -p "$STUB/1" "$STUB/2" "$STUB/3"
echo open > "$STUB/1/state"; echo closed > "$STUB/2/state"; echo open > "$STUB/3/state"
mkdir -p "$STUB/4" "$STUB/5"; echo open > "$STUB/4/state"; echo open > "$STUB/5/state"

PATH="$work/bin:$PATH" GH_REPO=o/r bash "$here/../close-linked.sh" 450 1 2 3 > "$work/out" 2>&1 \
  || { echo "FAIL close-linked.sh exited non-zero"; cat "$work/out"; exit 1; }

fails=0
want() { if [ "$2" -eq 0 ]; then echo "ok   $1"; else echo "FAIL $1"; fails=$((fails + 1)); fi; }
[ "$(cat "$STUB/1/state")" = closed ]; want "an open linked issue is closed" $?
grep -q "CLOSE issue close 1 --reason completed --comment .*#450" "$LOG"; want "it closes as completed and names the PR" $?
[ "$(cat "$STUB/3/state")" = closed ]; want "every linked issue is closed, not only the first" $?
[ "$(grep -c '^CLOSE' "$LOG")" -eq 2 ]; want "an issue that is already closed is left alone" $?

PATH="$work/bin:$PATH" GH_REPO=o/r bash "$here/../close-linked.sh" 450 > "$work/out" 2>&1; want "a PR that closes nothing is a no-op" $?
PATH="$work/bin:$PATH" GH_REPO=o/r bash "$here/../close-linked.sh" 450 4 5 > "$work/out" 2>&1; rc=$?
[ "$rc" -ne 0 ] && [ "$(cat "$STUB/5/state")" = closed ]; want "a failed close does not stop the later issues, and exits non-zero" $?
PATH="$work/bin:$PATH" GH_REPO=o/r bash "$here/../close-linked.sh" 450 abc > "$work/out" 2>&1; [ $? -ne 0 ]; want "a non-numeric issue is refused" $?

[ "$fails" -eq 0 ] && echo "all passed" || { echo "$fails failed"; cat "$work/out" "$LOG"; exit 1; }
