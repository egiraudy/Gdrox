#!/usr/bin/env bash
# Tests for scripts/labels.sh (#519), with a stub `gh` that records the labels it is asked for.
# Run: scripts/tests/labels.test.sh
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
mkdir "$work/bin"; export LOG="$work/log"; : > "$LOG"
cat > "$work/bin/gh" <<'STUB'
#!/usr/bin/env bash
echo call >> "$LOG.calls"
# gh label create NAME --repo R --color C --description D --force
if [ "$1 $2" = "label create" ]; then printf '%s|%s|%s\n' "$3" "$7" "$9" >> "$LOG"; fi
STUB
chmod +x "$work/bin/gh"
fails=0

# The labels as they were when labels.sh spelled them out itself.
cat > "$work/want" <<'WANT'
type:bug|d73a4a|Gdrox does something wrong
sev:P0|b60205|Data loss, a wrong change on Drive, or sync stops for good
sev:P1|d93f0b|Wrong result the user notices; files at risk but recoverable
sev:P2|fbca04|Degraded behavior, edge case, noise, or caught by a safety net
sev:P3|fef2c0|Hygiene: logs, wording, dead code, small leaks
area:planner|ededed|Sync planner
area:executor|ededed|Executor and launch recovery
area:safety|ededed|Safety Gate and Holding
area:selective|ededed|Selective sync
area:conflicts|ededed|Conflict handling
area:db|ededed|State database
area:drive-api|ededed|Drive client, quota, OAuth
area:agent|ededed|Agent daemon and IPC
area:cli|ededed|Command-line shell
area:mac-app|ededed|SwiftUI app, Supervisor, Finder
area:fs|ededed|macOS file layer and watcher
area:docs|ededed|Docs and specs
area:release|ededed|Build, signing, updater
area:tooling|ededed|CI, mutants, deny, scripts
WANT
PATH="$work/bin:$PATH" "$here/../labels.sh" o/r > "$work/out" 2>&1 || { echo "FAIL labels.sh exited non-zero"; cat "$work/out"; fails=1; }
if diff "$work/want" <(grep -E '^(type:bug|sev:|area:)' "$LOG"); then echo "ok   the labels that come from the config are unchanged"
else echo "FAIL labels that come from the config changed"; fails=$((fails + 1)); fi

# A bad config stops it before any gh call.
rm -f "$LOG.calls"; echo '{}' > "$work/bad.json"
if TICKET_FLOW_CONFIG="$work/bad.json" PATH="$work/bin:$PATH" "$here/../labels.sh" o/r > "$work/out" 2>&1 || [ -e "$LOG.calls" ]; then
  echo "FAIL a bad config must stop labels.sh before it calls gh"; cat "$work/out"; fails=$((fails + 1))
else echo "ok   a bad config changes no label"; fi

[ "$fails" -eq 0 ] && echo "labels.test.sh: all passed"
exit "$((fails > 0))"
