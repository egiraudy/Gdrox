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
# plus an Ed25519-signed SHA-256 release manifest (update-manifest.json + .sig) in dist/.
#
# Optional environment variables:
#   BUILD_PROFILE             - release (default) or debug
#   GDROX_UNIVERSAL           - 1 builds for Apple silicon and Intel in one app; 0 only for this Mac's
#                               chip, which is faster (default: 1 with GDROX_CODESIGN_IDENTITY, else 0)
#   GDROX_VERSION             - semantic version string (default: Cargo workspace version)
#   GDROX_OAUTH_CLIENT_ID     - build-time OAuth Desktop Client ID
#   GDROX_OAUTH_CLIENT_SECRET - build-time OAuth Desktop Client Secret (if required)
#   GDROX_CODESIGN_IDENTITY   - Developer ID Application identity for Hardened Runtime signing
#   GDROX_TEAM_ID             - 10-char Apple Team ID (auto-extracted from identity if omitted)
#   GDROX_LOCAL_SIGN_IDENTITY - self-signed code-signing identity for local builds (default:
#                               "Gdrox Local Signing", used when present). A stable signature keeps
#                               Keychain "Always Allow" across rebuilds; ad-hoc signing resets it.
#                               Create once: Keychain Access > Certificate Assistant > Create a
#                               Certificate, name "Gdrox Local Signing", type "Code Signing".
#   GDROX_BUILD_NUMBER        - build number for the agent, the CLI and the app (default: from
#                               scripts/build-number.sh, #272: main's first-parent commit count, or
#                               <n>-dev.<sha> off main). CFBundleVersion gets its leading integer
#                               part (141-rc1 stamps 141).
#   GDROX_FINDERSYNC_APPEX    - optional path to a pre-built GdroxFinderSync.appex to embed & sign
#   GDROX_NOTARY_PROFILE      - `xcrun notarytool` keychain profile name for Apple notarization
#   GDROX_RELEASE_BASE_URL    - HTTPS base URL for `update-manifest.json` download_url
#   GDROX_CREATE_DMG          - set to 1 to also generate, sign, and notarize a compressed .dmg image
#   GDROX_UPDATE_SIGNING_KEY  - Ed25519 PEM key that signs update-manifest.json into
#                               update-manifest.json.sig (default: ~/.gdrox/update-signing-key.pem).
#                               Required for Developer ID builds; skipped with a warning otherwise.

extract_team_id() {
  local identity="${1:-}"
  if [[ "${identity}" =~ \(([A-Z0-9]{10})\) ]]; then
    printf '%s\n' "${BASH_REMATCH[1]}"
    return 0
  fi
  return 1
}

render_entitlements() {
  local team_id="$1"
  local src="$2"
  local dst="$3"
  if [[ ! "${team_id}" =~ ^[A-Z0-9]{10}$ ]]; then
    echo "error: invalid Apple Team ID '${team_id}' (expected 10 uppercase alphanumeric chars)" >&2
    return 1
  fi
  sed "s/\$(TeamIdentifierPrefix)/${team_id}./g" "${src}" > "${dst}"
  if grep -qF "\$(" "${dst}"; then
    echo "error: unexpanded Xcode build variable remains in rendered entitlements '${dst}'" >&2
    return 1
  fi
  if command -v plutil >/dev/null 2>&1; then
    plutil -lint "${dst}" >/dev/null
  fi
}

# CFBundleVersion: up to three dot-separated integers, so "v1.2.3-rc.1+b5" gives "1.2.3" (#197).
bundle_build_version() {
  local v="${1#v}"
  v="${v%%+*}"
  v="${v%%-*}"
  if [[ ! "${v}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "error: cannot derive CFBundleVersion from version '${1}'" >&2
    return 1
  fi
  printf '%s\n' "${v}"
}

# Prints 1 for a universal build and 0 for this Mac's chip only, from GDROX_UNIVERSAL and the signing
# identity. Refuses other values: "true" read as 0 would offer a one-chip release to every Mac (#513).
choose_universal() {
  case "$1" in
    0 | 1) printf '%s\n' "$1" ;;
    "") if [[ -n "$2" ]]; then echo 1; else echo 0; fi ;;
    *)
      echo "error: GDROX_UNIVERSAL must be 1, 0 or unset, not '$1'" >&2
      return 1
      ;;
  esac
}

# Fails unless every given executable runs on both Apple silicon and Intel (#513). An Intel Mac
# can't start an arm64-only binary, and every Mac is offered the same download.
require_universal() {
  local bin archs failed=0
  for bin in "$@"; do
    archs=" $(lipo -archs "${bin}") "
    if [[ "${archs}" != *" arm64 "* || "${archs}" != *" x86_64 "* ]]; then
      echo "error: $(basename "${bin}") is not universal (has:${archs% })" >&2
      failed=1
    fi
  done
  return "${failed}"
}

main() {
  local ROOT_DIR DIST_DIR APP_BUNDLE BUILD_PROFILE CARGO_VERSION VERSION ARCH ZIP_NAME ZIP_PATH
  ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
  DIST_DIR="${ROOT_DIR}/dist"
  APP_BUNDLE="${DIST_DIR}/Gdrox.app"
  BUILD_PROFILE="${BUILD_PROFILE:-release}"
  CARGO_VERSION="$(awk '/^\[workspace\.package\]/{in_ws=1;next} /^\[/{in_ws=0} in_ws && /^version[[:space:]]*=/{gsub(/"/, "", $3); print $3; exit}' "${ROOT_DIR}/Cargo.toml")"
  VERSION="${GDROX_VERSION:-${CARGO_VERSION:-0.1.0}}"
  local UNIVERSAL
  UNIVERSAL="$(choose_universal "${GDROX_UNIVERSAL:-}" "${GDROX_CODESIGN_IDENTITY:-}")" || return 1
  if [[ "${UNIVERSAL}" == "1" ]]; then ARCH="universal"; else ARCH="$(uname -m)"; fi
  ZIP_NAME="Gdrox-${VERSION}-${ARCH}.zip"
  ZIP_PATH="${DIST_DIR}/${ZIP_NAME}"

  if [[ -n "${CARGO_VERSION}" && "${VERSION}" != "${CARGO_VERSION}" ]]; then
    echo "warning: GDROX_VERSION (${VERSION}) differs from Cargo.toml workspace version (${CARGO_VERSION}); update Cargo.toml before tagging a release." >&2
  fi

  WORK_TMP="$(mktemp -d)"
  trap 'rm -rf "${WORK_TMP:-}"' EXIT

  # The OAuth client is compiled into the CLI; without it, in-app Google sign-in fails.
  if [[ -z "${GDROX_OAUTH_CLIENT_ID:-}" && -f "${ROOT_DIR}/.env.local" ]]; then
    echo "==> Loading OAuth client from .env.local"
    set -a
    # shellcheck disable=SC1091
    source "${ROOT_DIR}/.env.local"
    set +a
  fi
  if [[ -z "${GDROX_OAUTH_CLIENT_ID:-}" ]]; then
    echo "warning: no GDROX_OAUTH_CLIENT_ID (env or .env.local); in-app Google sign-in will not work. See docs/oauth-setup.md." >&2
  fi

  # One build number for the agent, the CLI and the app (#272): computed once here and passed to
  # cargo, so the bundled agent always reports the build the app's Info.plist says.
  local BUILD_STRING
  BUILD_STRING="$("${ROOT_DIR}/scripts/build-number.sh")"
  echo "==> Build ${BUILD_STRING}"

  local CARGO_FLAGS=()
  local SWIFT_CONFIG="debug"
  if [[ "${BUILD_PROFILE}" == "release" ]]; then
    CARGO_FLAGS+=(--release)
    SWIFT_CONFIG="release"
  fi
  local RUST_BIN_DIR="${ROOT_DIR}/target/${BUILD_PROFILE}"
  local SWIFT_BIN_DIR="${ROOT_DIR}/macos/.build/${SWIFT_CONFIG}"

  if [[ "${UNIVERSAL}" == "1" ]]; then
    # One build per chip, joined with lipo. Not `swift build --arch arm64 --arch x86_64`: that
    # needs the full Xcode, and the build guide only asks for the Command Line Tools.
    local arch triple swift_bin bin
    local UNIVERSAL_DIR="${WORK_TMP}/universal"
    mkdir -p "${UNIVERSAL_DIR}"
    for arch in arm64 x86_64; do
      triple="x86_64-apple-darwin"
      if [[ "${arch}" == "arm64" ]]; then triple="aarch64-apple-darwin"; fi
      echo "==> Building Rust binaries for ${arch} (${BUILD_PROFILE})..."
      (cd "${ROOT_DIR}" && rustup target add "${triple}" &&
        GDROX_BUILD_NUMBER="${BUILD_STRING}" cargo build ${CARGO_FLAGS[@]+"${CARGO_FLAGS[@]}"} --target "${triple}" -p gdrox-agent -p gdrox-cli)
      echo "==> Building Swift macOS targets for ${arch} (${BUILD_PROFILE})..."
      (cd "${ROOT_DIR}/macos" && swift build -c "${SWIFT_CONFIG}" --arch "${arch}")
      swift_bin="$(cd "${ROOT_DIR}/macos" && swift build -c "${SWIFT_CONFIG}" --arch "${arch}" --show-bin-path)"
      mkdir -p "${WORK_TMP}/${arch}"
      cp "${ROOT_DIR}/target/${triple}/${BUILD_PROFILE}/gdrox-agent" "${ROOT_DIR}/target/${triple}/${BUILD_PROFILE}/gdrox" \
        "${swift_bin}/GdroxApp" "${swift_bin}/GdroxSupervisor" "${WORK_TMP}/${arch}/"
    done
    for bin in gdrox-agent gdrox GdroxApp GdroxSupervisor; do
      lipo -create "${WORK_TMP}/arm64/${bin}" "${WORK_TMP}/x86_64/${bin}" -output "${UNIVERSAL_DIR}/${bin}"
    done
    # The resource bundles (texts, images) hold no code, so either chip's copy will do.
    for bin in "${swift_bin}"/GdroxMacOS_*.bundle; do
      if [[ -d "${bin}" ]]; then cp -R "${bin}" "${UNIVERSAL_DIR}/"; fi
    done
    RUST_BIN_DIR="${UNIVERSAL_DIR}"
    SWIFT_BIN_DIR="${UNIVERSAL_DIR}"
  else
    echo "==> Building Rust binaries (${BUILD_PROFILE})..."
    (cd "${ROOT_DIR}" && GDROX_BUILD_NUMBER="${BUILD_STRING}" cargo build ${CARGO_FLAGS[@]+"${CARGO_FLAGS[@]}"} -p gdrox-agent -p gdrox-cli)
    echo "==> Building Swift macOS targets (${BUILD_PROFILE})..."
    (cd "${ROOT_DIR}/macos" && swift build -c "${SWIFT_CONFIG}")
  fi

  echo "==> Assembling ${APP_BUNDLE}..."
  rm -rf "${APP_BUNDLE}"
  mkdir -p \
    "${APP_BUNDLE}/Contents/MacOS" \
    "${APP_BUNDLE}/Contents/Resources" \
    "${APP_BUNDLE}/Contents/Library/LaunchAgents"

  cp "${SWIFT_BIN_DIR}/GdroxApp" "${APP_BUNDLE}/Contents/MacOS/GdroxApp"
  cp "${SWIFT_BIN_DIR}/GdroxSupervisor" "${APP_BUNDLE}/Contents/MacOS/GdroxSupervisor"
  cp "${RUST_BIN_DIR}/gdrox-agent" "${APP_BUNDLE}/Contents/MacOS/gdrox-agent"
  cp "${RUST_BIN_DIR}/gdrox" "${APP_BUNDLE}/Contents/MacOS/gdrox"
  cp "${ROOT_DIR}/LICENSE" "${ROOT_DIR}/NOTICE" "${APP_BUNDLE}/Contents/Resources/"

  if [[ -d "${SWIFT_BIN_DIR}/GdroxMacOS_GdroxApp.bundle" ]]; then
    cp -R "${SWIFT_BIN_DIR}/GdroxMacOS_GdroxApp.bundle" "${APP_BUNDLE}/Contents/Resources/"
  fi
  if [[ -d "${SWIFT_BIN_DIR}/GdroxMacOS_GdroxIPC.bundle" ]]; then
    cp -R "${SWIFT_BIN_DIR}/GdroxMacOS_GdroxIPC.bundle" "${APP_BUNDLE}/Contents/Resources/"
  fi

  local EMBEDDED_APPEX=""
  if [[ -n "${GDROX_FINDERSYNC_APPEX:-}" ]]; then
    if [[ ! -d "${GDROX_FINDERSYNC_APPEX}" ]]; then
      echo "error: GDROX_FINDERSYNC_APPEX not found at '${GDROX_FINDERSYNC_APPEX}'" >&2
      return 1
    fi
    mkdir -p "${APP_BUNDLE}/Contents/PlugIns"
    EMBEDDED_APPEX="${APP_BUNDLE}/Contents/PlugIns/$(basename "${GDROX_FINDERSYNC_APPEX}")"
    cp -R "${GDROX_FINDERSYNC_APPEX}" "${EMBEDDED_APPEX}"
    if [[ -d "${SWIFT_BIN_DIR}/GdroxMacOS_GdroxIPC.bundle" ]]; then
      mkdir -p "${EMBEDDED_APPEX}/Contents/Resources"
      cp -R "${SWIFT_BIN_DIR}/GdroxMacOS_GdroxIPC.bundle" "${EMBEDDED_APPEX}/Contents/Resources/"
    fi
  fi

  if [[ "${UNIVERSAL}" == "1" ]]; then
    require_universal "${APP_BUNDLE}/Contents/MacOS"/* ${EMBEDDED_APPEX:+"${EMBEDDED_APPEX}/Contents/MacOS"/*}
  fi

  cp "${ROOT_DIR}/macos/Packaging/Info.plist" "${APP_BUNDLE}/Contents/Info.plist"
  cp "${ROOT_DIR}/macos/Packaging/AppIcon.icns" "${APP_BUNDLE}/Contents/Resources/AppIcon.icns"
  # Shown in the About tab (#235).
  cp "${ROOT_DIR}/NOTICE" "${ROOT_DIR}/TRADEMARKS.md" "${ROOT_DIR}/LICENSE" "${APP_BUNDLE}/Contents/Resources/"
  cp "${ROOT_DIR}/macos/Packaging/com.gdrox.supervisor.plist" \
     "${APP_BUNDLE}/Contents/Library/LaunchAgents/com.gdrox.supervisor.plist"

  # Stamp the version and build number into the app and the extension; macOS and Gatekeeper
  # compare CFBundleVersion, which used to stay at 1 (#197). It takes integers only, so it gets the
  # build number's integer part (139 for 139 or 139-dev.1a2b3c4); the full build goes in GdroxBuild,
  # which the app compares with the agent's (#272).
  local BUILD_NUMBER
  # BUILD_STRING already honours GDROX_BUILD_NUMBER; an override like 141-rc1 stamps 141.
  BUILD_NUMBER="${BUILD_STRING%%-*}"
  if [[ ! "${BUILD_NUMBER}" =~ ^[0-9]+(\.[0-9]+){0,2}$ || "${BUILD_NUMBER}" == "0" ]]; then
    BUILD_NUMBER="$(bundle_build_version "${VERSION}")" || return 1
  fi
  local plist
  for plist in "${APP_BUNDLE}/Contents/Info.plist" ${EMBEDDED_APPEX:+"${EMBEDDED_APPEX}/Contents/Info.plist"}; do
    /usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString ${VERSION}" "${plist}" >/dev/null
    /usr/libexec/PlistBuddy -c "Set :CFBundleVersion ${BUILD_NUMBER}" "${plist}" >/dev/null
  done
  /usr/libexec/PlistBuddy -c "Set :GdroxBuild ${BUILD_STRING}" "${APP_BUNDLE}/Contents/Info.plist" >/dev/null

  if [[ -n "${GDROX_CODESIGN_IDENTITY:-}" ]]; then
    local TEAM_ID="${GDROX_TEAM_ID:-}"
    if [[ -z "${TEAM_ID}" ]]; then
      if ! TEAM_ID="$(extract_team_id "${GDROX_CODESIGN_IDENTITY}")"; then
        echo "error: could not extract 10-char Apple Team ID from GDROX_CODESIGN_IDENTITY; set GDROX_TEAM_ID explicitly." >&2
        return 1
      fi
    fi

    local APP_ENTITLEMENTS="${WORK_TMP}/GdroxApp.entitlements"
    render_entitlements "${TEAM_ID}" "${ROOT_DIR}/macos/Packaging/GdroxApp.entitlements" "${APP_ENTITLEMENTS}"
    # Stamp the shared App Group ID so GdroxApp and GdroxFinderSync share UI preferences (#264).
    for plist in "${APP_BUNDLE}/Contents/Info.plist" ${EMBEDDED_APPEX:+"${EMBEDDED_APPEX}/Contents/Info.plist"}; do
      /usr/libexec/PlistBuddy -c "Delete :GdroxAppGroup" "${plist}" >/dev/null 2>&1 || true
      /usr/libexec/PlistBuddy -c "Add :GdroxAppGroup string ${TEAM_ID}.com.gdrox" "${plist}" >/dev/null
    done

    echo "==> Signing ${APP_BUNDLE} inside-out with Hardened Runtime ('${GDROX_CODESIGN_IDENTITY}', team '${TEAM_ID}')..."
    # Helpers carry the app's entitlements (network, app group): the agent and CLI reach Drive
    # and share the group container with the app (#197).
    codesign --force --options runtime --timestamp \
      --entitlements "${APP_ENTITLEMENTS}" \
      --sign "${GDROX_CODESIGN_IDENTITY}" \
      "${APP_BUNDLE}/Contents/MacOS/gdrox-agent" \
      "${APP_BUNDLE}/Contents/MacOS/gdrox" \
      "${APP_BUNDLE}/Contents/MacOS/GdroxSupervisor"

    if [[ -n "${EMBEDDED_APPEX}" ]]; then
      local APPEX_ENTITLEMENTS="${WORK_TMP}/GdroxFinderSync.entitlements"
      render_entitlements "${TEAM_ID}" "${ROOT_DIR}/macos/Packaging/GdroxFinderSync.entitlements" "${APPEX_ENTITLEMENTS}"
      codesign --force --options runtime --timestamp \
        --entitlements "${APPEX_ENTITLEMENTS}" \
        --sign "${GDROX_CODESIGN_IDENTITY}" \
        "${EMBEDDED_APPEX}"
    fi

    codesign --force --options runtime --timestamp \
      --entitlements "${APP_ENTITLEMENTS}" \
      --sign "${GDROX_CODESIGN_IDENTITY}" \
      "${APP_BUNDLE}"
    codesign --verify --deep --strict --verbose=2 "${APP_BUNDLE}"
  elif local_id="${GDROX_LOCAL_SIGN_IDENTITY:-Gdrox Local Signing}" &&
    grep -qF "\"${local_id}\"" <<<"$(security find-identity -p codesigning)"; then
    echo "==> Signing ${APP_BUNDLE} inside-out with local identity '${local_id}' (stable across rebuilds)..."
    # Fixed identifiers keep each binary's designated requirement, and so its Keychain access, stable.
    local bin
    for bin in gdrox-agent gdrox GdroxSupervisor; do
      codesign --force --identifier "com.gdrox.${bin}" --sign "${local_id}" \
        "${APP_BUNDLE}/Contents/MacOS/${bin}"
    done
    if [[ -n "${EMBEDDED_APPEX}" ]]; then
      codesign --force --sign "${local_id}" "${EMBEDDED_APPEX}"
    fi
    codesign --force --sign "${local_id}" "${APP_BUNDLE}"
    codesign --verify --deep --strict --verbose=2 "${APP_BUNDLE}"
  else
    echo "==> Ad-hoc signing ${APP_BUNDLE} inside-out (set GDROX_CODESIGN_IDENTITY for Developer ID,"
    echo "    or create a 'Gdrox Local Signing' identity so Keychain access survives rebuilds)..."
    codesign --force --sign - \
      "${APP_BUNDLE}/Contents/MacOS/gdrox-agent" \
      "${APP_BUNDLE}/Contents/MacOS/gdrox" \
      "${APP_BUNDLE}/Contents/MacOS/GdroxSupervisor"
    if [[ -n "${EMBEDDED_APPEX}" ]]; then
      codesign --force --sign - "${EMBEDDED_APPEX}"
    fi
    codesign --force --sign - "${APP_BUNDLE}"
    codesign --verify --deep --strict --verbose=2 "${APP_BUNDLE}"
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
    local DMG_PATH="${DIST_DIR}/Gdrox-${VERSION}-${ARCH}.dmg"
    echo "==> Creating ${DMG_PATH}..."
    rm -f "${DMG_PATH}"
    # hdiutil fails now and then with "Resource busy" while macOS scans the new files, mostly on
    # GitHub's runners, so try a few times before giving up.
    local attempt
    for attempt in 1 2 3 4 5; do
      hdiutil create -volname "Gdrox ${VERSION}" -srcfolder "${APP_BUNDLE}" -ov -format UDZO "${DMG_PATH}" && break
      if [[ "${attempt}" == "5" ]]; then
        echo "error: could not create ${DMG_PATH}" >&2
        return 1
      fi
      echo "==> hdiutil failed (attempt ${attempt} of 5); trying again in 10 s..."
      sleep 10
    done
    if [[ -n "${GDROX_CODESIGN_IDENTITY:-}" ]]; then
      codesign --force --timestamp --sign "${GDROX_CODESIGN_IDENTITY}" "${DMG_PATH}"
    fi
    if [[ -n "${GDROX_NOTARY_PROFILE:-}" ]]; then
      echo "==> Submitting ${DMG_PATH} for Apple notarization (profile '${GDROX_NOTARY_PROFILE}')..."
      xcrun notarytool submit "${DMG_PATH}" --keychain-profile "${GDROX_NOTARY_PROFILE}" --wait
      echo "==> Stapling notarization ticket to ${DMG_PATH}..."
      xcrun stapler staple "${DMG_PATH}"
      spctl --assess --type open --context context:primary-signature --verbose "${DMG_PATH}"
    fi
  fi

  local SHA256 RELEASE_BASE PUBLISHED_AT
  SHA256="$(shasum -a 256 "${ZIP_PATH}" | awk '{print $1}')"
  RELEASE_BASE="${GDROX_RELEASE_BASE_URL:-https://github.com/gdrox-app/Gdrox/releases/download/v${VERSION}}"
  PUBLISHED_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  cat > "${DIST_DIR}/update-manifest.json" <<EOF
{
  "version": "${VERSION}",
  "build": "${BUILD_STRING}",
  "download_url": "${RELEASE_BASE}/${ZIP_NAME}",
  "sha256": "${SHA256}",
  "published_at": "${PUBLISHED_AT}",
  "min_macos_version": "14.0",
  "release_notes": "Gdrox ${VERSION} for macOS (${ARCH})"
}
EOF

  # The app refuses a manifest without a valid signature, so a release must ship the .sig file.
  local SIGNING_KEY="${GDROX_UPDATE_SIGNING_KEY:-${HOME}/.gdrox/update-signing-key.pem}"
  rm -f "${DIST_DIR}/update-manifest.json.sig"
  if [[ -f "${SIGNING_KEY}" ]]; then
    echo "==> Signing update manifest with ${SIGNING_KEY}..."
    "${APP_BUNDLE}/Contents/MacOS/gdrox" update sign-manifest --key "${SIGNING_KEY}" \
      "${DIST_DIR}/update-manifest.json"
  elif [[ -n "${GDROX_CODESIGN_IDENTITY:-}" ]]; then
    echo "error: release builds need the update signing key (${SIGNING_KEY}); set GDROX_UPDATE_SIGNING_KEY." >&2
    exit 1
  else
    echo "warning: ${SIGNING_KEY} not found; update-manifest.json is unsigned and the app will reject it." >&2
  fi

  echo "==> Built ${APP_BUNDLE}"
  echo "==> Archive:  ${ZIP_PATH} (sha256: ${SHA256})"
  echo "==> Manifest: ${DIST_DIR}/update-manifest.json"
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
  main "$@"
fi
