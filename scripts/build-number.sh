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
# Prints the Gdrox build number (#272), the one source for the agent, the CLI and the app:
#   139              a clean checkout of a commit on main: main's first-parent commit count, which
#                    every merged PR raises by one (main is never rewritten, see AGENTS.md)
#   138-dev.1a2b3c4  anything else (a branch, local changes): the count where it left main, plus
#                    its commit, so it never claims a number a later main build will use
#   0-dev.1a2b3c4    no main ref to count from, or a shallow clone
#   0-unknown        not a git checkout
# GDROX_BUILD_NUMBER, when set, is printed as is (release builds).
#
# Usage: scripts/build-number.sh [repo-dir]   (default: this repository)

set -euo pipefail

if [[ -n "${GDROX_BUILD_NUMBER:-}" ]]; then
  printf '%s\n' "${GDROX_BUILD_NUMBER}"
  exit 0
fi

cd "${1:-$(dirname "${BASH_SOURCE[0]}")/..}"

if ! git rev-parse -q --verify 'HEAD^{commit}' >/dev/null 2>&1; then
  echo "0-unknown"
  exit 0
fi
head="$(git rev-parse HEAD)"
short="$(git rev-parse --short=7 HEAD)"

main=""
for ref in refs/remotes/origin/main refs/heads/main; do
  if git rev-parse -q --verify "${ref}^{commit}" >/dev/null; then
    main="${ref}"
    break
  fi
done
if [[ -z "${main}" || "$(git rev-parse --is-shallow-repository)" == "true" ]]; then
  echo "0-dev.${short}"
  exit 0
fi

# GIT_OPTIONAL_LOCKS=0: status must not rewrite the index, which build.rs watches. Not
# `rev-list | grep -q`: grep stopping early fails the pipeline under pipefail.
if [[ -z "$(GIT_OPTIONAL_LOCKS=0 git status --porcelain --untracked-files=no)" ]] \
  && grep -qx "${head}" <<<"$(git rev-list --first-parent "${main}")"; then
  git rev-list --count --first-parent "${head}"
  exit 0
fi

# The base is the newest commit on main's first-parent line that this build contains, so a
# commit inside a merged PR doesn't count its own branch's commits.
count="$(git rev-list --count --first-parent "${main}")"
for c in $(git rev-list --first-parent "${main}"); do
  if git merge-base --is-ancestor "${c}" HEAD; then
    echo "${count}-dev.${short}"
    exit 0
  fi
  count=$((count - 1))
done
echo "0-dev.${short}"
