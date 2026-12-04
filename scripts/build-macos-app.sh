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

set -euo pipefail

# Builds, signs, optionally notarizes, and packages a self-contained macOS Gdrox.app bundle
# plus a signed-update-ready SHA-256 release manifest in dist/.
#
# Optional environment variables:
#   BUILD_PROFILE             - release (default) or debug
#   GDROX_VERSION             - semantic version string (default: 0.1.0)
#   GDROX_OAUTH_CLIENT_ID     - build-time OAuth Desktop Client ID
#   GDROX_OAUTH_CLIENT_SECRET - build-time OAuth Desktop Client Secret (if required)
#   GDROX_CODESIGN_IDENTITY   - Developer ID Application identity for Hardened Runtime signing
#   GDROX_NOTARY_PROFILE      - `xcrun notarytool` keychain profile name for Apple notarization
#   GDROX_RELEASE_BASE_URL    - HTTPS base URL for `update-manifest.json` download_url
#   GDROX_CREATE_DMG          - set to 1 to also generate a compressed .dmg image

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST_DIR="${ROOT_DIR}/dist"
APP_BUNDLE="${DIST_DIR}/Gdrox.app"
BUILD_PROFILE="${BUILD_PROFILE:-release}"
VERSION="${GDROX_VERSION:-0.1.0}"
ARCH="$(uname -m)"
ZIP_NAME="Gdrox-${VERSION}-${ARCH}.zip"
ZIP_PATH="${DIST_DIR}/${ZIP_NAME}"

echo "==> Building Rust binaries (${BUILD_PROFILE})..."
CARGO_FLAGS=()
if [[ "${BUILD_PROFILE}" == "release" ]]; then
  CARGO_FLAGS+=(--release)
fi
(cd "${ROOT_DIR}" && cargo build "${CARGO_FLAGS[@]}" -p gdrox-agent -p gdrox-cli)

echo "==> Building Swift macOS targets (${BUILD_PROFILE})..."
SWIFT_CONFIG="release"
if [[ "${BUILD_PROFILE}" != "release" ]]; then
  SWIFT_CONFIG="debug"
fi
(cd "${ROOT_DIR}/macos" && swift build -c "${SWIFT_CONFIG}")

RUST_BIN_DIR="${ROOT_DIR}/target/${BUILD_PROFILE}"
SWIFT_BIN_DIR="${ROOT_DIR}/macos/.build/${SWIFT_CONFIG}"

echo "==> Assembling ${APP_BUNDLE}..."
rm -rf "${APP_BUNDLE}"
mkdir -p \
  "${APP_BUNDLE}/Contents/MacOS" \
  "${APP_BUNDLE}/Contents/Resources" \
  "${APP_BUNDLE}/Contents/Library/LaunchAgents" \
  "${APP_BUNDLE}/Contents/PlugIns"

cp "${SWIFT_BIN_DIR}/GdroxApp" "${APP_BUNDLE}/Contents/MacOS/GdroxApp"
cp "${SWIFT_BIN_DIR}/GdroxSupervisor" "${APP_BUNDLE}/Contents/MacOS/GdroxSupervisor"
cp "${RUST_BIN_DIR}/gdrox-agent" "${APP_BUNDLE}/Contents/MacOS/gdrox-agent"
cp "${RUST_BIN_DIR}/gdrox" "${APP_BUNDLE}/Contents/MacOS/gdrox"

if [[ -d "${SWIFT_BIN_DIR}/GdroxMacOS_GdroxApp.bundle" ]]; then
  cp -R "${SWIFT_BIN_DIR}/GdroxMacOS_GdroxApp.bundle" "${APP_BUNDLE}/Contents/Resources/"
fi

cp "${ROOT_DIR}/macos/Packaging/Info.plist" "${APP_BUNDLE}/Contents/Info.plist"
cp "${ROOT_DIR}/macos/Packaging/AppIcon.icns" "${APP_BUNDLE}/Contents/Resources/AppIcon.icns"
cp "${ROOT_DIR}/macos/Packaging/com.gdrox.supervisor.plist" \
   "${APP_BUNDLE}/Contents/Library/LaunchAgents/com.gdrox.supervisor.plist"

# Stamp version into Info.plist if overridden.
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString ${VERSION}" "${APP_BUNDLE}/Contents/Info.plist" >/dev/null

if [[ -n "${GDROX_CODESIGN_IDENTITY:-}" ]]; then
  echo "==> Signing ${APP_BUNDLE} with Hardened Runtime ('${GDROX_CODESIGN_IDENTITY}')..."
  codesign --force --options runtime --timestamp \
    --sign "${GDROX_CODESIGN_IDENTITY}" \
    "${APP_BUNDLE}/Contents/MacOS/gdrox-agent" \
    "${APP_BUNDLE}/Contents/MacOS/gdrox" \
    "${APP_BUNDLE}/Contents/MacOS/GdroxSupervisor"
  codesign --force --options runtime --timestamp \
    --entitlements "${ROOT_DIR}/macos/Packaging/GdroxApp.entitlements" \
    --sign "${GDROX_CODESIGN_IDENTITY}" \
    "${APP_BUNDLE}"
  codesign --verify --deep --strict --verbose=2 "${APP_BUNDLE}"
else
  echo "==> Ad-hoc signing ${APP_BUNDLE} (set GDROX_CODESIGN_IDENTITY for Developer ID)..."
  codesign --force --deep --sign - "${APP_BUNDLE}"
fi

echo "==> Packaging ${ZIP_PATH}..."
rm -f "${ZIP_PATH}"
ditto -c -k --keepParent "${APP_BUNDLE}" "${ZIP_PATH}"

if [[ -n "${GDROX_NOTARY_PROFILE:-}" ]]; then
  echo "==> Submitting ${ZIP_PATH} for Apple notarization (profile '${GDROX_NOTARY_PROFILE}')..."
  xcrun notarytool submit "${ZIP_PATH}" --keychain-profile "${GDROX_NOTARY_PROFILE}" --wait
  echo "==> Stapling notarization ticket to ${APP_BUNDLE}..."
  xcrun stapler staple "${APP_BUNDLE}"
  spctl --assess --type execute --verbose "${APP_BUNDLE}"
  rm -f "${ZIP_PATH}"
  ditto -c -k --keepParent "${APP_BUNDLE}" "${ZIP_PATH}"
fi

if [[ "${GDROX_CREATE_DMG:-0}" == "1" ]]; then
  DMG_PATH="${DIST_DIR}/Gdrox-${VERSION}-${ARCH}.dmg"
  echo "==> Creating ${DMG_PATH}..."
  rm -f "${DMG_PATH}"
  hdiutil create -volname "Gdrox ${VERSION}" -srcfolder "${APP_BUNDLE}" -ov -format UDZO "${DMG_PATH}"
  if [[ -n "${GDROX_CODESIGN_IDENTITY:-}" ]]; then
    codesign --force --timestamp --sign "${GDROX_CODESIGN_IDENTITY}" "${DMG_PATH}"
  fi
fi

SHA256="$(shasum -a 256 "${ZIP_PATH}" | awk '{print $1}')"
RELEASE_BASE="${GDROX_RELEASE_BASE_URL:-https://github.com/gdrox/gdrox/releases/download/v${VERSION}}"
PUBLISHED_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
cat > "${DIST_DIR}/update-manifest.json" <<EOF
{
  "version": "${VERSION}",
  "download_url": "${RELEASE_BASE}/${ZIP_NAME}",
  "sha256": "${SHA256}",
  "published_at": "${PUBLISHED_AT}",
  "min_macos_version": "14.0",
  "release_notes": "Gdrox ${VERSION} for macOS (${ARCH})"
}
EOF

echo "==> Built ${APP_BUNDLE}"
echo "==> Archive:  ${ZIP_PATH} (sha256: ${SHA256})"
echo "==> Manifest: ${DIST_DIR}/update-manifest.json"
