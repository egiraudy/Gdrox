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

//! `scripts/build-number.sh` (#272), run against throwaway git repositories.

use std::path::{Path, PathBuf};
use std::process::Command;

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/build-number.sh")
}

fn build_number(dir: &Path, override_env: Option<&str>) -> String {
    let mut cmd = Command::new("bash");
    cmd.arg(script()).arg(dir).env_remove("GDROX_BUILD_NUMBER");
    if let Some(v) = override_env {
        cmd.env("GDROX_BUILD_NUMBER", v);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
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

fn commit(dir: &Path, file: &str) {
    std::fs::write(dir.join(file), file).unwrap();
    git(dir, &["add", file]);
    git(dir, &["commit", "-q", "-m", file]);
}

/// A repo whose `main` has two commits, then one merged PR of two commits: count 3.
fn repo_with_one_merged_pr() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    git(d, &["init", "-q"]);
    commit(d, "a");
    commit(d, "b");
    git(d, &["checkout", "-q", "-b", "pr"]);
    commit(d, "c");
    commit(d, "d");
    git(d, &["checkout", "-q", "main"]);
    git(d, &["merge", "-q", "--no-ff", "-m", "merge pr", "pr"]);
    tmp
}

#[test]
fn a_main_build_counts_merges_not_the_commits_inside_them() {
    let tmp = repo_with_one_merged_pr();
    assert_eq!(build_number(tmp.path(), None), "3");
}

#[test]
fn an_older_main_commit_keeps_its_number() {
    let tmp = repo_with_one_merged_pr();
    git(tmp.path(), &["checkout", "-q", "main~1"]);
    assert_eq!(build_number(tmp.path(), None), "2");
}

#[test]
fn a_branch_build_is_a_dev_build_of_where_it_left_main() {
    let tmp = repo_with_one_merged_pr();
    let d = tmp.path();
    git(d, &["checkout", "-q", "-b", "feature"]);
    commit(d, "e");
    let sha = git(d, &["rev-parse", "--short=7", "HEAD"]);
    assert_eq!(build_number(d, None), format!("3-dev.{sha}"));
    // A commit merged into main through a PR is not on main's first-parent line either.
    git(d, &["checkout", "-q", "main^2"]);
    let sha = git(d, &["rev-parse", "--short=7", "HEAD"]);
    assert_eq!(build_number(d, None), format!("2-dev.{sha}"));
}

#[test]
fn local_changes_make_a_dev_build_but_untracked_files_do_not() {
    let tmp = repo_with_one_merged_pr();
    let d = tmp.path();
    std::fs::write(d.join("untracked"), "x").unwrap();
    assert_eq!(build_number(d, None), "3");
    std::fs::write(d.join("a"), "edited").unwrap();
    let sha = git(d, &["rev-parse", "--short=7", "HEAD"]);
    assert_eq!(build_number(d, None), format!("3-dev.{sha}"));
}

#[test]
fn origin_main_wins_over_a_local_main() {
    let tmp = repo_with_one_merged_pr();
    let d = tmp.path();
    // origin/main is one merge behind the local main: a build of local main is a dev build.
    git(d, &["update-ref", "refs/remotes/origin/main", "main~1"]);
    let sha = git(d, &["rev-parse", "--short=7", "HEAD"]);
    assert_eq!(build_number(d, None), format!("2-dev.{sha}"));
}

#[test]
fn no_main_no_git_and_the_override() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    assert_eq!(build_number(d, None), "0-unknown");
    git(d, &["init", "-q", "-b", "trunk"]);
    commit(d, "a");
    let sha = git(d, &["rev-parse", "--short=7", "HEAD"]);
    assert_eq!(build_number(d, None), format!("0-dev.{sha}"));
    assert_eq!(build_number(d, Some("1.2.3")), "1.2.3");
}

#[test]
fn the_compiled_build_matches_the_script_format() {
    let b = gdrox_ipc::BUILD;
    let (num, rest) = b.split_once('-').map_or((b, None), |(n, r)| (n, Some(r)));
    assert!(num.parse::<u64>().is_ok(), "{b}");
    assert!(
        rest.is_none_or(|r| r == "unknown" || r.starts_with("dev.")),
        "{b}"
    );
    assert_eq!(
        gdrox_ipc::VERSION_LINE,
        format!("{} (build {b})", gdrox_ipc::VERSION)
    );
}

#[test]
fn a_status_from_an_older_agent_has_no_version() {
    let json = serde_json::json!({
        "profile_id": "p", "account_email": null, "sync_root": null, "sync_mode": "ReadOnly",
        "paused": false, "last_sync_pst": null,
        "queue": gdrox_core::QueueSnapshot::default(),
        "open_conflicts": 0, "held_count": 0, "pending_safety_holds": 0
    });
    let st: gdrox_ipc::ProfileStatusDto = serde_json::from_value(json).unwrap();
    assert_eq!(st.agent_version, None);
    assert_eq!(st.agent_build, None);
}
