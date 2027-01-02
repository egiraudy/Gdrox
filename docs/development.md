# Gdrox Development & CLI Workflow

Developer reference for running Gdrox from source, exercising CLI/IPC commands across Phases 0–5, running tests/linters, and producing signed/notarized macOS release builds.

To build and install `Gdrox.app` step by step, start with [Build and Run Gdrox on Your Mac](build-from-source.md); this page assumes that setup.

See also: [oauth-setup.md](oauth-setup.md), [specs/Gdrox architecture.md](../specs/Gdrox%20architecture.md), and [specs/Gdrox user stories.md](../specs/Gdrox%20user%20stories.md).

---

## 1. One-Time Dev Setup & Authentication

1. Place your Desktop OAuth credentials in a git-ignored `.env.local` (see [oauth-setup.md](oauth-setup.md)). End users running built binaries never visit Google Cloud Console.
2. Sign in via **one-click browser OAuth** (PKCE + loopback) **or** a **Google Cloud Service Account JSON key** (credentials stored per profile in macOS Keychain):
   ```zsh
   # Option 1: Browser OAuth 2.0 (PKCE)
   cargo run -p gdrox-cli -- auth login --profile personal

   # Option 2: Google Cloud Service Account JSON key (headless RS256 JWT; optional Workspace --subject)
   cargo run -p gdrox-cli -- auth login --profile work \
     --service-account-key /path/to/service-account.json \
     [--subject user@company.com]
   ```
3. Inspect Drive folders, configure a local APFS directory (may be non-empty), review the dry-run report (zero writes), and approve Read-Only mirroring:
   ```zsh
   cargo run -p gdrox-cli -- folders --profile personal --tree
   cargo run -p gdrox-cli -- config --profile personal --root ~/GdroxTest --include <FOLDER_ID> \
     --pause-on-metered true --download-limit-kbps 4096 --upload-limit-kbps 2048
   cargo run -p gdrox-cli -- report --profile personal
   cargo run -p gdrox-cli -- approve --profile personal
   ```

---

## 2. Bidirectional Write Mode, Conflicts & Sync Controls

Opt in to bidirectional sync (uploads, moves/renames, macOS `.pages`/`.key`/`.numbers` packages, and 30 s grace-period Safety-Gated Drive Trash):

```zsh
cargo run -p gdrox-cli -- mode write --profile personal
cargo run -p gdrox-cli -- sync --profile personal
cargo run -p gdrox-cli -- --debug sync --profile personal   # logs Drive API calls & timings in configured timezone

# Inspect queue, 45-day journal, and pause/resume
cargo run -p gdrox-cli -- queue --profile personal
cargo run -p gdrox-cli -- log --profile personal --days 45
cargo run -p gdrox-cli -- pause --profile personal
cargo run -p gdrox-cli -- resume --profile personal

# Review & resolve conflicts (keep-both, keep-remote, keep-local, delete-again)
cargo run -p gdrox-cli -- conflicts list --profile personal
cargo run -p gdrox-cli -- conflicts resolve <ID> --resolution keep-local --profile personal
```

---

## 3. Selective Sync, 30-Day Holding Area, Safety Gate & Workspace Export

When `gdrox-agent` is running, mutating CLI commands forward over IPC automatically (falling back to `ProfileLock` only when offline):

```zsh
# Selective sync at any folder or subdirectory level
cargo run -p gdrox-cli -- folders --profile personal --sizes
cargo run -p gdrox-cli -- select include <FOLDER> --apply --profile personal
cargo run -p gdrox-cli -- select exclude <FOLDER> --profile personal
cargo run -p gdrox-cli -- select detach <FOLDER> --profile personal
cargo run -p gdrox-cli -- select inherit <FOLDER> --profile personal

# 30-day Local Holding area (restore or confirmation-gated permanent delete)
cargo run -p gdrox-cli -- holding list --profile personal
cargo run -p gdrox-cli -- holding restore <ID> --profile personal
cargo run -p gdrox-cli -- holding delete <ID> --profile personal --yes

# Bidirectional Safety Gate (Mac -> Drive Trash, Drive -> Local Holding, Ransomware Guard)
cargo run -p gdrox-cli -- safety list --profile personal
cargo run -p gdrox-cli -- safety approve <ID> --profile personal
cargo run -p gdrox-cli -- safety restore <ID> --profile personal

# On-demand Google Workspace offline export (PDF, DOCX, XLSX, PPTX)
cargo run -p gdrox-cli -- export <DOC_FILE_ID> --format pdf --out ~/Desktop/copy.pdf --profile personal
```

---

## 4. Google Shared Drives & Signed Auto-Updates

Shared Drives use isolated per-drive change feeds and cursors, default to **Excluded** on discovery, poll quiet drives less often (every 5 min vs 30 s when active), and quarantine local copies if access is revoked:

```zsh
cargo run -p gdrox-cli -- drives list --profile personal
cargo run -p gdrox-cli -- drives enable <SHARED_DRIVE_ID> --profile personal
cargo run -p gdrox-cli -- drives poll <SHARED_DRIVE_ID> --profile personal
cargo run -p gdrox-cli -- drives disable <SHARED_DRIVE_ID> --profile personal

# Check the signed HTTPS release manifest (Ed25519 signature, SemVer and SHA-256 validation)
cargo run -p gdrox-cli -- update check
```

Each release publishes `update-manifest.json` and `update-manifest.json.sig`, a base64 Ed25519 signature over the manifest's exact bytes. The app and `gdrox update check` refuse any manifest whose signature doesn't verify against the public key built into Gdrox (`UPDATE_SIGNING_PUBLIC_KEY_B64` in `crates/gdrox-core/src/updater.rs` and `UpdateManifestValidator.signingPublicKeyBase64` in the macOS app; keep both in sync).

The private key lives at `~/.gdrox/update-signing-key.pem` (override with `GDROX_UPDATE_SIGNING_KEY`). Keep a backup, for example in a password manager: without it, installed apps can't verify new releases. To rotate it, generate a new key with OpenSSL 3 (macOS's built-in LibreSSL can't make Ed25519 keys), then update both public key constants:

```zsh
openssl genpkey -algorithm ed25519 -out ~/.gdrox/update-signing-key.pem && chmod 600 ~/.gdrox/update-signing-key.pem
openssl pkey -in ~/.gdrox/update-signing-key.pem -pubout -outform DER | tail -c 32 | base64
```

---

## 5. Running the Background Agent & SwiftUI App Directly

```zsh
# Terminal 1: per-profile daemon (FSEvents, NSFileCoordinator, NWPathMonitor, IOKit power, Unix IPC)
cargo run -p gdrox-agent -- --profile personal --debug

# Terminal 2: IPC inspection or SwiftUI Menu Bar & Dashboard app
cargo run -p gdrox-cli -- daemon status --profile personal
cargo run -p gdrox-cli -- daemon sync-now --profile personal
cargo run -p gdrox-cli -- daemon stop --profile personal

cd macos && swift run GdroxApp
```

---

## 6. Debug & Signed/Notarized Release Packaging

Fast incremental debug `.app` bundle:

```zsh
BUILD_PROFILE=debug ./scripts/build-macos-app.sh
```

Developer ID signed, Apple notarized release with `.dmg`, SHA-256 `dist/update-manifest.json` and its Ed25519 signature `dist/update-manifest.json.sig` (the build fails if the signing key is missing):

```zsh
set -a && source .env.local && set +a
GDROX_VERSION=0.1.0 \
GDROX_CODESIGN_IDENTITY="Developer ID Application: Your Name (TEAMID)" \
GDROX_NOTARY_PROFILE="gdrox-notary" \
GDROX_CREATE_DMG=1 \
./scripts/build-macos-app.sh
```

**Universal app (#513).** Signed builds contain every executable for both Apple silicon and Intel, so one download, and one update manifest, suits every Mac; files are named `Gdrox-<version>-universal`. The script builds once per chip, joins the results with `lipo`, and fails if any executable lacks a chip. Other builds are only for the Mac they run on, which is faster; set `GDROX_UNIVERSAL=1` or `0` to choose (any other value is refused).

Intel Macs are supported for as long as they can be tested: CI runs the macOS checks on an Intel runner (`check-macos-intel`), and GitHub plans to retire those runners. Rust also no longer guarantees its own tests on Intel macOS (Tier 2 since 1.90). When Intel support has to end, the release notes will say so at least one release ahead.

**Build numbers (#272).** Every build carries a build number from `scripts/build-number.sh`, the one source for the agent, the CLI and the app:

- **A clean checkout of a commit on `main`:** the count of `main`'s first-parent commits, for example `140`. Every merged PR adds one, and every checkout of the same commit gets the same number.
- **Anything else** (a branch, or local changes to tracked files): `<n>-dev.<short-sha>`, where `<n>` is the newest `main` commit the build contains. A branch build never claims a number a later `main` build will use.
- **No `main` ref, or a shallow clone:** `0-dev.<short-sha>`. **Not a git checkout:** `0-unknown`.
- **`GDROX_BUILD_NUMBER`,** when set, is used as is (release builds).

`gdrox --version` and `gdrox-agent --version` print `0.1.0 (build 140)`. `build-macos-app.sh` computes the number once and passes it to `cargo build`, so the bundled agent always reports the build in the app's `Info.plist`. It puts the full string in `GdroxBuild` and its integer part in `CFBundleVersion` (macOS takes integers only), and adds `build` to `update-manifest.json`. The app shows a **Restart agent** banner when the connected agent reports another build. A plain `cargo build` refreshes the number when `HEAD`, `main` or the git index moves; local edits that aren't staged yet only show once the index changes.

**Releases (#77).** `main` is protected, so a release is a pull request plus a tag on its merge commit, made by `scripts/release.sh`. Add `--dry-run` to either step to print what it would do and change nothing.

1. From a clean checkout of an up-to-date `main`, run `scripts/release.sh minor` (or `major` or `patch`). It files a `Release vX.Y.Z` issue, makes the branch `release/vX.Y.Z`, and bumps the workspace version in `Cargo.toml` and `Cargo.lock` and `CFBundleShortVersionString` in both `Info.plist` files. It then adds a `CHANGELOG.md` entry and opens the PR `chore: release vX.Y.Z (#N)`. The entry is built from the files in [`changelog.d/`](../changelog.d/README.md), which it deletes, and anything under *Unreleased*, grouped by heading. If both are empty, it is built from the titles of the PRs merged since the last release was cut (its version-bump commit, so a PR merged while a release PR is open is listed in the next release): `feat` goes under New, `fix` under Fixed, `perf` under Faster, and PRs labeled `breaking` go under Breaking, on top.
2. The PR goes through CI, a review and the owner's merge like any other. The script never merges.
3. After the merge, run `scripts/release.sh finish vX.Y.Z`. It tags the merge commit on `origin/main` with `vX.Y.Z`, pushes the tag, and creates a **draft** GitHub release with the changelog entry as its notes. A build of that commit gets a plain build number. If it stops halfway, run it again.

4. The tag starts the `Release` workflow (`.github/workflows/release.yml`, #345). Approve its `publish` job in the `release` environment. It builds, signs and notarizes the app, checks the result, and uploads the `.zip`, `.dmg`, `update-manifest.json` and `update-manifest.json.sig` to the draft.
5. Download the draft's files, test them on a Mac, then publish the draft. Until then nobody is offered the update: the app reads `releases/latest`, which leaves drafts out.

If the workflow fails on a missing secret or setting, or on a runner or Apple outage, fix that and rerun it; it replaces files in a draft, never in a published release. A rerun uses the tagged commit, and the tag cannot move, so a fix to the workflow or the code needs a new patch version. It refuses an app that isn't universal, so no release can ship before #513.

A PR that touches the packaging runs the workflow's `package` job instead: the same build, unsigned and without any secret.

**Release environment (owner, once).** The secrets sign what people install, so set up the protection first and add the secrets last:

1. In the repository's **Settings → Environments**, create `release`. Turn on **Required reviewers** with the owner, turn off administrator bypass, and under **Deployment branches and tags** allow only tags matching `v*`.
2. In **Settings → Rules**, add a tag ruleset for `v*` that blocks updating and deleting tags.
3. Add these as secrets of the `release` **environment**, never of the repository, where any workflow run could read them:

| Secret | What it is |
| --- | --- |
| `DEVELOPER_ID_P12_BASE64` | The Developer ID Application certificate with its private key, exported from Keychain Access as `.p12`, then `base64 -i cert.p12` |
| `DEVELOPER_ID_P12_PASSWORD` | The password chosen for that export |
| `NOTARY_KEY_P8` | The text of an App Store Connect **team** API key file (`.p8`); individual keys don't work with `notarytool` |
| `NOTARY_KEY_ID`, `NOTARY_ISSUER_ID` | That key's ID, and the issuer ID shown above the key list |
| `UPDATE_SIGNING_KEY_PEM` | The text of `~/.gdrox/update-signing-key.pem` |
| `GDROX_OAUTH_CLIENT_ID`, `GDROX_OAUTH_CLIENT_SECRET` | The Desktop OAuth client ([OAuth setup](oauth-setup.md)) |

Never paste these values into an issue, a PR or a chat with an agent.

---

## 7. Testing & Verification

```zsh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cd macos && swift test
plutil -lint macos/Packaging/*.plist macos/Packaging/*.entitlements
```

`swift test` needs XCTest and Swift Testing, which ship with Xcode. On a Mac with only the Command Line Tools, point it at their copies:

```zsh
F=/Library/Developer/CommandLineTools/Library/Developer/Frameworks
L=/Library/Developer/CommandLineTools/Library/Developer/usr/lib
cd macos && swift test -Xswiftc -F -Xswiftc "$F" -Xlinker -rpath -Xlinker "$F" -Xlinker -rpath -Xlinker "$L"
```

In a restricted sandbox (some coding agents run in one), add `--offline` to the `cargo` commands when the dependencies are already downloaded, and run the Swift tests from the repo root with their caches in `/tmp`:

```zsh
TMPDIR=/tmp CLANG_MODULE_CACHE_PATH=/tmp/swift-module-cache \
  swift test --package-path macos --disable-sandbox --scratch-path /tmp/gdrox-swift-build
```

### Workflow and shell script lint

CI (`check-portable`) runs [actionlint](https://github.com/rhysd/actionlint) on `.github/workflows/` and [ShellCheck](https://www.shellcheck.net/) on `scripts/**/*.sh`. Install the versions pinned in `.github/workflows/ci.yml` (actionlint 1.7.12, ShellCheck 0.12.0) from their GitHub releases, put both on your `PATH`, and run:

```zsh
actionlint    # also runs ShellCheck on every `run:` block, when shellcheck is on PATH
git ls-files -z 'scripts/*.sh' | xargs -0 shellcheck
```

Fix a finding, or disable its rule on the line with a reason: `# shellcheck disable=SC2016 # why`.

### Wire fixtures (Rust and Swift IPC)

`macos/Tests/GdroxIPCTests/Fixtures/` holds the JSON that `gdrox-ipc` writes for every request and response. `cargo test -p gdrox-ipc` fails when a fixture is missing, stale or has no message behind it, and the Swift tests decode them. After a protocol change, regenerate the fixtures and run the Swift tests:

```zsh
GDROX_UPDATE_FIXTURES=1 cargo test -p gdrox-ipc --test wire_fixtures
cd macos && swift test
```

A new `Request` or `Response` variant needs an entry in `crates/gdrox-ipc/tests/wire_fixtures.rs`; the test does not compile without one.

### Fake Drive override (tests only)

Building with `--features test-endpoints` (`gdrox-drive`, or `gdrox-agent` which forwards it) sends all Drive, upload and token requests to the loopback URL in `GDROX_TEST_DRIVE_BASE_URL`, for example `http://127.0.0.1:8099`. Only `127.0.0.1` and `localhost` over plain `http` are accepted. Without the feature the variable is never read. `cargo test -p gdrox-drive --features test-endpoints` runs the check against a local listener.

### Killing the real agent (tests only)

`crates/gdrox-agent/tests/kill_restart.rs` (macOS only) starts the real `gdrox-agent` against the local fake Drive, kills it with `SIGKILL` at random moments, restarts it, and checks that nothing is lost or deleted (#425). It uses a throwaway `HOME` under `/tmp`, a throwaway profile and a fake token kept in a file (`GDROX_TEST_SECRET_DIR`, which the `test-endpoints` build reads instead of the Keychain), so it never touches a real account, profile or the Keychain.

```bash
cargo test -p gdrox-agent --features test-endpoints --test kill_restart -- --nocapture
GDROX_KILL_SEED=7 GDROX_KILL_ROUNDS=40 cargo test -p gdrox-agent --features test-endpoints --test kill_restart -- --nocapture
```

A failure prints the seed, the operation trace and the agent log. The agent runs in real time, so the same seed gives the same workload but not exactly the same kill moments.

### Randomized invariant test

`crates/gdrox-sim/tests/randomized_invariants.rs` builds a random sequence from a seed (local create, edit, rename and delete; Drive create, edit, rename and trash; sync cycles; crashes at the named crash points, with restarts and power cuts) and checks three invariants after every cycle: no file body is lost, no purge runs without the Safety Gate, and a sync never trashes a Drive file the sequence did not delete. `cargo test --workspace` runs seeds 0 to 199 in a few seconds. A failure prints its seed, the operation trace and the replay command. To go further:

```zsh
# Replay one seed and print its trace
GDROX_SIM_SEED=29 cargo test -p gdrox-sim --test randomized_invariants -- --nocapture

# Run seeds 0..5000 for a longer local hunt
GDROX_SIM_SEEDS=5000 cargo test -p gdrox-sim --test randomized_invariants --release
```

A seed that finds a real bug gets its own `type:bug` ticket, and stays failing until the fix lands; do not weaken a check or skip a seed.

### Dependency and test-quality checks

`.cargo/config.toml` makes Cargo skip releases published in the last 3 days, a guard against supply-chain attacks (versions already in `Cargo.lock` stay). To take a newer one on purpose, such as a security fix, run `cargo update` with `CARGO_REGISTRY_GLOBAL_MIN_PUBLISH_AGE="0 days"`.

Install once with `cargo install --locked cargo-deny cargo-mutants`.

```zsh
# Known vulnerabilities, unmaintained or yanked crates, licenses, sources (deny.toml)
cargo deny check

# Mutation testing: changes gdrox-core's code one small edit at a time and reports each edit
# no test notices. Runs the core and simulator tests (.cargo/mutants.toml); a full run takes
# hours, so narrow it while working, e.g. to one file or to your branch's changes:
cargo mutants -p gdrox-core -j 4 --file crates/gdrox-core/src/safety.rs
git diff main > /tmp/branch.diff && cargo mutants -p gdrox-core --in-diff /tmp/branch.diff
```

Results land in `mutants.out/` (`missed.txt` lists the edits no test caught).

## 8. Tickets, pull requests and CI

Issues and pull requests follow [the ticket workflow](ticket-workflow.md): every issue carries a `type:`, `status:`, `lane:` and `area:` label (plus `sev:` for bugs), and every PR uses the template in `.github/pull_request_template.md` (`Fixes #N`, a `Specs:` line, and a test that fails without the fix for bug fixes). `scripts/labels.sh` creates or updates the labels and is safe to rerun. CI (`.github/workflows/ci.yml`) runs on every PR and every push to `main`, with the Rust version pinned in `rust-toolchain.toml`. CodeQL (`.github/workflows/codeql.yml`) also runs static security scanning for GitHub Actions and Rust on every PR and push to `main`. On a PR that changes only `docs/`, `specs/` or root `*.md` files (not `AGENTS.md`, `CLAUDE.md` or `TRADEMARKS.md`), the jobs of both workflows report success without building, testing or scanning (`scripts/code-changed.sh`); only the project config test (`scripts/tests/config.test.sh`) still runs.
