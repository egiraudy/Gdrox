#!/usr/bin/env bash
# Tests for scripts/config.sh and .ticket-flow.json (#519): what the reader refuses, and that the
# real file is valid and agrees with the scripts and workflows that still hold their own copy.
# Run: scripts/tests/config.test.sh
set -uo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$root" || exit 1
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
fails=0
ok() { echo "ok   $1"; }
fail() { echo "FAIL $1"; fails=$((fails + 1)); }
same() { if [ "$2" = "$3" ]; then ok "$1"; else fail "$1"; diff <(printf '%s\n' "$2") <(printf '%s\n' "$3"); fi; }

# refused <name> <expected message>: config.sh must reject $work/c.json, print nothing on stdout, and say why.
refused() {
  local out rc
  out="$(TICKET_FLOW_CONFIG="$work/c.json" scripts/config.sh '.product.name' 2>"$work/err")"; rc=$?
  if [ "$rc" -eq 1 ] && [ -z "$out" ] && grep -qF -- "$2" "$work/err"; then ok "$1"
  else fail "$1: exit $rc, stdout '$out', stderr:"; cat "$work/err"; fi
}
# bad <name> <expected message> <jq edit>: the real file with one thing broken.
bad() { jq "$3" .ticket-flow.json > "$work/c.json" || { fail "$1: the edit failed"; return; }; refused "$1" "$2"; }

# --- the reader
if scripts/config.sh; then ok "the real file is valid"; else fail "the real file is not valid"; fi
same "a filter prints raw text" "$(scripts/config.sh '.product.name')" Gdrox
same "it works from another folder" "$(cd / && "$root/scripts/config.sh" '.product.name')" Gdrox

rm -f "$work/c.json"; refused "a missing file" "no such file"
: > "$work/c.json"; refused "an empty file" "not one valid JSON value"
echo '{"product": ' > "$work/c.json"; refused "broken JSON" "not one valid JSON value"
cat .ticket-flow.json .ticket-flow.json > "$work/c.json"; refused "two JSON values" "not one valid JSON value"
echo '[]' > "$work/c.json"; refused "not an object" "must hold an object"
sed 's/"tracker_issue": 269,/"tracker_issue": 269, "tracker_issue": 1,/' .ticket-flow.json > "$work/c.json"
refused "a key set twice" "set twice: operations.tracker_issue"
# Different keys inside, so only the section itself repeats.
sed 's/^  "areas": {$/  "areas": {"ghost": {"risky": true}}, "areas": {/' .ticket-flow.json > "$work/c.json"
refused "a section set twice" "set twice: areas"

bad "an unknown section" 'top level: unknown key "extra"' '.extra = {}'
for s in product areas paths checks docs operations; do
  bad "a missing section: $s" "top level: missing key \"$s\"" "del(.$s)"
done
bad "an unknown product key" 'product: unknown key "x"' '.product.x = "y"'
bad "an unknown area key" 'areas.db: unknown key "path"' '.areas.db.path = "y"'
bad "an unknown path group" 'paths.needs_person: unknown key "x"' '.paths.needs_person.x = ["y"]'
bad "a missing path group" 'paths.needs_person: missing key "security"' 'del(.paths.needs_person.security)'
bad "an unknown key in an extra check" 'checks.extra[0]: unknown key "x"' '.checks.extra[0].x = "y"'
bad "an extra check that checks nothing" 'needs a "check" or a "test"' '.checks.extra[0] |= del(.test)'
bad "an unknown docs key" 'docs: unknown key "x"' '.docs.x = "y"'
bad "no project page" 'docs: missing key "project_page"' 'del(.docs.project_page)'
bad "an unknown operations key" 'operations: unknown key "x"' '.operations.x = 1'

bad "an area with no paths key" 'areas.db: missing key "paths"' 'del(.areas.db.paths)'
bad "an area with an empty path list" 'areas.db.paths: must be a list with at least one entry' '.areas.db.paths = []'
bad "no areas" 'at least one area' '.areas = {}'
bad "a bad area name" 'areas.a b: an area name' '.areas["a b"] = .areas.db'
bad "risky as text" 'areas.db.risky: must be true or false' '.areas.db.risky = "true"'

for where in .areas.db.paths .paths.needs_person.governance .paths.may_merge_alone '.checks.extra[0].paths'; do
  bad "an unclosed bracket in $where" 'not a valid regular expression' "$where += [\"docs/(a\"]"
done
bad "a bad test pattern" 'checks.extra[0].test: bad path pattern' '.checks.extra[0].test = "a["'
bad "a pattern with ^" 'leave out ^ and $' '.areas.db.paths = ["^docs/.+"]'
bad "a pattern with $" 'leave out ^ and $' '.areas.db.paths = ["docs/.+$"]'
bad "a pattern with a leading slash" 'without /' '.areas.db.paths = ["/docs/.+"]'
bad "a glob" 'not a glob' '.areas.db.paths = ["docs/**"]'
bad "a pattern for everything" 'matches everything' '.paths.may_merge_alone += [".+"]'
bad "an empty alternative" 'matches everything' '.paths.may_merge_alone += ["docs/a|"]'
bad "an empty pattern" 'must be text' '.areas.db.paths = [""]'
bad "a pattern that is not text" 'must be text' '.areas.db.paths = [1]'

bad "a severity left out" 'product.severities: missing key "P3"' 'del(.product.severities.P3)'
bad "a description too long for a label" 'at most 100 characters' '.product.severities.P0 = "x" * 101'
bad "a description over two lines" 'one line of text' '.areas.db.description = "a\nb"'
bad "an empty required-check list" 'checks.required: must be a list with at least one entry' '.checks.required = []'
bad "a tracker number as text" 'operations.tracker_issue: must be a whole number' '.operations.tracker_issue = "269"'
bad "a zero veto window" 'operations.veto_hours: must be a whole number' '.operations.veto_hours = 0'

# --- the real file against this repository
{ git ls-files; echo .ticket-flow.json; } | sort -u > "$work/files"
while IFS= read -r p; do
  grep -qE "^($p)$" "$work/files" || fail "no file in the repository matches the pattern $p"
done < <(scripts/config.sh '[.areas[].paths[], .paths.needs_person[][], .paths.may_merge_alone[], .checks.extra[] | if type == "object" then .paths[], (.test // empty) else . end] | .[]')
while IFS= read -r f; do
  [ -f "$f" ] || fail "docs names a missing file: $f"
done < <(scripts/config.sh '.docs | .specs[], .changelog, .project_page')
while IFS= read -r rule; do
  grep -qF -- "$rule" AGENTS.md || fail "AGENTS.md does not have the safety rule: $rule"
done < <(scripts/config.sh '.product.safety_rules[]')

# --- the skills, the scheduled-run files and the workflow page work for any project (#521): what is
# specific to this one belongs in .ticket-flow.json or on the project page.
general=(.agents/skills/*/SKILL.md .agents/scheduled/*.md docs/ticket-workflow.md)
# shellcheck disable=SC2016 # the backticks are Markdown's
words="$(scripts/config.sh '[.product.name, (.operations.tracker_issue | "\\b\(.)\\b"), (.checks.required[] | "`\(.)`")] | join("|")')"
if found="$(grep -niE "$words|crates/|macos/|cargo|$(cat scripts/maintainer)/" "${general[@]}")"; then
  fail "project values belong in .ticket-flow.json or on the project page, not here:"; echo "$found"
else ok "the skills, run files and workflow page hold no project value"; fi
if [ -f .claude/scheduled/work.md ]; then ok "the scheduled tasks' path .claude/scheduled/ still works"
else fail ".claude/scheduled does not lead to .agents/scheduled"; fi

# --- the copies that the workflows and check-ready.sh keep until they read this file (#520)
# The gate's settings are `NAME: value` in merge-gate.yml and NAME='value' in merge-eligibility.sh.
gate=(.github/workflows/merge-gate.yml scripts/merge-eligibility.sh)
setting() { sed -nE "s/^ *$1(: |=)[\"']?([^\"']*)[\"']?\$/\\2/p" "${gate[@]}"; }
# Which files the gate's pattern and the config's patterns pick must be the same.
same_files() {
  local theirs ours
  theirs="$(setting "$2")"
  ours="^($(scripts/config.sh "$3 | join(\"|\")"))\$"
  [ -n "$theirs" ] || { fail "$1: $2 not found in the merge gate"; return; }
  same "$1" "$(grep -E "$theirs" "$work/files")" "$(grep -E "$ours" "$work/files")"
}
same_files "hard stops: invariants" HARD_STOP_INVARIANT_PATHS '.paths.needs_person.invariants'
same_files "hard stops: security" HARD_STOP_SECURITY_PATHS '.paths.needs_person.security'
same_files "hard stops: governance" HARD_STOP_GOVERNANCE_PATHS '.paths.needs_person.governance'
same_files "paths that may merge alone" BASE_ALLOWED_PATHS '.paths.may_merge_alone'
same_files "source that needs a simulator test" DATA_SAFETY_SRC_PATHS '[.checks.extra[] | select(.test) | .paths[]]'
if grep -qE "$(setting HARD_STOP_GOVERNANCE_PATHS)" <<< .ticket-flow.json; then ok "a PR that changes the config waits for a person"
else fail "the merge gate does not stop a PR that changes .ticket-flow.json"; fi
same "required checks" "$(setting REQUIRED_CHECKS)" "$(scripts/config.sh '.checks.required | join(" ")')"
same "veto window" "$(setting VETO_WINDOW_SECONDS)" "$(scripts/config.sh '.operations.veto_hours * 3600')"
same "risky areas" "$(sed -nE "s/.*\^area:\(([a-z|-]+)\)\\$.*/\1/p" scripts/check-ready.sh | tr '|' '\n' | sort)" \
  "$(scripts/config.sh '.areas | to_entries[] | select(.value.risky) | .key' | sort)"

[ "$fails" -eq 0 ] && echo "config.test.sh: all passed"
exit "$((fails > 0))"
