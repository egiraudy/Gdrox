#!/usr/bin/env bash
# Copyright 2026 The Gdrox Contributors
# SPDX-License-Identifier: Apache-2.0
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.
#
# Cuts a Gdrox release (#77). main is protected (#319), so a release is a PR plus a tag on its
# merge commit; this script never pushes to main and never merges.
#
#   scripts/release.sh [--dry-run] major|minor|patch
#       From a clean checkout of origin/main: files a release issue, makes branch
#       release/vX.Y.Z, bumps the version (Cargo.toml, Cargo.lock, both Info.plists), adds a
#       CHANGELOG.md entry (see "Changelog" below), and opens the release PR.
#   scripts/release.sh [--dry-run] finish vX.Y.Z
#       After the release PR is merged: tags the commit on origin/main that brought in vX.Y.Z,
#       pushes the tag, and creates a draft GitHub release with the changelog entry as notes. The tag
#       starts .github/workflows/release.yml, which adds the signed files; the owner publishes it (#345).
#       Safe to run again if it stops halfway.
#
# --dry-run prints what would happen and changes nothing (no files, branches, issues or tags).
# Changelog: the "## Unreleased" section of CHANGELOG.md and the files in changelog.d/ (one per PR,
# see changelog.d/README.md) become the entry, grouped by "###" heading, and the files are deleted.
# When both are empty, PR titles `feat: …` go under New, `fix: …` under Fixed, `perf: …` under Faster, and
# PRs labeled `breaking` under Breaking, on top. Other types are left out.

set -euo pipefail

dry=0
if [[ "${1:-}" == "--dry-run" ]]; then
  dry=1
  shift
fi
cmd="${1:-}"

die() {
  echo "release.sh: $*" >&2
  exit 1
}

cd "$(git rev-parse --show-toplevel)"
git fetch -q --tags origin main

cargo_version() { # [rev]: the workspace version, from the working tree or a commit
  local toml
  if [[ -n "${1:-}" ]]; then toml="$(git show "$1:Cargo.toml")"; else toml="$(cat Cargo.toml)"; fi
  perl -ne 'if (/^\[workspace\.package\]/) { $in = 1 } elsif (/^\[/) { $in = 0 }
            if ($in && /^version = "([^"]+)"/) { print $1; exit }' <<<"$toml"
}

# Prints the changelog sections for the PRs merged into origin/main since the last release was
# cut: since the parent of its version-bump commit, not its tag, so a PR merged while the
# release PR was open is listed next time. --no-merges: GitHub puts the PR title in the merge
# commit's body, which --grep would match too.
changelog_body() {
  local bump since range prs
  bump="$(git log -1 --no-merges --format=%H -E \
    --grep '^chore: release v[0-9]+\.[0-9]+\.[0-9]+ \(#[0-9]+\)$' origin/main)"
  if [[ -n "$bump" ]]; then
    since="$bump^"
  else
    since="$(git describe --tags --abbrev=0 --match 'v*' origin/main 2>/dev/null || true)"
  fi
  range="origin/main"
  [[ -n "$since" ]] && range="$since..origin/main"
  prs="$(git log --first-parent --format=%s "$range" |
    sed -nE 's/^Merge pull request #([0-9]+).*/\1/p' | sort -u)"
  [[ -n "$prs" ]] || { echo "- No changes."; return; }
  # shortcut: one listing of the newest 1000 merged PRs; page it once a release spans more.
  gh pr list --state merged --base main --limit 1000 --json number,title,labels \
    --jq '.[] | [.number, .title, ([.labels[].name] | join(","))] | @tsv' |
    PRS="$prs" perl -F'\t' -lane '
      BEGIN { %want = map { $_ => 1 } split /\n/, $ENV{PRS};
              @order = ("Breaking", "New", "Fixed", "Faster");
              %kind = (feat => "New", fix => "Fixed", perf => "Faster") }
      next unless $want{$F[0]};
      my ($type, $summary) = $F[1] =~ /^(\w+)(?:\([^)]*\))?!?: (.*)$/ or next;
      my $sec = (",$F[2]," =~ /,breaking,/) ? "Breaking" : $kind{$type};
      push @{$items{$sec}}, [$F[0], "- $summary"] if $sec;
      END {
        my @out;
        for my $s (@order) {
          next unless $items{$s};
          push @out, "### $s", "", map({ $_->[1] } sort { $a->[0] <=> $b->[0] } @{$items{$s}}), "";
        }
        @out = ("- No user-facing changes.", "") unless @out;
        pop @out;
        print for @out;
      }'
}

# The committed changelog.d/ files, one per PR (changelog.d/README.md).
fragments() {
  git ls-files 'changelog.d/*.md' ':!changelog.d/README.md'
}

# Merges the lines on stdin by "###" heading, headings in the order they first appear.
group_by_heading() {
  awk '
    !NF { next }
    /^### / { h = $0; if (!(h in body)) { order[++n] = h; body[h] = "" }; next }
    h == "" { print; top = 1; next }
    { body[h] = body[h] $0 "\n" }
    END { for (i = 1; i <= n; i++) { if (i > 1 || top) print ""; printf "%s\n%s", order[i], body[order[i]] } }'
}

start() {
  local file unreleased="" kind="$1" old new major minor patch branch body issue_url issue
  [[ -z "$(git status --porcelain --untracked-files=no)" ]] || die "the checkout has uncommitted changes"
  [[ "$(git rev-parse HEAD)" == "$(git rev-parse origin/main)" ]] ||
    die "HEAD is not origin/main; check out an up-to-date main first"
  old="$(cargo_version)"
  [[ "$old" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]] || die "Cargo.toml version '$old' is not X.Y.Z"
  major="${BASH_REMATCH[1]}" minor="${BASH_REMATCH[2]}" patch="${BASH_REMATCH[3]}"
  case "$kind" in
    major) new="$((major + 1)).0.0" ;;
    minor) new="$major.$((minor + 1)).0" ;;
    patch) new="$major.$minor.$((patch + 1))" ;;
  esac
  branch="release/v$new"
  git rev-parse -q --verify "refs/tags/v$new" >/dev/null && die "tag v$new already exists"
  git rev-parse -q --verify "refs/heads/$branch" >/dev/null &&
    die "branch $branch already exists here, from a run that stopped halfway? Push it and open its PR by hand, or delete it and close its release issue, then retry"
  git ls-remote --exit-code --heads origin "$branch" >/dev/null && die "branch $branch already exists on origin"
  # The changelog.d/ files (every PR adds one, AGENTS.md) and anything under "## Unreleased" are
  # the entry; the PR-title listing is the fallback when nobody kept either.
  [[ -f CHANGELOG.md ]] &&
    unreleased="$(awk '/^## Unreleased/ { on = 1; next } on && /^## / { exit } on { print }' CHANGELOG.md)"
  # A file without a heading would end up under the previous file's.
  for file in $(fragments); do
    [[ "$(awk 'NF { print; exit }' "$file")" == "### "* ]] || die "$file must start with a '### ' heading"
  done
  body="$({
    printf '%s\n' "$unreleased"
    for file in $(fragments); do awk '{ print }' "$file"; done
  } | group_by_heading)"
  [[ -n "$body" ]] || body="$(changelog_body)"

  echo "Branch: $branch"
  echo "Version: $old -> $new (Cargo.toml, Cargo.lock, macos/Packaging/Info.plist, macos/Packaging/FinderSync-Info.plist)"
  printf 'Changelog entry:\n## v%s (%s)\n\n%s\n' "$new" "$(date -u +%F)" "$body"
  [[ "$dry" -eq 0 ]] || { echo "Dry run: nothing changed."; return; }

  issue_url="$(gh issue create --title "Release v$new" \
    --label "type:release,area:release,status:in-review,lane:agent-pr,size:S,source:user" \
    --body "Release v$new: version bump and changelog. Opened by \`scripts/release.sh $kind\`; after the merge, run \`scripts/release.sh finish v$new\`.")"
  issue="${issue_url##*/}"
  git checkout -q -b "$branch"
  perl -0pi -e "s/(\\[workspace\\.package\\][^\\[]*?\\nversion = \")\\Q$old\\E\"/\${1}$new\"/" Cargo.toml
  perl -0pi -e "s/(\\nname = \"gdrox-[^\"]+\"\\nversion = \")\\Q$old\\E\"/\${1}$new\"/g" Cargo.lock
  perl -0pi -e "s|(<key>CFBundleShortVersionString</key>\\s*<string>)[^<]*|\${1}$new|" \
    macos/Packaging/Info.plist macos/Packaging/FinderSync-Info.plist
  [[ "$(cargo_version)" == "$new" ]] || die "could not bump the version in Cargo.toml"
  { echo "# Changelog"; echo
    # Every entry this script writes sits under the same two-line "# Changelog" header. The
    # Unreleased section stays on top, emptied: its content is now the new entry below it.
    printf '## Unreleased\n\n## v%s (%s)\n\n%s\n' "$new" "$(date -u +%F)" "$body"
    if [[ -f CHANGELOG.md ]]; then
      echo
      tail -n +3 CHANGELOG.md | awk '/^## Unreleased/ { skip = 1; next } skip && /^## / { skip = 0 } !skip { print }'
    fi
  } >CHANGELOG.md.new
  mv CHANGELOG.md.new CHANGELOG.md
  for file in $(fragments); do git rm -q "$file"; done
  git add Cargo.toml Cargo.lock macos/Packaging/Info.plist macos/Packaging/FinderSync-Info.plist CHANGELOG.md
  git commit -q -m "chore: release v$new (#$issue)"
  git push -q -u origin "$branch"
  gh pr create --base main --head "$branch" --title "chore: release v$new (#$issue)" --body "Fixes #$issue

**What changes**
- Version $old -> $new in \`Cargo.toml\`, \`Cargo.lock\` and both \`Info.plist\` files.
- \`CHANGELOG.md\` entry for v$new, from \`changelog.d/\` and Unreleased.

After this merges: \`scripts/release.sh finish v$new\` tags the merge commit and creates a draft GitHub release; the Release workflow adds the signed files and the owner publishes it.

**Tests:** n/a (version bump and changelog only)

**Specs:** n/a (no behavior change)

**Changelog:** the entry for v$new in \`CHANGELOG.md\`"
}

finish() {
  local tag="$1" want="${1#v}" commit="" tagged=0 c notes
  [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "expected a tag like v1.2.3, got '$tag'"
  # The oldest commit of the newest run of first-parent commits on main at this version: the
  # merge that brought the release in.
  for c in $(git rev-list --first-parent origin/main); do
    if [[ "$(cargo_version "$c")" == "$want" ]]; then
      commit="$c"
    elif [[ -n "$commit" ]]; then
      break
    fi
  done
  [[ -n "$commit" ]] || die "no commit on origin/main has version $want; is the release PR merged?"
  # A tag already on this commit is from a run that stopped halfway: carry on from there.
  if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
    [[ "$(git rev-parse "refs/tags/$tag^{commit}")" == "$commit" ]] ||
      die "tag $tag already exists on another commit than the release's, $commit"
    tagged=1
  fi
  notes="$(git show "$commit:CHANGELOG.md" | awk -v h="## $tag " '
    index($0, h) == 1 { on = 1; next }
    on && /^## / { exit }
    on { print }' | sed '/./,$!d')"
  [[ -n "$notes" ]] || die "CHANGELOG.md at $commit has no entry for $tag"
  echo "Tag: $tag on $(git log -1 --format='%h %s' "$commit")"
  printf 'Release notes:\n%s\n' "$notes"
  [[ "$dry" -eq 0 ]] || { echo "Dry run: nothing changed."; return; }
  [[ "$tagged" -eq 1 ]] || git tag -a "$tag" -m "$tag" "$commit"
  git push -q origin "refs/tags/$tag"
  # GitHub accepts a second draft for a tag, and the built files could land on either one.
  if gh release view "$tag" >/dev/null 2>&1; then
    echo "Release $tag already exists."
    return
  fi
  gh release create "$tag" --draft --verify-tag --title "$tag" --notes "$notes"
}

case "$cmd" in
  major | minor | patch) [[ $# -eq 1 ]] || die "usage: release.sh [--dry-run] $cmd"; start "$cmd" ;;
  finish) [[ $# -eq 2 ]] || die "usage: release.sh [--dry-run] finish vX.Y.Z"; finish "$2" ;;
  *) die "usage: release.sh [--dry-run] major|minor|patch | finish vX.Y.Z" ;;
esac
