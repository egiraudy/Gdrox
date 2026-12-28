#!/usr/bin/env bash
# Checks that automation trusts the login in scripts/maintainer, not the account that holds the repo
# (#531): an organization can hold the repo, but it never writes a comment or opens a PR.
# Run: scripts/tests/maintainer.test.sh
set -uo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$root" || exit 1
fails=0
fail() { echo "FAIL $1"; fails=$((fails + 1)); }

login="$(cat scripts/maintainer)"
[[ "$login" =~ ^[A-Za-z0-9][A-Za-z0-9-]*$ ]] || fail "scripts/maintainer must hold exactly one GitHub login, got: $login"

# .claude/worktrees holds other checkouts on a developer's machine: only this one is checked (#547).
if found="$(grep -rnE 'repository_owner|repository\.owner|owner\.login|--json owner' \
    .github .agents .claude scripts --exclude=maintainer.test.sh --exclude-dir=worktrees)"; then
  fail "these read the repo's owner instead of scripts/maintainer:"; echo "$found"
fi

# An `if:` can't read a file, so these two workflows name the login: it must be the same one.
for f in merge-gate tickets; do
  names="$(grep -oE "user\.login == '[^']*'" ".github/workflows/$f.yml" | sort -u)"
  [ "$names" = "user.login == '$login'" ] || fail "$f.yml names another login than scripts/maintainer ($login): $names"
done

# Every step that compares with $OWNER must set it from the file: shell variables don't carry over
# from one step to the next, so each step is checked on its own.
for f in .github/workflows/*.yml; do
  bad="$(awk '
    function check() { if (uses && !sets) print step; uses = sets = 0 }
    /^      - / { check(); step = $0; sub(/^ *- (name: )?/, "", step) }
    /"\$OWNER"|scripts\/(unblock|check-ready)\.sh$/ { uses = 1 }
    /^[[:space:]]*OWNER="\$\(cat scripts\/maintainer\)"/ { sets = 1 }  # a commented-out line sets nothing
    END { check() }
  ' "$f")"
  [ -z "$bad" ] || fail "$f uses OWNER without reading scripts/maintainer in the step: $bad"
done

[ "$fails" -eq 0 ] && echo "maintainer.test.sh: all passed"
exit "$((fails > 0))"
