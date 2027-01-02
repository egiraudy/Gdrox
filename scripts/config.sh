#!/usr/bin/env bash
# shellcheck disable=SC2016 # $x in the jq filters is jq's.
# Reads the ticket workflow's project settings, .ticket-flow.json (docs/ticket-workflow.md, Project config; #519).
# Always checks the whole file first: if anything in it is wrong, prints every problem on stderr,
# nothing on stdout, and exits 1, so a caller never acts on half a config.
# Usage: scripts/config.sh                  only check the file
#        scripts/config.sh '<jq filter>'    then print what the filter selects, as raw text
# TICKET_FLOW_CONFIG names another file, for the tests.
# Tests: scripts/tests/config.test.sh
set -euo pipefail
file="${TICKET_FLOW_CONFIG:-$(cd "$(dirname "$0")/.." && pwd)/.ticket-flow.json}"

die() { echo "config: $file: $1" >&2; exit 1; }
[ -f "$file" ] || die "no such file"
jq -es 'length == 1' "$file" >/dev/null 2>&1 || die "not one valid JSON value"

# jq keeps only the last of two equal keys, which could silently drop a protected path. The stream has
# one event per value and one where each object or list closes, so a repeated section counts too.
repeated="$(jq -rn --stream '[inputs | if length == 2 then .[0] else .[0][:-1] end] | group_by(.) | .[] | select(length > 1) | .[0] | map(tostring) | join(".")' "$file")"
[ -z "$repeated" ] || die "set twice: $(printf '%s' "$repeated" | tr '\n' ' ')"

problems="$(jq -r '
  def text: type == "string" and test("\\S");
  def hours: type == "number" and . > 0 and . == floor;

  # Every check below prints its problems and nothing when all is well. $at says where.
  def need($at; ok; $what): if ok then empty else "\($at): \($what)" end;
  # An object with exactly these keys, plus any of the optional ones.
  def keys_are($at; $required; $optional):
    if type != "object" then "\($at): must be an object"
    else
      ((keys - $required - $optional)[] | "\($at): unknown key \"\(.)\""),
      (($required - keys)[] | "\($at): missing key \"\(.)\"")
    end;
  def list($at; each):
    if type != "array" or length == 0 then "\($at): must be a list with at least one entry"
    else to_entries[] | .key as $i | .value | each | "\($at)[\($i)]: \(.)" end;
  def texts($at): list($at; if text then empty else "must be text" end);
  # A path pattern is a regular expression for the whole path, without ^ and $.
  def pattern:
    if text | not then "must be text"
    elif test("^\\^|\\$$") then "bad path pattern \(tojson): leave out ^ and $, it always matches the whole path"
    elif startswith("/") then "bad path pattern \(tojson): paths start at the top of the repository, without /"
    elif contains("**") then "bad path pattern \(tojson): this is a regular expression, not a glob"
    else . as $p
      | (try (if ("" | test("^(\($p))$")) or ("any/file" | test("^(\($p))$")) then "matches everything" else empty end)
         catch "not a valid regular expression")
      | "bad path pattern \($p | tojson): \(.)"
    end;
  def patterns($at): list($at; pattern);
  # GitHub refuses a label description over 100 characters, and labels.sh reads one per line.
  def label_text($at): need($at; text and length <= 100 and (contains("\n") | not); "must be one line of text, at most 100 characters");

  if type != "object" then "the file must hold an object" else
    keys_are("top level"; ["product", "areas", "paths", "checks", "docs", "operations"]; ["dependency_updates"]),

    (if has("dependency_updates") then .dependency_updates
      | keys_are("dependency_updates"; ["lockfile", "cooldown_days"]; []),
        (objects |
          (.lockfile | need("dependency_updates.lockfile"; text; "must be text")),
          (.cooldown_days | need("dependency_updates.cooldown_days"; hours; "must be a whole number above 0")))
      else empty end),

    (.product | objects |
      (.name | need("product.name"; text; "must be text")),
      (.description | need("product.description"; text; "must be text")),
      (.safety_rules | texts("product.safety_rules")),
      (.severities | keys_are("product.severities"; ["P0", "P1", "P2", "P3"]; [])),
      (.severities | objects | to_entries[] | .key as $k | .value | label_text("product.severities.\($k)"))),
    (.product | keys_are("product"; ["name", "description", "safety_rules", "severities"]; [])),

    (.areas | need("areas"; type == "object" and length > 0; "must be an object with at least one area")),
    (.areas | objects | to_entries[] | "areas.\(.key)" as $at |
      need($at; .key | test("^[a-z0-9][a-z0-9-]*$"); "an area name has only a-z, 0-9 and -"),
      (.value | keys_are($at; ["description", "paths", "risky"]; [])),
      (.value | objects |
        (.description | label_text("\($at).description")),
        (.paths | patterns("\($at).paths")),
        (.risky | need("\($at).risky"; type == "boolean"; "must be true or false")))),

    (.paths | keys_are("paths"; ["needs_person", "may_merge_alone"]; [])),
    (.paths | objects |
      (.needs_person | keys_are("paths.needs_person"; ["invariants", "security", "governance"]; [])),
      (.needs_person | objects | to_entries[] | .key as $k | .value | patterns("paths.needs_person.\($k)")),
      (.may_merge_alone | patterns("paths.may_merge_alone"))),

    (.checks | keys_are("checks"; ["required", "local", "extra"]; [])),
    (.checks | objects |
      (.required | texts("checks.required")),
      (.local | texts("checks.local")),
      (.extra | need("checks.extra"; type == "array"; "must be a list")),
      (.extra | arrays | to_entries[] | "checks.extra[\(.key)]" as $at | .value |
        keys_are($at; ["paths"]; ["check", "local", "test"]),
        (objects |
          need($at; has("check") or has("test"); "needs a \"check\" or a \"test\""),
          (.paths | patterns("\($at).paths")),
          (if has("check") then .check | need("\($at).check"; text; "must be text") else empty end),
          (if has("local") then .local | need("\($at).local"; text; "must be text") else empty end),
          (if has("test") then .test | pattern | "\($at).test: \(.)" else empty end)))),

    (.docs | keys_are("docs"; ["specs", "project_page", "changelog"]; [])),
    (.docs | objects |
      (.specs | texts("docs.specs")),
      (.project_page | need("docs.project_page"; text; "must be text")),
      (.changelog | need("docs.changelog"; text; "must be text"))),

    (.operations | keys_are("operations"; ["tracker_issue", "veto_hours", "stale_claim_hours", "conflict_advice"]; [])),
    (.operations | objects |
      (.conflict_advice | need("operations.conflict_advice"; text; "must be text")),
      (del(.conflict_advice) | to_entries[] | .key as $k | .value |
        need("operations.\($k)"; hours; "must be a whole number above 0")))
  end' "$file")" || die "could not be checked"
if [ -n "$problems" ]; then
  printf '%s\n' "$problems" | while IFS= read -r p; do echo "config: $p" >&2; done
  exit 1
fi

[ "$#" -eq 0 ] || jq -r "$1" "$file"
