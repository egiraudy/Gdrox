#!/usr/bin/env bash
# shellcheck disable=SC2016 # $x in the jq filters is jq's.
# Decides whether the merge gate may merge a PR by itself (#518). Reads one JSON object on stdin, makes
# no GitHub calls, and prints two lines: the answer, then the reason.
#   auto     merge now (every closing issue is lane:auto, only allowed paths)
#   veto     merge after the veto window (every closing issue is lane:agent-pr, sev:P2 or P3)
#   person   not now, or never, without a person
# A Dependabot PR has its own rules (decide_dependabot below): it answers `veto` or `person`.
# Missing or malformed input, a missing or invalid project config, or any error in here, answers
# `person`; the exit code is always 0. The paths and checks come from .ticket-flow.json, read by
# scripts/config.sh next to this script: the merge gate checks both out from the default branch.
# The review verdict, the AUTO_MERGE switch and the veto clock stay in .github/workflows/merge-gate.yml.
#
# Input (GitHub's own REST shapes, extra fields are ignored):
#   repo, owner   "owner/name" and the maintainer's login
#   pr            the pull request, with its body: that names the builder's session
#   files         its changed files: {filename, previous_filename, status, additions}
#   closing       its GraphQL closingIssuesReferences: {totalCount, nodes: [{number, repository}]}
#   issues        those issues
#   messages      its commit messages
#   check_runs    the head commit's check runs: {id, name, conclusion}
# and, for a Dependabot PR only:
#   commit_meta   one per commit: {author, committer, verified}
#   lock          {base, head}: the lockfile at the merge base and at the head
#   releases      the registry's data for each release lock-changes.sh prints: {name, version, created_at, yanked}
#   now           optional, seconds since 1970, for the tests
# Tests: scripts/tests/merge-eligibility.test.sh. The rules: docs/ticket-workflow.md, Merge gate.
set -uo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
# Always need a person, whatever the project config says: the config itself, the workflows, the
# scripts and the agents' rules decide what may merge, so no config can take them off the list (#520).
# Agents also read the rules in folders below the top one (#570).
# A regular expression for the whole path, like the ones in the config.
ALWAYS_PERSON='\.ticket-flow\.json|\.github/.*|scripts/.*|\.agents/.*|(.+/)?(\.claude(/.*)?|AGENTS\.md|CLAUDE\.md)'

input="$(cat)"

field() { printf '%s' "$input" | jq -r "$1"; }
setting() { printf '%s' "$config" | jq -r "$1"; }
# The lines on stdin whose whole text matches the pattern, and those that don't. jq, because
# config.sh checks the patterns with it: grep can read the same pattern differently.
matching() { jq -rR --arg p "$1" 'select(test("^(\($p))$"))'; }
not_matching() { jq -rR --arg p "$1" 'select(test("^(\($p))$") | not)'; }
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
        and has("body") and (.body | type == "string" or . == null)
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

no_closing_messages() {
  local closers
  # GitHub also closes issues a commit message names (`Fixes #N`, `owner/repo#N`, a URL), and those
  # aren't in closingIssuesReferences: refuse any PR whose commits do that. The commits list stops at
  # 250, so a longer PR waits for a person.
  if [ "$(field .pr.commits)" -gt 250 ]; then answer person "over 250 commits"; fi
  if [ "$(field '(.messages | length) == .pr.commits')" != true ]; then
    answer person "missing or malformed input: the commit messages don't cover every commit"
  fi
  closers="$(field '.messages[]' \
    | { grep -iE '(^|[^[:alnum:]])(close[sd]?|fix(e[sd])?|resolve[sd]?):?[[:space:]]+([[:alnum:]_.-]+/[[:alnum:]_.-]+#[0-9]+|#[0-9]+|https?://)' || [ $? -eq 1 ]; })"
  if [ -n "$closers" ]; then answer person "a commit message closes an issue: $(one_line "$closers")"; fi

}

# green_and_mergeable <check names, one per line>
green_and_mergeable() {
  local runs c
  # The latest run of each check decides.
  runs="$(field '.check_runs | group_by(.name) | map(max_by(.id)) | .[] | "\(.name) \(.conclusion)"')"
  while IFS= read -r c; do
    if [ -n "$c" ] && ! grep -qxF "$c success" <<<"$runs"; then answer person "$c is not green yet"; fi
  done <<<"$1"

  if [ "$(field '.pr.mergeable == false or .pr.mergeable_state == "dirty"')" != false ]; then
    answer person "conflicts with main; leaving alone"
  fi
}

# Dependabot's Cargo updates (#581): no issue and no Builder: line. Merges after the veto window when
# only the lockfile changes, by Dependabot alone, and every release it brings in has had its cooldown.
decide_dependabot() {
  local days lockfile changes why required
  days="$(setting '.dependency_updates.cooldown_days // empty')"
  lockfile="$(setting '.dependency_updates.lockfile // empty')"
  if [ -z "$days" ]; then answer person "no dependency cooldown configured: a person merges Dependabot PRs"; fi
  if [ "$(field '.pr.head.repo.full_name == .repo and .pr.draft == false')" != true ]; then
    answer person "a fork or a draft"
  fi
  if [ "$(field '[.pr.labels[].name] | index("hold") == null')" != true ]; then
    answer person "has hold label; auto-merge paused"
  fi
  if [ "$(printf '%s' "$input" | jq --arg f "$lockfile" '.pr.changed_files == 1 and [.files[] | [.filename, .status, .previous_filename]] == [[$f, "modified", null]]')" != true ]; then
    answer person "a Dependabot PR merges alone only when it changes only $lockfile"
  fi
  if [ "$(field .closing.totalCount)" -ne 0 ]; then answer person "closes $(field .closing.totalCount) issues"; fi
  if [ "$(field '.pr.commits <= 250 and (.commit_meta | type == "array") and (.commit_meta | length) == .pr.commits
      and all(.commit_meta[]; .author == "dependabot[bot]" and .committer == "web-flow" and .verified == true)')" != true ]; then
    answer person "a commit is not Dependabot's own, signed by GitHub"
  fi
  no_closing_messages
  if ! changes="$(field '.lock // {}' | "$here/lock-changes.sh")"; then answer person "$(one_line "$changes")"; fi
  why="$(printf '%s' "$input" | jq -r --arg changes "$changes" --argjson days "$days" '
    (.now // now) as $now | (.releases // []) as $releases
    | $changes | split("\n")[] | select(. != "") as $id
    | [$releases[] | select("\(.name) \(.version)" == $id)][0] as $r
    | if $r == null or ($r.created_at | type) != "string" then "no publish date for \($id)"
      elif $r.yanked != false then "yanked: \($id)"
      elif $now - ($r.created_at | sub("(\\.[0-9]+)?(Z|\\+00:00)$"; "Z") | fromdateiso8601) < $days * 86400 then
        "younger than \($days) days: \($id)"
      else empty end' | paste -sd ";" -)"
  if [ -n "$why" ]; then answer person "$(one_line "$why")"; fi
  # pr-gates skips Dependabot: its body cannot carry the lines that check reads.
  required="$(setting '.checks.required[] | select(. != "pr-gates")')"
  green_and_mergeable "$required"
  answer veto "Dependabot changed only $lockfile, and every new release is at least $days days old"
}

decide() {
  local config needs_person may_merge required builders extra files hard_stop risky total bad outside untested mode
  if ! config="$("$here/config.sh" .)"; then
    answer person "the project config (.ticket-flow.json) is missing or invalid: nothing merges by itself until it is fixed"
  fi
  needs_person="$ALWAYS_PERSON|$(setting '[.paths.needs_person[][]] | join("|")')"
  may_merge="$(setting '.paths.may_merge_alone | join("|")')"
  required="$(setting '.checks.required[]')"
  if ! well_formed; then answer person "missing or malformed input"; fi
  if [ "$(field .pr.user.login)" = "dependabot[bot]" ]; then decide_dependabot; fi

  if [ "$(field '.pr.head.repo.full_name == .repo and .pr.user.login == .owner and .pr.draft == false')" != true ]; then
    answer person "a fork, another author's PR or a draft"
  fi
  if [ "$(field '[.pr.labels[].name] | index("hold") == null')" != true ]; then
    answer person "has hold label; auto-merge paused"
  fi
  # With no builder named, review-gate accepts any review, even the builder's own (#571).
  builders="$(field '.pr.body // ""' | "$here/review-identity.sh" builder)"
  if [ -z "$builders" ]; then
    answer person "the PR body has no valid Builder: line, so its review may be the builder's own"
  fi

  # Changed files come before the linked issues, so the rules for risky source and hard-stop files
  # apply the same way to lane:auto and the veto window.
  # GitHub's files list stops at 3000: refuse when it doesn't cover every changed file.
  if [ "$(field '(.files | length) == .pr.changed_files')" != true ]; then
    answer person "the files list doesn't cover all $(field .pr.changed_files) changed files"
  fi
  files="$(field '.files[] | .filename, (.previous_filename // "")' | jq -rR 'select(. != "")')"
  if [ -z "$files" ]; then answer person "no changed files"; fi

  hard_stop="$(printf '%s\n' "$files" | matching "$needs_person")"
  if [ -n "$hard_stop" ]; then
    answer person "touches hard-stop file(s); a person must merge: $(one_line "$hard_stop")"
  fi
  # The entries of checks.extra whose paths this PR touches: what it needs on top.
  extra="$(printf '%s\n' "$files" | jq -nR --slurpfile config <(printf '%s' "$config") '
    [inputs] as $files
    | [$config[0].checks.extra[] | (.paths | join("|")) as $p | select(any($files[]; test("^(\($p))$")))]')"
  # Risky source: changes that need a test. lane:auto takes them only as size:S fixes with that test.
  risky="$(printf '%s' "$extra" | jq -r '[.[] | select(.test) | .paths[]] | join("|")')"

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

  mode="$(printf '%s' "$input" | jq -r --arg risky "$risky" '
    def has_label($x): index($x) != null;
    [.issues[] | [.labels[].name]] as $issues
    | if all($issues[]; has_label("lane:auto")
          and (if $risky != "" then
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
    outside="$(printf '%s\n' "$files" | not_matching "$may_merge${risky:+|$risky}")"
    if [ -n "$outside" ]; then
      answer person "changes files outside the lane:auto paths: $(one_line "$outside")"
    fi
    # Each kind of risky source must add or update at least one of its tests.
    untested="$(printf '%s' "$input" | jq -r --argjson extra "$extra" '
      [.files[] | select(.status != "removed" and .additions > 0) | .filename] as $changed
      | $extra[] | select(.test) | .test as $t
      | select(any($changed[]; test("\\A(\($t))\\z")) | not) | $t')"
    if [ -n "$untested" ]; then
      answer person "touches risky source without adding or updating a test in: $(one_line "$untested")"
    fi
  elif [ "$mode" != veto ]; then
    answer person "linked issue(s) require manual approval (not eligible for lane:auto or the veto window)"
  fi

  no_closing_messages
  green_and_mergeable "$required"$'\n'"$(printf '%s' "$extra" | jq -r '.[].check // empty')"
  answer "$mode" "every rule for this path passes"
}

# A plain assignment, not `if` or `||`: those would switch `set -e` off inside decide.
out="$(set -e; decide)"
rc=$?
if [ "$rc" -ne 0 ] || ! grep -qE '^(auto|veto|person)$' <<<"${out%%$'\n'*}"; then
  out=$'person\nmissing or malformed input'
fi
printf '%s\n' "$out"
