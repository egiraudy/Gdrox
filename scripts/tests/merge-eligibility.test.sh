#!/usr/bin/env bash
# shellcheck disable=SC2015,SC2016 # $x in the jq filters is jq's; in A && B || C the B is an echo that cannot fail.
# Tests for scripts/merge-eligibility.sh (#518). Run: scripts/tests/merge-eligibility.test.sh
set -uo pipefail
script="$(cd "$(dirname "$0")" && pwd)/../merge-eligibility.sh"
fails=0

# A docs PR that closes one lane:auto issue, with every check green: answers `auto`.
BASE="$(jq -n '{
  repo: "org/repo", owner: "boss",
  pr: {user: {login: "boss"}, head: {repo: {full_name: "org/repo"}}, draft: false, labels: [],
       body: "Fixes #7\n\nBuilder: builder-1", changed_files: 1, commits: 1, mergeable: true, mergeable_state: "clean"},
  files: [{filename: "docs/user-guide.md", status: "modified", additions: 1}],
  closing: {totalCount: 1, nodes: [{number: 7, repository: {nameWithOwner: "org/repo"}}]},
  issues: [{number: 7, state: "open", user: {login: "boss"}, labels: [{name: "lane:auto"}, {name: "type:docs"}]}],
  messages: ["docs: explain it (#7)"],
  check_runs: (["check-portable", "check-macos", "check-macos-intel", "dependencies", "pr-gates"]
    | to_entries | map({id: (.key + 1), name: .value, conclusion: "success"}))}')"

# Shorthands for the filters below.
DEFS='
  def files($names): .files = ($names | map({filename: ., status: "modified", additions: 1}))
    | .pr.changed_files = ($names | length);
  def labels($i; $names): .issues[$i].labels = ($names | map({name: .}));
  def second_issue($names): .closing.totalCount = 2
    | .closing.nodes += [{number: 8, repository: {nameWithOwner: "org/repo"}}]
    | .issues += [.issues[0] | .number = 8] | labels(1; $names);
  def check($name; $conclusion): .check_runs += [{id: 100, name: $name, conclusion: $conclusion}];
  def without_check($name): .check_runs |= map(select(.name != $name));
  def fix: labels(0; ["lane:auto", "type:bug", "sev:P2", "size:S"]);
  def planner_fix: fix | files(["crates/gdrox-core/src/planner.rs", "crates/gdrox-sim/tests/x.rs"]) | check("mutants"; "success");
  def agent_pr: labels(0; ["lane:agent-pr", "type:bug", "sev:P2", "size:M"]) | files(["crates/gdrox-cli/src/main.rs"]);
'

# raw <name> <expected answer> <part of the expected reason> <stdin>
raw() {
  local out got reason rc
  out="$(printf '%s' "$4" | "$script")"; rc=$?
  got="${out%%$'\n'*}"; reason="${out#*$'\n'}"
  if [ "$rc" -ne 0 ] || [ "$got" != "$2" ] || [[ "$reason" != *"$3"* ]] || [ "$(wc -l <<<"$out")" -ne 2 ]; then
    echo "FAIL $1: exit $rc, wanted $2 (...$3...), got: $out"; fails=$((fails + 1))
  else echo "ok   $1"; fi
}
# check <name> <expected answer> <part of the expected reason> <jq filter that changes BASE>
check() {
  local json
  json="$(printf '%s' "$BASE" | jq "$DEFS $4")" || { echo "FAIL $1: bad test filter"; fails=$((fails + 1)); return; }
  raw "$1" "$2" "$3" "$json"
}

# Allowed paths and lanes.
check "allowed-path PR" auto "" .
check "every allowed path" auto "" 'files(["CHANGELOG.md", "changelog.d/1-x.md", "docs/origin.md", "docs/images/a.png", "specs/Gdrox architecture.md",
  "crates/gdrox-core/tests/a.rs", "macos/Tests/A/B.swift", "macos/Sources/GdroxApp/Views/A.swift"])'
check "lane:auto outside the allowed paths" person "outside the lane:auto paths: crates/gdrox-cli/src/main.rs" 'files(["CHANGELOG.md", "crates/gdrox-cli/src/main.rs"])'
check "renamed out of a path that isn't allowed" person "outside the lane:auto paths: README.md" '.files[0].previous_filename = "README.md"'
check "no lane" person "require manual approval" 'labels(0; ["type:docs"])'
check "agent-pr P2" veto "" agent_pr
check "agent-pr P3" veto "" 'agent_pr | labels(0; ["lane:agent-pr", "sev:P3"])'
check "agent-pr without a severity" person "require manual approval" 'agent_pr | labels(0; ["lane:agent-pr", "type:chore"])'

# Hard-stop files: every entry of each group, whatever the lane.
for f in \
  crates/gdrox-core/src/{safety,holding,db}.rs crates/gdrox-core/src/{safety,holding,db}/x.rs \
  crates/gdrox-platform-macos/src/local_fs.rs crates/gdrox-drive/src/client.rs crates/gdrox-drive/src/client/x.rs \
  crates/gdrox-core/src/updater.rs crates/gdrox-drive/src/{oauth,tls}.rs crates/gdrox-platform-macos/src/{host,bridge}.rs \
  crates/gdrox-platform-macos/objc/x.m crates/gdrox-ipc/src/lib.rs \
  macos/Sources/{GdroxIPC,GdroxSupervisor,GdroxFinderSync}/x.swift macos/Packaging/Info.plist \
  .ticket-flow.json .github/workflows/ci.yml scripts/merge-eligibility.sh .agents/x .claude/x .cargo/mutants.toml AGENTS.md CLAUDE.md \
  Cargo.toml crates/gdrox-core/Cargo.toml Cargo.lock deny.toml rust-toolchain.toml rustfmt.toml crates/gdrox-cli/build.rs \
  macos/Package.swift macos/Package.resolved LICENSE NOTICE TRADEMARKS.md \
  docs/{ticket-workflow,development,build-from-source,oauth-setup,privacy-policy,terms-of-service}.md \
  rust-toolchain macos/Package@swift-6.swift macos/Package@swift-6.0.swift macos/.swiftpm macos/.swiftpm/configuration/mirrors.json \
  specs/AGENTS.md crates/gdrox-core/CLAUDE.md macos/Tests/.claude crates/gdrox-core/tests/.claude/skills/a/SKILL.md \
  .mcp.json macos/.mcp.json docs/CNAME .rustfmt.toml crates/gdrox-core/rustfmt.toml crates/gdrox-core/.rustfmt.toml; do
  check "hard stop, lane:auto: $f" person "hard-stop file(s); a person must merge: $f" "fix | files([\"$f\", \"crates/gdrox-sim/tests/x.rs\"]) | check(\"mutants\"; \"success\")"
  check "hard stop, veto lane: $f" person "hard-stop" "agent_pr | files([\"docs/user-guide.md\", \"$f\"])"
done
check "renamed hard-stop file" person "hard-stop file(s); a person must merge: scripts/a.sh" '.files[0].previous_filename = "scripts/a.sh"'
check "renamed hard-stop file, veto lane" person "hard-stop" 'agent_pr | .files[0].previous_filename = "crates/gdrox-core/src/db.rs"'
check "a name that only starts like a hard-stop file" veto "" 'agent_pr | files(["crates/gdrox-core/src/dbx.rs"]) | check("mutants"; "success")'
for f in docs/rust-toolchain.md docs/rustfmt.toml.md docs/myrustfmt.toml docs/AGENTS-notes.md docs/MYCLAUDE.md docs/claude/a.md docs/CNAME.md macos/Sources/GdroxApp/Package.swift macos/Tests/A/B.swift; do
  check "not a hard-stop file: $f" veto "" "agent_pr | files([\"$f\"])"
done

# Data-safety source.
check "risky fix with a simulator test" auto "" planner_fix
check "risky fix without a simulator test" person "without adding or updating a test in: crates/gdrox-sim/tests/" 'planner_fix | files(["crates/gdrox-core/src/planner.rs"])'
check "risky fix that removes a simulator test" person "adding or updating a test" 'planner_fix | .files[1].status = "removed"'
check "risky fix that only deletes test lines" person "adding or updating a test" 'planner_fix | .files[1].additions = 0'
check "risky fix, size:M" person "manual approval" 'planner_fix | labels(0; ["lane:auto", "sev:P2", "size:M"])'
check "risky fix, no size" person "manual approval" 'planner_fix | labels(0; ["lane:auto", "sev:P2"])'
check "risky fix, P0" person "manual approval" 'planner_fix | labels(0; ["lane:auto", "sev:P0", "size:S"])'
check "risky fix, P1" person "manual approval" 'planner_fix | labels(0; ["lane:auto", "sev:P1", "size:S"])'
check "risky approved feature" person "manual approval" 'planner_fix | labels(0; ["lane:auto", "type:feature", "approved", "size:S"])'
check "missing mutants check" person "mutants is not green" 'planner_fix | without_check("mutants")'
check "failed mutants check" person "mutants is not green" 'planner_fix | without_check("mutants") | check("mutants"; "failure")'
check "running mutants check" person "mutants is not green" 'planner_fix | without_check("mutants") | check("mutants"; null)'
check "missing mutants check, veto lane" person "mutants is not green" 'agent_pr | files(["crates/gdrox-core/src/planner.rs"])'
check "gdrox-drive source needs no mutants check" auto "" 'fix | files(["crates/gdrox-drive/src/quota.rs", "crates/gdrox-sim/tests/x.rs"])'

# Labels that stop it.
check "hold on the PR" person "hold label" '.pr.labels = [{name: "hold"}]'
check "hold on the issue" person "#7 is not an open owner issue" '.issues[0].labels += [{name: "hold"}]'
check "hold on the issue, veto lane" person "#7 is not" 'agent_pr | .issues[0].labels += [{name: "hold"}]'
check "lane:human" person "#7 is not" 'labels(0; ["lane:human"])'
check "lane:human beside lane:auto" person "#7 is not" '.issues[0].labels += [{name: "lane:human"}]'
check "agent-pr P0" person "manual approval" 'agent_pr | labels(0; ["lane:agent-pr", "sev:P0"])'
check "agent-pr P1" person "manual approval" 'agent_pr | labels(0; ["lane:agent-pr", "sev:P1"])'
check "agent-pr P1 beside P2" person "manual approval" 'agent_pr | labels(0; ["lane:agent-pr", "sev:P1", "sev:P2"])'
check "unapproved feature" person "manual approval" 'labels(0; ["lane:auto", "type:feature"])'
check "approved feature" auto "" 'labels(0; ["lane:auto", "type:feature", "approved"])'
check "approved feature, veto lane" person "manual approval" 'agent_pr | labels(0; ["lane:agent-pr", "sev:P2", "type:feature", "approved"])'

# Several issues, and which issues count.
check "two lane:auto issues" auto "" 'second_issue(["lane:auto"])'
check "two veto issues" veto "" 'agent_pr | second_issue(["lane:agent-pr", "sev:P3"])'
check "lane:auto and lane:agent-pr" person "manual approval" 'second_issue(["lane:agent-pr", "sev:P2"])'
check "lane:auto and lane:human" person "#8 is not" 'second_issue(["lane:human"])'
check "closes nothing" person "closes 0 issues" '.closing = {totalCount: 0, nodes: []} | .issues = []'
check "closes over 50 issues" person "closes 51 issues" '.closing.totalCount = 51'
check "closes an issue in another repository" person "another repository" '.closing.nodes[0].repository.nameWithOwner = "org/other"'
check "closed issue" person "#7 is not" '.issues[0].state = "closed"'
check "someone else's issue" person "#7 is not" '.issues[0].user.login = "stranger"'
check "the issue is a PR" person "#7 is not" '.issues[0].pull_request = {}'

# The PR itself.
check "fork" person "a fork" '.pr.head.repo.full_name = "stranger/repo"'
check "deleted fork" person "a fork" '.pr.head.repo = null'
check "another author" person "a fork, another author" '.pr.user.login = "stranger"'
check "draft" person "draft" '.pr.draft = true'
check "conflict" person "conflicts with main" '.pr.mergeable_state = "dirty"'
check "not mergeable" person "conflicts with main" '.pr.mergeable = false'
check "mergeable not computed yet" auto "" '.pr.mergeable = null | .pr.mergeable_state = "unknown"'
check "files list cut short" person "doesn't cover all 2 changed files" '.pr.changed_files = 2'
check "no changed files" person "no changed files" '.files = [] | .pr.changed_files = 0'
check "over 250 commits" person "over 250 commits" '.pr.commits = 251'
for m in "Fixes #9" "x\n\ncloses: #9" "resolved org/other#9" "fix https://github.com/org/repo/issues/9"; do
  check "commit message closes an issue: $m" person "a commit message closes an issue" ".messages = [\"$m\"]"
done
check "commit message that only names an issue" auto "" '.messages = ["fix: prefix #9 (#7)"]'

# Without a builder's session id the gate can't tell a self-review, so a person merges (#571).
NO_BUILDER="no valid Builder: line"
# no_builder <name> <jq expression for the PR body>: person in both lanes
no_builder() {
  check "$1, lane:auto" person "$NO_BUILDER" ".pr.body = $2"
  check "$1, veto lane" person "$NO_BUILDER" "agent_pr | .pr.body = $2"
}
no_builder "no Builder line" '"Fixes #7"'
no_builder "null body" null
no_builder "empty body" '""'
no_builder "Builder line without an id" '"Builder:"'
no_builder "Builder line with two words" '"Builder: my session"'
no_builder "Builder line still the template's comment" '"Builder: <!-- your session id -->"'
no_builder "Builder line in a comment" '"<!--\nBuilder: builder-1\n-->"'
no_builder "Builder line in a code block" '"```\nBuilder: builder-1\n```"'
no_builder "Builder line quoted" '"> Builder: builder-1"'
check "Builder line with Windows line ends" auto "" '.pr.body = "Fixes #7\r\n\r\nBuilder: builder-1\r\n"'
check "two Builder lines" veto "" 'agent_pr | .pr.body = "Builder: builder-1\nBuilder: builder-2"'

# Required checks.
for c in check-portable check-macos check-macos-intel dependencies pr-gates; do
  check "missing $c" person "$c is not green" "without_check(\"$c\")"
  check "failed $c" person "$c is not green" "without_check(\"$c\") | check(\"$c\"; \"failure\")"
done
check "skipped check" person "pr-gates is not green" 'without_check("pr-gates") | check("pr-gates"; "skipped")'
check "a newer failed run wins" person "pr-gates is not green" 'check("pr-gates"; "failure")'
check "a newer green run wins" auto "" '(.check_runs[] | select(.name == "pr-gates") | .conclusion) = "failure" | check("pr-gates"; "success")'

# Missing or malformed input.
BAD="missing or malformed input"
raw "empty input" person "$BAD" ""
raw "not JSON" person "$BAD" "auto"
raw "cut-off JSON" person "$BAD" "${BASE%?????}"
raw "two objects" person "$BAD" "$BASE$BASE"
raw "an array" person "$BAD" "[$BASE]"
for k in repo owner pr files closing issues messages check_runs; do
  check "no $k" person "$BAD" "del(.$k)"
  check "null $k" person "$BAD" ".$k = null"
  check "$k of the wrong type" person "$BAD" ".$k = 5"
done
for k in user head body draft labels changed_files commits mergeable mergeable_state; do
  check "no pr.$k" person "$BAD" "del(.pr.$k)"
done
for k in .files[0].filename .files[0].status .files[0].additions .closing.totalCount .closing.nodes \
  .closing.nodes[0].repository .issues[0].number .issues[0].state .issues[0].user .issues[0].labels \
  .check_runs[0].id .check_runs[0].name .check_runs[0].conclusion; do
  check "no $k" person "$BAD" "del($k)"
done
check "pr.body of the wrong type" person "$BAD" '.pr.body = 5'
check "labels as plain strings" person "$BAD" '.issues[0].labels = ["lane:auto"]'
check "an issue wasn't fetched" person "$BAD" '.issues = []'
check "another issue was fetched" person "$BAD" '.issues[0].number = 9'
check "fewer issues listed than counted" person "$BAD" '.closing.totalCount = 2'
check "a commit message is missing" person "$BAD" '.pr.commits = 2'

# Dependabot Cargo updates (#581): a Cargo.lock-only PR of releases that have had their cooldown.
# lock <entry>... : a lockfile; an entry is "name version [source]", source "-" for a workspace member.
lock() {
  local e name version source
  printf '# This file is automatically @generated by Cargo.\nversion = 4\n'
  for e in "$@"; do
    read -r name version source <<<"$e"
    printf '\n[[package]]\nname = "%s"\nversion = "%s"\n' "$name" "$version"
    [ "$source" = - ] && continue
    printf 'source = "%s"\nchecksum = "%064d"\n' "${source:-registry+https://github.com/rust-lang/crates.io-index}" "${#version}"
    printf 'dependencies = [\n "libc",\n]\n'
  done
}
OLD="$(lock "gdrox 0.1.0 -" "libc 0.2.1" "thiserror 2.0.24" "syn 2.0.1" "syn 3.0.1")"
NEW="$(lock "gdrox 0.1.0 -" "libc 0.2.1" "thiserror 2.0.27" "syn 2.0.1" "syn 3.0.1")"
BOT="$(printf '%s' "$BASE" | jq --arg base "$OLD" --arg head "$NEW" '
  .pr.user.login = "dependabot[bot]" | .pr.body = "Bumps thiserror."
  | .files = [{filename: "Cargo.lock", status: "modified", additions: 2}]
  | .closing = {totalCount: 0, nodes: []} | .issues = []
  | .messages = ["chore: Bump thiserror"] | .commit_meta = [{author: "dependabot[bot]", committer: "web-flow", verified: true}]
  | .lock = {$base, $head} | .now = ("2027-01-10T00:00:00Z" | fromdateiso8601)
  | .releases = [{name: "thiserror", version: "2.0.27", created_at: "2027-01-01T00:00:00.123456Z", yanked: false}]
  | .check_runs |= map(if .name == "pr-gates" then .conclusion = "skipped" else . end)')"
# bot <name> <expected answer> <part of the expected reason> <jq filter that changes BOT>
bot() {
  local json
  json="$(printf '%s' "$BOT" | jq "$DEFS $4")" || { echo "FAIL $1: bad test filter"; fails=$((fails + 1)); return; }
  raw "$1" "$2" "$3" "$json"
}
# head <name> <expected answer> <part of the expected reason> <entry>...: BOT with another head lockfile.
head_lock() {
  local name="$1" want="$2" why="$3"; shift 3
  raw "$name" "$want" "$why" "$(printf '%s' "$BOT" | jq --arg head "$(lock "$@")" '.lock.head = $head')"
}
bot "dependabot update past its cooldown" veto "" .
bot "dependabot release exactly 3 days old" veto "" '.releases[0].created_at = "2027-01-07T00:00:00Z"'
bot "dependabot release too young" person "younger than 3 days: thiserror 2.0.27" '.releases[0].created_at = "2027-01-07T00:00:01+00:00"'
bot "dependabot release yanked" person "yanked" '.releases[0].yanked = true'
bot "dependabot release without a publish date" person "thiserror 2.0.27" '.releases = []'
bot "dependabot without a lockfile" person "lockfile" 'del(.lock)'
head_lock "dependabot downgrade" person "not newer than the locked version: thiserror 2.0.1" "gdrox 0.1.0 -" "libc 0.2.1" "thiserror 2.0.1" "syn 2.0.1" "syn 3.0.1"
head_lock "dependabot downgrade beside another series" person "not newer than the locked version: syn 2.0.0" "gdrox 0.1.0 -" "libc 0.2.1" "thiserror 2.0.24" "syn 2.0.0" "syn 3.0.1"
bot "dependabot crate on the lockfile's first line" person "new crate: evil" '.lock.head = "[[package]]\nname = \"evil\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n" + .lock.head'
head_lock "dependabot adds a crate" person "new crate: evil" "gdrox 0.1.0 -" "libc 0.2.1" "thiserror 2.0.27" "syn 2.0.1" "syn 3.0.1" "evil 1.0.0"
head_lock "dependabot major bump" person "not semver-compatible: thiserror 3.0.0" "gdrox 0.1.0 -" "libc 0.2.1" "thiserror 3.0.0" "syn 2.0.1" "syn 3.0.1"
head_lock "dependabot 0.x minor bump" person "not semver-compatible: libc 0.3.0" "gdrox 0.1.0 -" "libc 0.3.0" "thiserror 2.0.24" "syn 2.0.1" "syn 3.0.1"
head_lock "dependabot pre-release" person "pre-release" "gdrox 0.1.0 -" "libc 0.2.1" "thiserror 2.0.27-rc.1" "syn 2.0.1" "syn 3.0.1"
head_lock "dependabot git source" person "not from crates.io: thiserror" "gdrox 0.1.0 -" "libc 0.2.1" "thiserror 2.0.27 git+https://example.com/x" "syn 2.0.1" "syn 3.0.1"
head_lock "dependabot swaps a source in place" person "changed in place: libc 0.2.1" "gdrox 0.1.0 -" "libc 0.2.1 git+https://example.com/x" "thiserror 2.0.24" "syn 2.0.1" "syn 3.0.1"
head_lock "dependabot bumps a workspace member" person "not from crates.io: gdrox" "gdrox 0.2.0 -" "libc 0.2.1" "thiserror 2.0.24" "syn 2.0.1" "syn 3.0.1"
bot "dependabot lockfile with an unknown line" person "unexpected line" '.lock.head += "\n[patch.unused]\n"'
bot "dependabot changes another file" person "only Cargo.lock" 'files(["Cargo.lock", "Cargo.toml"])'
bot "dependabot changes a workflow" person "only Cargo.lock" 'files([".github/workflows/ci.yml"])'
bot "someone else's commit on a dependabot PR" person "not Dependabot's own" '.commit_meta[0].author = "boss"'
bot "unverified commit on a dependabot PR" person "not Dependabot's own" '.commit_meta[0].verified = false'
bot "commit list that is too short" person "not Dependabot's own" '.commit_meta = []'
bot "dependabot PR that closes an issue" person "closes 1 issues" '.closing.totalCount = 1'
bot "dependabot commit message closes an issue" person "closes an issue" '.messages = ["fixes #7"]'
bot "dependabot hold label" person "hold label" '.pr.labels = [{name: "hold"}]'
bot "dependabot from a fork" person "a fork" '.pr.head.repo.full_name = "stranger/repo"'
bot "dependabot failed check" person "dependencies is not green" 'without_check("dependencies") | check("dependencies"; "failure")'
bot "dependabot conflict" person "conflicts" '.pr.mergeable = false'

# The list can be longer than one command-line argument may be.
check "2,000 files" veto "" 'agent_pr | files([range(2000) | "crates/gdrox-drive/src/\("d" * 100)\(.).rs"])'

# The project config (#520). TICKET_FLOW_CONFIG names the file config.sh reads.
root="$(cd "$(dirname "$script")/.." && pwd)"
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
export TICKET_FLOW_CONFIG="$work/c.json"
# config <jq filter that changes the real config>
config() { jq "$1" "$root/.ticket-flow.json" > "$TICKET_FLOW_CONFIG" || { echo "FAIL bad config filter: $1"; fails=$((fails + 1)); }; }
NO_CONFIG="the project config (.ticket-flow.json) is missing or invalid"
check "missing config" person "$NO_CONFIG" . 2>/dev/null
check "missing config, veto lane" person "$NO_CONFIG" agent_pr 2>/dev/null
: > "$TICKET_FLOW_CONFIG"; check "empty config" person "$NO_CONFIG" . 2>/dev/null
config 'del(.checks.required)'; check "config without required checks" person "$NO_CONFIG" . 2>/dev/null
config 'del(.dependency_updates)'; bot "no cooldown configured" person "no dependency cooldown" .
config '.dependency_updates.cooldown_days = 30'; bot "a longer cooldown from the config" person "younger than 30 days" .
config '.paths.may_merge_alone += ["docs/(a"]'; check "config with a bad pattern" person "$NO_CONFIG" . 2>/dev/null

# A config that leaves out the built-in hard stops, and even lets them merge alone, still can't free them.
BUILT_IN='["\\.ticket-flow\\.json", "\\.github/.+", "scripts/.+", "\\.agents/.+", "\\.claude/.+", "(AGENTS|CLAUDE)\\.md"]'
config ".paths.needs_person = {invariants: [\"x\"], security: [\"x\"], governance: [\"x\"]} | .paths.may_merge_alone += $BUILT_IN"
check "deny.toml waits only because of the config" veto "" 'agent_pr | files(["deny.toml"])'
for f in .ticket-flow.json .github/workflows/merge-gate.yml scripts/config.sh .agents/skills/a.md .claude/scheduled/work.md AGENTS.md CLAUDE.md \
  specs/AGENTS.md crates/gdrox-core/CLAUDE.md macos/Tests/.claude crates/gdrox-core/tests/.claude/skills/a/SKILL.md; do
  check "built-in hard stop, lane:auto: $f" person "hard-stop file(s); a person must merge: $f" "files([\"$f\"])"
  check "built-in hard stop, veto lane: $f" person "hard-stop" "agent_pr | files([\"docs/user-guide.md\", \"$f\"])"
done

# The rules follow the config.
config '.paths.needs_person.governance += ["README\\.md"] | .paths.may_merge_alone += ["web/.+"] | .checks.required += ["check web"]
  | .checks.extra = [{paths: ["web/src/.+"], test: "web/tests/.+", check: "web e2e"}, {paths: ["api/.+"], test: "api/tests/.+"}]'
check "a hard stop added in the config" person "hard-stop file(s); a person must merge: README.md" 'agent_pr | files(["README.md"])'
check "a required check added in the config" person "check web is not green" 'files(["web/a"])'
check "a path allowed in the config" auto "" 'files(["web/a"]) | check("check web"; "success")'
check "an extra check from the config" person "web e2e is not green" 'fix | files(["web/src/a", "web/tests/a"]) | check("check web"; "success")'
check "an extra check and test from the config" auto "" 'fix | files(["web/src/a", "web/tests/a"]) | check("check web"; "success") | check("web e2e"; "success")'
check "each risky path needs its own test" person "updating a test in: api/tests/.+" \
  'fix | files(["web/src/a", "web/tests/a", "api/a"]) | check("check web"; "success") | check("web e2e"; "success")'
unset TICKET_FLOW_CONFIG

[ "$fails" -eq 0 ] && echo "all passed" || { echo "$fails failed"; exit 1; }
