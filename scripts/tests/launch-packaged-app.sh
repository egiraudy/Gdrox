#!/usr/bin/env bash
# Launches a packaged Gdrox.app the way another Mac would see it and fails if it doesn't stay up
# (#513): from its zip, in a new folder, with the build folder hidden, since a resource looked up
# there works on the Mac that built the app and crashes everywhere else.
# CI only: it starts the real app, which must never meet a real profile.
# Usage: scripts/tests/launch-packaged-app.sh <Gdrox-*.zip>
set -euo pipefail

if [[ "${CI:-}" != "true" ]]; then
  echo "launch-packaged-app: starts the real app, so it only runs in CI" >&2
  exit 1
fi

zip="$1"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
work="$(mktemp -d)"
pid=""
cleanup() {
  [[ -z "$pid" ]] || kill "$pid" 2>/dev/null || true
  [[ ! -d "$root/macos/.build-hidden" ]] || mv "$root/macos/.build-hidden" "$root/macos/.build"
  rm -rf "$work"
}
trap cleanup EXIT

ditto -x -k "$zip" "$work"
[[ ! -d "$root/macos/.build" ]] || mv "$root/macos/.build" "$root/macos/.build-hidden"
mkdir -p "$work/home"

"$work/Gdrox.app/Contents/MacOS/gdrox" --version
"$work/Gdrox.app/Contents/MacOS/gdrox-agent" --version
HOME="$work/home" CFFIXED_USER_HOME="$work/home" \
  "$work/Gdrox.app/Contents/MacOS/GdroxApp" >"$work/app.log" 2>&1 &
pid=$!
for _ in $(seq 1 10); do
  sleep 1
  if ! kill -0 "$pid" 2>/dev/null; then
    pid=""
    echo "::error::Gdrox.app stopped right after launch"
    cat "$work/app.log"
    exit 1
  fi
done
echo "Gdrox.app launched and stayed up on $(uname -m), macOS $(sw_vers -productVersion)"
