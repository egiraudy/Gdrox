// Copyright 2026 The Gdrox Contributors
// SPDX-License-Identifier: Apache-2.0
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `scripts/release.sh` (#77), run against a throwaway repository with a local bare `origin`
//! and a stub `gh` that serves a fixed PR list and logs every other call.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/release.sh")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

const STUB_GH: &str = r#"#!/usr/bin/env bash
case "$1 $2" in
  "pr list") printf '5\tfeat: add thing (#1)\t\n6\tfix: broken (#2)\tbreaking,type:bug\n7\tdocs: words (#3)\t\n4\tfix: older (#4)\t\n8\tperf: not merged (#8)\t\n10\tperf: quicker (#10)\t\n12\tfix: landed meanwhile (#12)\t\n' ;;
  "issue create") echo "$*" >>"$GH_LOG"; echo "https://github.com/o/r/issues/99" ;;
  "release create") echo "$*" >>"$GH_LOG"; [[ ! -e "$GH_LOG.fail" ]] && touch "$GH_LOG.release" ;;
  "release view") [[ -e "$GH_LOG.release" ]] ;;
  *) echo "$*" >>"$GH_LOG" ;;
esac
"#;

struct Repo {
    tmp: tempfile::TempDir,
}

impl Repo {
    fn work(&self) -> PathBuf {
        self.tmp.path().join("work")
    }
    fn origin(&self) -> PathBuf {
        self.tmp.path().join("origin.git")
    }
    fn gh_log(&self) -> String {
        std::fs::read_to_string(self.tmp.path().join("gh.log")).unwrap_or_default()
    }
    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.work().join(file)).unwrap()
    }
    fn run(&self, args: &[&str]) -> Output {
        let bin = self.tmp.path().join("bin");
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        Command::new("bash")
            .arg(script())
            .args(args)
            .current_dir(self.work())
            .env("PATH", path)
            .env("GH_LOG", self.tmp.path().join("gh.log"))
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap()
    }
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "release.sh {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
    /// Merges a two-commit branch into main the way GitHub does, and pushes main.
    fn merge_pr(&self, n: u32) {
        let w = self.work();
        git(&w, &["checkout", "-q", "-b", &format!("pr{n}")]);
        for f in ["a", "b"] {
            std::fs::write(w.join(format!("{n}{f}")), "x").unwrap();
            git(&w, &["add", "."]);
            git(&w, &["commit", "-q", "-m", &format!("work {n}{f}")]);
        }
        git(&w, &["checkout", "-q", "main"]);
        let msg = format!("Merge pull request #{n} from o/pr{n}");
        git(
            &w,
            &["merge", "-q", "--no-ff", "-m", &msg, &format!("pr{n}")],
        );
        git(&w, &["push", "-q", "origin", "main"]);
    }
}

const PLIST: &str = "<dict>\n    <key>CFBundleShortVersionString</key>\n    <string>0.1.0</string>\n    <key>CFBundleVersion</key>\n    <string>1</string>\n</dict>\n";

/// main at 0.1.0 with PR 4 merged and tagged v0.1.0, then PRs 5, 6, 7 and 10 merged.
fn repo() -> Repo {
    let repo = Repo {
        tmp: tempfile::tempdir().unwrap(),
    };
    let bin = repo.tmp.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("gh"), STUB_GH).unwrap();
    std::fs::set_permissions(bin.join("gh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    git(repo.tmp.path(), &["init", "-q", "--bare", "origin.git"]);
    let w = repo.work();
    std::fs::create_dir_all(w.join("macos/Packaging")).unwrap();
    git(&w, &["init", "-q"]);
    std::fs::write(
        w.join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace.dependencies]\nserde = { version = \"0.1.0\" }\n",
    )
    .unwrap();
    std::fs::write(
        w.join("Cargo.lock"),
        "[[package]]\nname = \"gdrox-core\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"serde\"\nversion = \"0.1.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
    )
    .unwrap();
    std::fs::write(w.join("macos/Packaging/Info.plist"), PLIST).unwrap();
    std::fs::write(w.join("macos/Packaging/FinderSync-Info.plist"), PLIST).unwrap();
    git(&w, &["add", "."]);
    git(&w, &["commit", "-q", "-m", "init"]);
    git(
        &w,
        &["remote", "add", "origin", repo.origin().to_str().unwrap()],
    );
    git(&w, &["push", "-q", "-u", "origin", "main"]);
    repo.merge_pr(4);
    git(&w, &["tag", "v0.1.0"]);
    git(&w, &["push", "-q", "origin", "v0.1.0"]);
    for n in [5, 6, 7, 10] {
        repo.merge_pr(n);
    }
    repo
}

#[test]
fn dry_run_prints_the_plan_and_changes_nothing() {
    let r = repo();
    let head = git(&r.work(), &["rev-parse", "HEAD"]);
    let out = r.ok(&["--dry-run", "minor"]);
    assert!(out.contains("Branch: release/v0.2.0\n"), "{out}");
    assert!(out.contains("Version: 0.1.0 -> 0.2.0 "), "{out}");
    let entry = out.split("Changelog entry:\n").nth(1).unwrap();
    let body: Vec<&str> = entry.lines().skip(2).collect();
    assert_eq!(
        body,
        [
            "### Breaking",
            "",
            "- broken (#2)",
            "",
            "### New",
            "",
            "- add thing (#1)",
            "",
            "### Faster",
            "",
            "- quicker (#10)",
            "Dry run: nothing changed.",
        ],
        "{out}"
    );
    assert!(r.ok(&["--dry-run", "major"]).contains("0.1.0 -> 1.0.0 "));
    assert!(r.ok(&["--dry-run", "patch"]).contains("0.1.0 -> 0.1.1 "));
    assert_eq!(git(&r.work(), &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&r.work(), &["status", "--porcelain"]), "");
    assert_eq!(git(&r.work(), &["branch", "--list"]).lines().count(), 6);
    assert_eq!(r.gh_log(), "");
}

#[test]
fn release_opens_a_pr_and_finish_tags_the_merge_commit() {
    let r = repo();
    let w = r.work();
    r.ok(&["patch"]);

    assert_eq!(git(&w, &["branch", "--show-current"]), "release/v0.1.1");
    assert!(
        r.read("Cargo.toml")
            .contains("[workspace.package]\nversion = \"0.1.1\"\n")
    );
    assert!(
        r.read("Cargo.toml")
            .contains("serde = { version = \"0.1.0\" }")
    );
    let lock = r.read("Cargo.lock");
    assert!(
        lock.contains("name = \"gdrox-core\"\nversion = \"0.1.1\"\n"),
        "{lock}"
    );
    assert!(
        lock.contains("name = \"serde\"\nversion = \"0.1.0\"\n"),
        "{lock}"
    );
    for plist in ["Info.plist", "FinderSync-Info.plist"] {
        let p = r.read(&format!("macos/Packaging/{plist}"));
        assert!(
            p.contains(
                "<string>0.1.1</string>\n    <key>CFBundleVersion</key>\n    <string>1</string>"
            ),
            "{p}"
        );
    }
    let changelog = r.read("CHANGELOG.md");
    assert!(
        changelog.starts_with("# Changelog\n\n## Unreleased\n\n## v0.1.1 ("),
        "{changelog}"
    );
    assert_eq!(
        git(&w, &["log", "-1", "--format=%s"]),
        "chore: release v0.1.1 (#99)"
    );
    assert_eq!(
        git(&r.origin(), &["rev-parse", "release/v0.1.1"]),
        git(&w, &["rev-parse", "HEAD"])
    );
    let log = r.gh_log();
    assert!(log.contains("issue create --title Release v0.1.1"), "{log}");
    assert!(log.contains("pr create --base main --head release/v0.1.1 --title chore: release v0.1.1 (#99) --body Fixes #99"), "{log}");

    // The owner merges the PR; another PR lands after it at the same version.
    git(&w, &["checkout", "-q", "main"]);
    git(
        &w,
        &[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "Merge pull request #11 from o/release/v0.1.1",
            "release/v0.1.1",
        ],
    );
    let merge = git(&w, &["rev-parse", "HEAD"]);
    git(&w, &["push", "-q", "origin", "main"]);
    r.merge_pr(13);

    let dry = r.ok(&["--dry-run", "finish", "v0.1.1"]);
    assert!(
        dry.contains(&format!("Tag: v0.1.1 on {}", &merge[..7])),
        "{dry}"
    );
    assert!(
        git(&r.origin(), &["tag", "--list"])
            .lines()
            .all(|t| t != "v0.1.1")
    );

    r.ok(&["finish", "v0.1.1"]);
    assert_eq!(git(&r.origin(), &["rev-parse", "v0.1.1^{commit}"]), merge);
    let log = r.gh_log();
    let release = log
        .lines()
        .find(|l| l.starts_with("release create"))
        .unwrap_or_default();
    assert!(
        release.starts_with(
            "release create v0.1.1 --draft --verify-tag --title v0.1.1 --notes ### Breaking"
        ),
        "{log}"
    );
    assert!(log.contains("- quicker (#10)"), "{log}");

    // The next release only lists what merged after v0.1.1.
    let next = r.ok(&["--dry-run", "patch"]);
    assert!(next.contains("0.1.1 -> 0.1.2 "), "{next}");
    assert!(
        next.ends_with("- No user-facing changes.\nDry run: nothing changed.\n"),
        "{next}"
    );
}

#[test]
fn refuses_a_dirty_or_stale_checkout_and_an_unknown_release() {
    let r = repo();
    let w = r.work();
    std::fs::write(w.join("Cargo.toml"), "changed").unwrap();
    assert!(!r.run(&["--dry-run", "patch"]).status.success());
    git(&w, &["checkout", "-q", "--", "Cargo.toml"]);
    git(&w, &["checkout", "-q", "HEAD~1"]);
    assert!(!r.run(&["--dry-run", "patch"]).status.success());
    git(&w, &["checkout", "-q", "main"]);
    let out = r.run(&["finish", "v9.9.9"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no commit on origin/main has version 9.9.9")
    );
}

/// Merges `release/v0.1.1` the way GitHub does: the PR title is the merge commit's body.
fn merge_release(r: &Repo) -> String {
    let w = r.work();
    git(&w, &["checkout", "-q", "main"]);
    let subject = "Merge pull request #11 from o/release/v0.1.1";
    let body = "chore: release v0.1.1 (#99)";
    let branch = "release/v0.1.1";
    git(
        &w,
        &["merge", "-q", "--no-ff", "-m", subject, "-m", body, branch],
    );
    git(&w, &["push", "-q", "origin", "main"]);
    git(&w, &["rev-parse", "HEAD"])
}

#[test]
fn a_pr_merged_while_the_release_pr_is_open_is_in_the_next_entry() {
    let r = repo();
    r.ok(&["patch"]);
    git(&r.work(), &["checkout", "-q", "main"]);
    r.merge_pr(12);
    merge_release(&r);
    r.ok(&["finish", "v0.1.1"]);

    let next = r.ok(&["--dry-run", "patch"]);
    assert!(next.contains("- landed meanwhile (#12)"), "{next}");
    assert!(!next.contains("quicker"), "already in v0.1.1: {next}");
}

#[test]
fn the_unreleased_section_becomes_the_release_entry() {
    let r = repo();
    let w = r.work();
    std::fs::write(
        w.join("CHANGELOG.md"),
        "# Changelog\n\n## Unreleased\n\n### Fixed\n- hand-kept line (#50)\n\n## v0.1.0 (2026-01-01)\n\n- first\n",
    )
    .unwrap();
    git(&w, &["add", "."]);
    git(&w, &["commit", "-q", "-m", "docs: changelog"]);
    git(&w, &["push", "-q", "origin", "main"]);

    r.ok(&["patch"]);
    let changelog = r.read("CHANGELOG.md");
    assert!(
        changelog.starts_with("# Changelog\n\n## Unreleased\n\n## v0.1.1 ("),
        "{changelog}"
    );
    assert!(
        changelog.contains("### Fixed\n- hand-kept line (#50)"),
        "{changelog}"
    );
    assert_eq!(
        changelog.matches("hand-kept line").count(),
        1,
        "{changelog}"
    );
    assert!(
        changelog.contains("## v0.1.0 (2026-01-01)\n\n- first"),
        "{changelog}"
    );

    merge_release(&r);
    r.ok(&["finish", "v0.1.1"]);
    let log = r.gh_log();
    let notes = log.split("release create").nth(1).unwrap_or_default();
    assert!(
        notes.starts_with(
            " v0.1.1 --draft --verify-tag --title v0.1.1 --notes ### Fixed\n- hand-kept line (#50)"
        ),
        "{log}"
    );
    assert!(!notes.contains("Unreleased"), "{log}");
}

#[test]
fn changelog_files_are_grouped_into_the_entry_and_deleted() {
    let r = repo();
    let w = r.work();
    std::fs::create_dir(w.join("changelog.d")).unwrap();
    for (file, text) in [
        (
            "CHANGELOG.md",
            "# Changelog\n\n## Unreleased\n\n### Fixed\n- old line (#50)\n",
        ),
        ("changelog.d/README.md", "# Changelog entries\n"),
        ("changelog.d/51-a.md", "### Tooling\n- tool line (#51)\n"),
        // No trailing newline: it must not run into the next file.
        ("changelog.d/52-b.md", "### Fixed\n\n- new fix (#52)"),
        ("changelog.d/53-c.md", "### Tooling\n- other tool (#53)\n"),
    ] {
        std::fs::write(w.join(file), text).unwrap();
    }
    git(&w, &["add", "."]);
    git(&w, &["commit", "-q", "-m", "docs: changelog"]);
    git(&w, &["push", "-q", "origin", "main"]);

    let entry = "### Fixed\n- old line (#50)\n- new fix (#52)\n\n### Tooling\n- tool line (#51)\n- other tool (#53)\n";
    let dry = r.ok(&["--dry-run", "patch"]);
    assert!(dry.contains(entry), "{dry}");
    assert_eq!(git(&w, &["status", "--porcelain"]), "");

    r.ok(&["patch"]);
    let changelog = r.read("CHANGELOG.md");
    assert!(changelog.contains(entry), "{changelog}");
    assert_eq!(changelog.matches("old line").count(), 1, "{changelog}");
    assert_eq!(
        git(&w, &["ls-files", "changelog.d"]),
        "changelog.d/README.md"
    );
}

#[test]
fn a_changelog_file_without_a_heading_stops_the_release() {
    let r = repo();
    let w = r.work();
    std::fs::create_dir(w.join("changelog.d")).unwrap();
    std::fs::write(w.join("changelog.d/51-a.md"), "- no heading (#51)\n").unwrap();
    git(&w, &["add", "."]);
    git(&w, &["commit", "-q", "-m", "docs: changelog"]);
    git(&w, &["push", "-q", "origin", "main"]);

    let out = r.run(&["patch"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("changelog.d/51-a.md must start with"));
    assert_eq!(r.gh_log(), "");
}

#[test]
fn finish_can_be_rerun_after_the_github_release_fails() {
    let r = repo();
    r.ok(&["patch"]);
    let merge = merge_release(&r);
    let fail = r.tmp.path().join("gh.log.fail");
    std::fs::write(&fail, "").unwrap();
    assert!(!r.run(&["finish", "v0.1.1"]).status.success());
    assert_eq!(git(&r.origin(), &["rev-parse", "v0.1.1^{commit}"]), merge);

    std::fs::remove_file(&fail).unwrap();
    r.ok(&["finish", "v0.1.1"]);
    assert_eq!(r.gh_log().matches("release create v0.1.1").count(), 2);

    // GitHub accepts a second draft for a tag, so a release that exists is left alone.
    let again = r.ok(&["finish", "v0.1.1"]);
    assert!(again.contains("Release v0.1.1 already exists"), "{again}");
    assert_eq!(r.gh_log().matches("release create v0.1.1").count(), 2);

    // A tag on any other commit is never reused.
    git(&r.work(), &["tag", "-f", "v0.1.1", "HEAD~1"]);
    let out = r.run(&["finish", "v0.1.1"]);
    assert!(!out.status.success());
    assert_eq!(r.gh_log().matches("release create v0.1.1").count(), 2);
}

#[test]
fn a_rerun_after_a_failed_push_files_no_second_issue() {
    let r = repo();
    let hook = r.origin().join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!r.run(&["patch"]).status.success());
    std::fs::remove_file(&hook).unwrap();
    git(&r.work(), &["checkout", "-q", "main"]);

    let out = r.run(&["patch"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("release/v0.1.1 already exists here"), "{err}");
    assert_eq!(r.gh_log().matches("issue create").count(), 1);
}

#[test]
fn dry_run_in_the_wrong_place_is_refused() {
    let r = repo();
    for args in [
        &["minor", "--dry-run"][..],
        &["finish", "v0.1.0", "--dry-run"],
    ] {
        let out = r.run(args);
        assert!(!out.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("usage:"),
            "{args:?}"
        );
    }
    assert_eq!(r.gh_log(), "");
    assert_eq!(git(&r.work(), &["branch", "--show-current"]), "main");
}
