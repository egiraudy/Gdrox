#!/usr/bin/env bash
# shellcheck disable=SC2016 # $x in the jq filter is jq's.
# What a Dependabot update brings into Cargo.lock (#581). Reads {"base": "...", "head": "..."}, the
# two lockfiles' text, on stdin and prints "name version" for every release the head adds. Prints why
# and exits 1 when the change is one that needs a person: a crate the base did not lock, a version
# that is not semver-compatible with a locked one or not newer than it, anything not from crates.io, or a line it does not
# know. No network: the merge gate looks up the publish dates. Tests: merge-eligibility.test.sh.
set -euo pipefail
out="$(jq -r '
  def known: test("^(#.*|version = [0-9]+||\\[\\[package\\]\\]|name = \"[A-Za-z0-9_-]+\"|version = \"[0-9A-Za-z.+-]+\"|source = \"[^\"\\\\]+\"|checksum = \"[0-9a-f]{64}\"|dependencies = \\[| \"[^\"\\\\]+\",|\\])$");
  def value($k): [split("\n")[] | select(startswith($k + " = \"")) | ltrimstr($k + " = \"") | rtrimstr("\"")][0];
  def packages:
    if type != "string" or . == "" then error("no lockfile") else . end
    | (split("\n")[] | select(known | not) | error("unexpected line in the lockfile: \(.)")),
      [("\n" + .) | split("\n[[package]]\n")[1:][] | {name: value("name"), version: value("version"), source: value("source"), checksum: value("checksum")}];
  # Cargo treats versions as compatible when their leftmost non-zero part matches.
  def series: split("+")[0] | split(".")
    | if .[0] != "0" then .[0:1] elif .[1] != "0" then .[0:2] else .[0:3] end | join(".");
  def numbers: split("+")[0] | split(".") | map(tonumber);
  [.base | packages] as [$base] | [.head | packages] as [$head]
  | ($head - $base)[] as $p
  | "\($p.name) \($p.version)" as $id
  | if $p.source != "registry+https://github.com/rust-lang/crates.io-index" then
      if any($base[]; .name == $p.name and .version == $p.version) then error("changed in place: \($id)")
      else error("not from crates.io: \($id)") end
    elif any($base[]; .name == $p.name and .version == $p.version) then error("changed in place: \($id)")
    elif any($base[]; .name == $p.name) | not then error("new crate: \($p.name)")
    elif $p.version | split("+")[0] | contains("-") then error("pre-release: \($id)")
    elif any($base[]; .name == $p.name and (.version | series) == ($p.version | series)) | not then
      error("not semver-compatible: \($id)")
    elif any($base[]; .name == $p.name and (.version | series) == ($p.version | series)
        and (.version | numbers) < ($p.version | numbers)) | not then
      error("not newer than the locked version: \($id)")
    else $id end' 2>&1)" || { printf '%s\n' "${out##*): }" | head -n 1; exit 1; }
[ -z "$out" ] || printf '%s\n' "$out"
