#!/usr/bin/env bash
# shellcheck disable=SC2016 # $x in the jq filters is jq's.
# Decides whether the merge gate may merge a PR by itself (#518). Reads one JSON object on stdin, makes
# no GitHub calls, and prints two lines: the answer, then the reason.
#   auto     merge now (every closing issue is lane:auto, only allowed paths)
#   veto     merge after the 24-hour veto window (every closing issue is lane:agent-pr, sev:P2 or P3)
#   person   not now, or never, without a person
# Missing or malformed input, or any error in here, answers `person`; the exit code is always 0.
# The review verdict, the AUTO_MERGE switch and the veto clock stay in .github/workflows/merge-gate.yml.
#
# Input (GitHub's own REST shapes, extra fields are ignored):
#   repo, owner   "owner/name" and the maintainer's login
#   pr            the pull request
#   files         its changed files: {filename, previous_filename, status, additions}
#   closing       its GraphQL closingIssuesReferences: {totalCount, nodes: [{number, repository}]}
#   issues        those issues
#   messages      its commit messages
#   check_runs    the head commit's check runs: {id, name, conclusion}
# Tests: scripts/tests/merge-eligibility.test.sh. The rules: docs/ticket-workflow.md, Merge gate.
set -uo pipefail

# Must match the job names in ci.yml and tickets.yml, and the ruleset on main.
REQUIRED_CHECKS="check-portable check-macos check-macos-intel dependencies pr-gates"
# Hard-stop files always require a person to merge, even if an issue is labeled lane:auto (#407)
# or eligible for the 24-hour veto window (#408):
# 1. Invariant-enforcing files (SafetyGate, Holding, StateDb/migrations, LocalFs::purge, Drive trash path).
HARD_STOP_INVARIANT_PATHS='^(crates/gdrox-core/src/(safety|holding|db)(\.rs|/.*)|crates/gdrox-platform-macos/src/local_fs(\.rs|/.*)|crates/gdrox-drive/src/client(\.rs|/.*))$'
# 2. Security, credentials, FFI, IPC protocol, updater, and signing/packaging files.
HARD_STOP_SECURITY_PATHS='^(crates/gdrox-core/src/updater(\.rs|/.*)|crates/gdrox-drive/src/(oauth|tls)(\.rs|/.*)|crates/gdrox-platform-macos/src/(host|bridge)(\.rs|/.*)|crates/gdrox-platform-macos/objc/.*|crates/gdrox-ipc/.*|macos/Sources/(GdroxIPC|GdroxSupervisor|GdroxFinderSync)/.*|macos/Packaging/.*)$'
# 3. Gate, CI, scripts, agent rules, dependency/build manifests, and setup/legal docs.
HARD_STOP_GOVERNANCE_PATHS='^(\.ticket-flow\.json|\.github/.*|scripts/.*|\.agents/.*|\.claude/.*|\.cargo/.*|AGENTS\.md|CLAUDE\.md|Cargo\.toml|.+/Cargo\.toml|Cargo\.lock|deny\.toml|rust-toolchain\.toml|rustfmt\.toml|crates/[^/]+/build\.rs|macos/Package\.(swift|resolved)|LICENSE|NOTICE|TRADEMARKS\.md|docs/(ticket-workflow|development|build-from-source|oauth-setup|privacy-policy|terms-of-service)\.md)$'
# Always-allowed lane:auto paths (docs, specs, tests, pure SwiftUI views).
BASE_ALLOWED_PATHS='^(CHANGELOG\.md|docs/user-guide\.md|docs/origin\.md|docs/images/[^/]+|specs/[^/]+\.md|crates/[^/]+/tests/.+|macos/Tests/.+|macos/Sources/GdroxApp/Views/[^/]+\.swift)$'
# Non-hard-stop data-safety crate source files allowed in lane:auto only for size:S fixes with a
# simulator test under crates/gdrox-sim/tests/ and (for gdrox-core) green `mutants` check.
DATA_SAFETY_SRC_PATHS='^crates/(gdrox-core|gdrox-drive|gdrox-platform-macos)/src/.+\.rs$'

input="$(cat)"

field() { printf '%s' "$input" | jq -r "$1"; }
# grep, but "no match" is not an error while a real failure still is.
match() { grep -E "$@" || [ $? -eq 1 ]; }
answer() { printf '%s\n%s\n' "$1" "$2"; exit 0; }
one_line() { printf '%s' "$1" | tr '\n' ' '; }

well_formed() {
  printf '%s' "$input" | jq -es '
    def labels: type == "array" and all(.[]; .name | type == "string");
    def count: type == "number" and . >= 0 and . == floor;
    length == 1 and (.[0] |
      (.repo | type == "string" and length > 0)
      and (.owner | type == "string" and length > 0)
      and (.pr | type == "object"
        and (.user.login | type == "string")
        and (.head | type == "object" and has("repo"))
        and (.draft | type == "boolean")
        and (.labels | labels)
        and (.changed_files | count)
        and (.commits | count)
        and has("mergeable") and (.mergeable | type == "boolean" or . == null)
        and (.mergeable_state | type == "string"))
      and (.files | type == "array" and all(.[];
        (.filename | type == "string" and length > 0)
        and (.previous_filename | type == "string" or . == null)
        and (.status | type == "string")
        and (.additions | count)))
      and (.closing | type == "object"
        and (.totalCount | count)
        and (.nodes | type == "array" and all(.[];
          (.number | count) and (.repository.nameWithOwner | type == "string"))))
      and (.issues | type == "array" and all(.[];
        (.number | count)
        and (.state | type == "string")
        and (.user.login | type == "string")
        and (.labels | labels)))
      and (.messages | type == "array" and all(.[]; type == "string"))
      and (.check_runs | type == "array" and all(.[];
        (.id | count)
        and (.name | type == "string")
        and has("conclusion") and (.conclusion | type == "string" or . == null))))' >/dev/null 2>&1
}

decide() {
  local files hard_stop ds_files core_ds_files total bad outside sim_tests closers runs c mode
  if ! well_formed; then answer person "missing or malformed input"; fi

  if [ "$(field '.pr.head.repo.full_name == .repo and .pr.user.login == .owner and .pr.draft == false')" != true ]; then
    answer person "a fork, another author's PR or a draft"
  fi
  if [ "$(field '[.pr.labels[].name] | index("hold") == null')" != true ]; then
    answer person "has hold label; auto-merge paused"
  fi

  # Changed files come before the linked issues, so data-safety source changes and hard-stop
  # protections apply consistently across lane:auto and the 24-hour veto window.
  # GitHub's files list stops at 3000: refuse when it doesn't cover every changed file.
  if [ "$(field '(.files | length) == .pr.changed_files')" != true ]; then
    answer person "the files list doesn't cover all $(field .pr.changed_files) changed files"
  fi
  files="$(field '.files[] | .filename, (.previous_filename // "")' | match .)"
  if [ -z "$files" ]; then answer person "no changed files"; fi

  hard_stop="$(printf '%s\n' "$files" \
    | match "$HARD_STOP_INVARIANT_PATHS|$HARD_STOP_SECURITY_PATHS|$HARD_STOP_GOVERNANCE_PATHS")"
  if [ -n "$hard_stop" ]; then
    answer person "touches hard-stop file(s); a person must merge: $(one_line "$hard_stop")"
  fi
  ds_files="$(printf '%s\n' "$files" | match "$DATA_SAFETY_SRC_PATHS")"
  core_ds_files="$(printf '%s\n' "$files" | match '^crates/gdrox-core/src/')"

  # Every issue GitHub will close on merge, however it was linked (keyword forms, other repos,
  # the sidebar), not only the `Fixes #N` a script could parse.
  total="$(field .closing.totalCount)"
  if [ "$total" -eq 0 ] || [ "$total" -gt 50 ]; then answer person "closes $total issues"; fi
  if [ "$(field '.repo as $r | all(.closing.nodes[]; .repository.nameWithOwner == $r)')" != true ]; then
    answer person "closes an issue in another repository"
  fi
  if [ "$(field '([.closing.nodes[].number] | sort) as $n
      | ($n | length) == .closing.totalCount and $n == ([.issues[].number] | sort)')" != true ]; then
    answer person "missing or malformed input: the issues don't match the ones the PR closes"
  fi
  bad="$(field '.owner as $owner | .issues[]
    | [.labels[].name] as $l
    | select((.pull_request == null
        and .state == "open"
        and .user.login == $owner
        and ($l | index("hold") == null)
        and ($l | index("lane:human") == null)) | not)
    | "#\(.number)"')"
  if [ -n "$bad" ]; then
    answer person "$(one_line "$bad") is not an open owner issue without hold or lane:human"
  fi

  mode="$(printf '%s' "$input" | jq -r --argjson ds "$([ -n "$ds_files" ] && echo true || echo false)" '
    def has_label($x): index($x) != null;
    [.issues[] | [.labels[].name]] as $issues
    | if all($issues[]; has_label("lane:auto")
          and (if $ds then
                 has_label("size:S")
                 and (has_label("sev:P0") or has_label("sev:P1") or has_label("type:feature") | not)
               else
                 (has_label("type:feature") | not) or has_label("approved")
               end)) then "auto"
      elif all($issues[]; has_label("lane:agent-pr")
          and (has_label("sev:P2") or has_label("sev:P3"))
          and (has_label("sev:P0") or has_label("sev:P1") or has_label("type:feature") | not)) then "veto"
      else "person" end')"
  if [ "$mode" = auto ]; then
    outside="$(printf '%s\n' "$files" | match -v "$BASE_ALLOWED_PATHS" | match -v "$DATA_SAFETY_SRC_PATHS")"
    if [ -n "$outside" ]; then
      answer person "changes files outside the lane:auto paths: $(one_line "$outside")"
    fi
    if [ -n "$ds_files" ]; then
      # Data-safety source fixes must add or update at least one simulator test.
      sim_tests="$(field '.files[] | select((.filename | test("^crates/gdrox-sim/tests/.+\\.rs$"))
        and .status != "removed" and .additions > 0) | .filename')"
      if [ -z "$sim_tests" ]; then
        answer person "touches data-safety source without adding or updating a simulator test under crates/gdrox-sim/tests/"
      fi
    fi
  elif [ "$mode" != veto ]; then
    answer person "linked issue(s) require manual approval (not eligible for lane:auto or 24-hour veto)"
  fi

  # GitHub also closes issues a commit message names (`Fixes #N`, `owner/repo#N`, a URL), and those
  # aren't in closingIssuesReferences: refuse any PR whose commits do that. The commits list stops at
  # 250, so a longer PR waits for a person.
  if [ "$(field .pr.commits)" -gt 250 ]; then answer person "over 250 commits"; fi
  if [ "$(field '(.messages | length) == .pr.commits')" != true ]; then
    answer person "missing or malformed input: the commit messages don't cover every commit"
  fi
  closers="$(field '.messages[]' \
    | match -i '(^|[^[:alnum:]])(close[sd]?|fix(e[sd])?|resolve[sd]?):?[[:space:]]+([[:alnum:]_.-]+/[[:alnum:]_.-]+#[0-9]+|#[0-9]+|https?://)')"
  if [ -n "$closers" ]; then answer person "a commit message closes an issue: $(one_line "$closers")"; fi

  # The latest run of each check decides.
  runs="$(field '.check_runs | group_by(.name) | map(max_by(.id)) | .[] | "\(.name) \(.conclusion)"')"
  for c in $REQUIRED_CHECKS; do
    if ! grep -qxF "$c success" <<<"$runs"; then answer person "$c is not green yet"; fi
  done
  if [ -n "$core_ds_files" ] && ! grep -qxF "mutants success" <<<"$runs"; then
    answer person "mutants is not green yet (0 new missed mutants required for gdrox-core auto-merge)"
  fi

  if [ "$(field '.pr.mergeable == false or .pr.mergeable_state == "dirty"')" != false ]; then
    answer person "conflicts with main; leaving alone"
  fi
  answer "$mode" "every rule for this path passes"
}

# A plain assignment, not `if` or `||`: those would switch `set -e` off inside decide.
out="$(set -e; decide)"
rc=$?
if [ "$rc" -ne 0 ] || ! grep -qE '^(auto|veto|person)$' <<<"${out%%$'\n'*}"; then
  out=$'person\nmissing or malformed input'
fi
printf '%s\n' "$out"
