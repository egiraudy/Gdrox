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

//! #425: a real `gdrox-agent` is killed with `SIGKILL` at random moments while it syncs a
//! workload of new files, renames, edits and Drive-side files, and restarted each time.
//! Afterwards nothing is lost, nothing was deleted, and both sides agree.
//!
//! Safety: the agent runs with a throwaway `HOME` in `/tmp`, a throwaway profile, and Drive
//! traffic sent to the local fake Drive through the `test-endpoints` feature (#473, #474). It
//! never sees a real account or a real profile. Its fake token sits in a file under that `HOME`,
//! read through the test-only secret store (`GDROX_TEST_SECRET_DIR`), so the Keychain is untouched.
//!
//! Run (macOS only, the agent builds nowhere else):
//!
//! - `cargo test -p gdrox-agent --features test-endpoints --test kill_restart -- --nocapture`
//! - `GDROX_KILL_SEED=<n>` replays one seed; `GDROX_KILL_ROUNDS=<n>` sets the kills (default 24).
//!
//! A failure prints the seed, the replay command, the operation trace and the agent log.
#![cfg(all(target_os = "macos", feature = "test-endpoints"))]

#[allow(dead_code)]
#[path = "../../gdrox-drive/tests/support/fake_drive.rs"]
mod fake_drive;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fake_drive::{ACCESS_TOKEN, FakeDrive, FakeItem, ROOT_ID};
use gdrox_core::{AccountId, ProfileConfig, ProfileId, ProfileSyncMode};
use gdrox_drive::oauth::SECRET_KEY_OAUTH_TOKENS;
use gdrox_drive::{OAuthTokens, TEST_BASE_URL_ENV};
use gdrox_platform_macos::ProfileStore;
use jiff::{SignedDuration, Timestamp};

const DEFAULT_SEED: u64 = 425;
const DEFAULT_ROUNDS: usize = 24;
const SETTLE_TIMEOUT: Duration = Duration::from_secs(120);
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";

/// splitmix64: small, fast, and the same on every platform.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Writes the fake token where the test-only secret store (`GDROX_TEST_SECRET_DIR`, #425)
/// looks for it, under the throwaway `HOME`. The real Keychain is never used.
fn add_fake_secret(secrets: &Path, profile: &ProfileId) {
    let tokens = OAuthTokens {
        client_id: "fake-client.test".into(),
        client_secret: None,
        refresh_token: "fake-refresh-token".into(),
        access_token: ACCESS_TOKEN.into(),
        expires_at: Timestamp::now()
            .checked_add(SignedDuration::from_hours(24 * 365))
            .unwrap(),
        scope: None,
    };
    let dir = secrets.join(format!("com.gdrox.profile.{}", profile.as_str()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(SECRET_KEY_OAUTH_TOKENS),
        serde_json::to_string(&tokens).unwrap(),
    )
    .unwrap();
}

/// A running agent, killed with `SIGKILL` when dropped so a failed run leaves nothing behind.
struct Agent(Child);

impl Agent {
    fn kill(mut self) {
        self.0.kill().ok(); // SIGKILL
        self.0.wait().ok();
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

struct Harness {
    seed: u64,
    rng: Rng,
    home: PathBuf,
    root: PathBuf,
    profile: ProfileId,
    drive: FakeDrive,
    log_path: PathBuf,
    secrets: PathBuf,
    trace: Vec<String>,
    /// What the sync folder should hold once everything settles: relative path to body.
    expected: BTreeMap<String, Vec<u8>>,
    /// Drive ID that a renamed file must keep, by its new relative path.
    renamed_ids: BTreeMap<String, String>,
    counter: usize,
    /// Every body this run has written, to tell a duplicate from a corrupted file.
    written: BTreeSet<Vec<u8>>,
    /// `None` with `GDROX_KILL_KEEP_HOME` set: the throwaway HOME stays for a post-mortem.
    _tmp: Option<tempfile::TempDir>,
}

impl Harness {
    fn new(seed: u64) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("gk")
            .tempdir_in("/tmp")
            .expect("temp HOME under /tmp (kept short for the socket path)");
        let home = tmp.path().canonicalize().unwrap();
        let keep = std::env::var_os("GDROX_KILL_KEEP_HOME").is_some();
        let tmp = if keep {
            println!("keeping the throwaway HOME: {}", home.display());
            let _ = tmp.keep();
            None
        } else {
            Some(tmp)
        };
        let root = home.join("sync");
        fs::create_dir_all(&root).unwrap();
        // Unique per run, so two runs never share a Keychain item; at most 16 characters.
        let unique = (std::process::id() as u64) ^ (Timestamp::now().as_millisecond() as u64);
        let profile = ProfileId::new(format!("kt{:08x}", unique & 0xffff_ffff)).unwrap();
        let store = ProfileStore::in_dir(
            home.join("Library")
                .join("Application Support")
                .join("Gdrox")
                .join("profiles"),
        );
        let mut cfg = ProfileConfig::new(profile.clone());
        cfg.sync_root = Some(root.clone());
        cfg.sync_mode = ProfileSyncMode::ReadWrite;
        cfg.account_id = Some(AccountId("acct-kill-test".into()));
        cfg.account_email = Some(fake_drive::EMAIL.into());
        store.save(&cfg).unwrap();
        let secrets = home.join("secrets");
        add_fake_secret(&secrets, &profile);
        let log_path = home.join("agent.log");
        Harness {
            seed,
            rng: Rng(seed),
            home,
            root,
            profile,
            drive: FakeDrive::start(),
            log_path,
            secrets,
            trace: Vec::new(),
            expected: BTreeMap::new(),
            renamed_ids: BTreeMap::new(),
            counter: 0,
            written: BTreeSet::new(),
            _tmp: tmp,
        }
    }

    fn log(&mut self, line: impl Into<String>) {
        let line = line.into();
        println!("{line}");
        self.trace.push(line);
    }

    fn body(&mut self) -> Vec<u8> {
        self.counter += 1;
        let body = format!("body-{}-{}", self.seed, self.counter).into_bytes();
        self.written.insert(body.clone());
        body
    }

    fn name(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}{}.txt", self.counter)
    }

    fn spawn_agent(&self) -> Agent {
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_path)
            .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_gdrox-agent"))
            .args(["--profile", self.profile.as_str(), "--poll-secs", "1", "-d"])
            .env("HOME", &self.home)
            .env_remove("GDROX_APP_GROUP")
            .env(TEST_BASE_URL_ENV, self.drive.base_url())
            .env("GDROX_TEST_SECRET_DIR", &self.secrets)
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .expect("start gdrox-agent");
        Agent(child)
    }

    fn fail(&self, what: &str) -> ! {
        let log = fs::read_to_string(&self.log_path).unwrap_or_default();
        let tail: Vec<&str> = log.lines().rev().take(40).collect();
        panic!(
            "invariant violated: {what}\n\nseed: {seed}\nreplay: GDROX_KILL_SEED={seed} cargo test -p gdrox-agent --features test-endpoints --test kill_restart -- --nocapture\n\ntrace:\n{trace}\n\nagent log (last 40 lines, newest first):\n{tail}",
            seed = self.seed,
            trace = self.trace.join("\n"),
            tail = tail.join("\n"),
        );
    }

    // ---- Drive and disk views ----

    /// Live Drive items by relative path, with their head body and ID. Folders have no body.
    fn live_drive(&self) -> BTreeMap<String, (String, Option<Vec<u8>>)> {
        let items = self.drive.snapshot();
        let by_id: BTreeMap<&str, &FakeItem> = items.iter().map(|i| (i.id.as_str(), i)).collect();
        let mut out = BTreeMap::new();
        for item in items.iter().filter(|i| !i.trashed) {
            let mut path = item.name.clone();
            let mut parent = item.parent.as_str();
            while parent != ROOT_ID && !parent.is_empty() {
                match by_id.get(parent) {
                    Some(p) => {
                        path = format!("{}/{path}", p.name);
                        parent = p.parent.as_str();
                    }
                    None => break,
                }
            }
            let body = (!item.is_folder).then(|| item.revisions.last().cloned().unwrap());
            out.insert(path, (item.id.clone(), body));
        }
        out
    }

    fn local_files(&self) -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        walk(&self.root, &self.root, &mut out);
        out
    }

    fn folder_id(&self, name: &str) -> Option<String> {
        self.drive
            .snapshot()
            .into_iter()
            .find(|i| i.is_folder && !i.trashed && i.name == name)
            .map(|i| i.id)
    }

    // ---- Workload ----

    /// File ID and content hash of every file the agent has recorded as synced, read from its
    /// database with the agent stopped. A rename or edit is only a rename or edit of a known Drive
    /// file once the agent has recorded it: a kill between a download and that record leaves a
    /// file the agent cannot tell from a new one, and it then keeps both copies.
    fn recorded(&self) -> BTreeMap<String, (String, String)> {
        let db = self
            .home
            .join("Library/Application Support/Gdrox/profiles")
            .join(self.profile.as_str())
            .join("state.db");
        if !db.exists() {
            return BTreeMap::new();
        }
        let out = Command::new("/usr/bin/sqlite3")
            .arg("-readonly")
            .arg(format!("file:{}?mode=ro", db.display()))
            .arg("select file_id || char(9) || ifnull(content_sha256, '') || char(9) || agreed_local_name from synced_node")
            .output()
            .expect("run /usr/bin/sqlite3");
        assert!(
            out.status.success(),
            "sqlite3: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let mut f = l.splitn(3, '\t');
                Some((
                    f.next()?.to_string(),
                    (f.next()?.to_string(), f.next()?.to_string()),
                ))
            })
            .collect()
    }

    /// Files whose local body equals the head on Drive and that the agent has recorded as
    /// synced with that content and name, so a rename or edit has a known Drive ID. A file
    /// renamed again before the agent has caught up is left alone: a kill after the agent pushed
    /// the first rename but before it recorded it makes a second one look like a rename on both
    /// sides, and the agent then settles on Drive's name.
    fn synced(&self) -> Vec<(String, String)> {
        let drive = self.live_drive();
        let local = self.local_files();
        let recorded = self.recorded();
        self.expected
            .iter()
            .filter(|(p, b)| {
                let Some((id, Some(d))) = drive.get(*p) else {
                    return false;
                };
                local.get(*p) == Some(*b)
                    && d == *b
                    && recorded.get(id).is_some_and(|(sha, name)| {
                        *sha == sha256_hex(b) && Some(name.as_str()) == p.rsplit('/').next()
                    })
            })
            .map(|(p, _)| (p.clone(), drive[p].0.clone()))
            .collect()
    }

    fn random_op(&mut self) {
        match self.rng.below(4) {
            0 => {
                let dir = if self.rng.below(2) == 0 { "" } else { "docs/" };
                let path = format!("{dir}{}", self.name("l"));
                let body = self.body();
                fs::create_dir_all(self.root.join(dir)).unwrap();
                fs::write(self.root.join(&path), &body).unwrap();
                self.log(format!("create local {path}"));
                self.expected.insert(path, body);
            }
            1 => {
                let synced = self.synced();
                if synced.is_empty() {
                    return;
                }
                let (path, id) = synced[self.rng.below(synced.len())].clone();
                let dir = path
                    .rsplit_once('/')
                    .map(|(d, _)| format!("{d}/"))
                    .unwrap_or_default();
                let new = format!("{dir}{}", self.name("m"));
                fs::rename(self.root.join(&path), self.root.join(&new)).unwrap();
                self.log(format!("rename {path} -> {new} (Drive id {id})"));
                let body = self.expected.remove(&path).unwrap();
                self.renamed_ids.remove(&path);
                self.expected.insert(new.clone(), body);
                self.renamed_ids.insert(new, id);
            }
            2 => {
                let synced = self.synced();
                if synced.is_empty() {
                    return;
                }
                let (path, _) = synced[self.rng.below(synced.len())].clone();
                let body = self.body();
                fs::write(self.root.join(&path), &body).unwrap();
                self.log(format!("edit local {path}"));
                self.expected.insert(path, body);
            }
            _ => {
                let (dir, parent) = match self.folder_id("docs") {
                    Some(id) if self.rng.below(2) == 0 => ("docs/", id),
                    _ => ("", ROOT_ID.to_string()),
                };
                let path = format!("{dir}{}", self.name("r"));
                let body = self.body();
                let name = path.rsplit('/').next().unwrap().to_string();
                self.drive.add_file(&parent, &name, "text/plain", &body);
                self.log(format!("create on Drive {path}"));
                self.expected.insert(path, body);
            }
        }
    }

    // ---- Checks ----

    /// Every body the run expects must still exist somewhere: on disk (the sync folder or
    /// Holding, both under the throwaway HOME) or in a Drive revision, trashed or not.
    fn check_no_loss(&self, when: &str) {
        let mut have: BTreeSet<Vec<u8>> = self
            .drive
            .snapshot()
            .into_iter()
            .flat_map(|i| i.revisions)
            .collect();
        collect_bodies(&self.home, &mut have);
        for (path, body) in &self.expected {
            if !have.contains(body) {
                self.fail(&format!(
                    "{when}: the body of {path} ({}) is gone: not in the sync folder, not in Holding, not on Drive or its Trash",
                    String::from_utf8_lossy(body)
                ));
            }
        }
    }

    /// The workload never deletes, so nothing may be trashed, and `files.delete` or
    /// `emptyTrash` must never be called.
    fn check_no_deletes(&self, when: &str) {
        let forbidden = self.drive.take_forbidden_calls();
        if !forbidden.is_empty() {
            self.fail(&format!("{when}: forbidden Drive calls {forbidden:?}"));
        }
        let trashed: Vec<String> = self
            .drive
            .snapshot()
            .into_iter()
            .filter(|i| i.trashed)
            .map(|i| i.name)
            .collect();
        if !trashed.is_empty() {
            self.fail(&format!(
                "{when}: item(s) {trashed:?} were trashed, but the workload never deletes"
            ));
        }
    }

    /// A kill can land between an action and the agent recording it. On restart the agent may
    /// then see a file it cannot tell from a new one (a download not yet recorded, a rename it
    /// already pushed) and keep both versions as a "conflicted copy". That is a duplicate, not a
    /// loss, so it is accepted when the copy holds a body this run wrote: the copy joins the
    /// expected files, and the original is expected to hold what Drive has when the edit went to
    /// the copy. The run logs each one so a change in how often it happens is visible.
    fn accept_conflicted_copies(
        &mut self,
        local: &BTreeMap<String, Vec<u8>>,
        drive: &BTreeMap<String, (String, Option<Vec<u8>>)>,
    ) {
        for (copy, body) in local {
            let Some((stem, rest)) = copy.split_once(" (conflicted copy") else {
                continue;
            };
            if self.expected.contains_key(copy) || !self.written.contains(body) {
                continue;
            }
            let ext = rest.rsplit_once(')').map(|(_, e)| e).unwrap_or("");
            let base = format!("{stem}{ext}");
            self.log(format!("duplicate kept as a conflicted copy: {copy}"));
            self.expected.insert(copy.clone(), body.clone());
            if self.expected.get(&base) == Some(body)
                && let (Some(on_disk), Some((_, Some(on_drive)))) =
                    (local.get(&base), drive.get(&base))
                && on_disk == on_drive
            {
                self.expected.insert(base.clone(), on_disk.clone());
                self.renamed_ids.remove(&base);
            }
        }
    }

    /// Settled: the sync folder and Drive hold exactly the expected files, renamed files kept
    /// their Drive ID, and nothing else (a conflicted copy, a stray file) turned up.
    fn settled(&mut self) -> Result<(), String> {
        let local = self.local_files();
        let drive = self.live_drive();
        self.accept_conflicted_copies(&local, &drive);
        for (path, body) in &self.expected {
            if local.get(path) != Some(body) {
                return Err(format!(
                    "{path} is missing or different on disk: expected {:?}, disk has {:?}, Drive head is {:?}",
                    String::from_utf8_lossy(body),
                    local
                        .get(path)
                        .map(|b| String::from_utf8_lossy(b).into_owned()),
                    drive
                        .get(path)
                        .and_then(|(_, b)| b.as_ref())
                        .map(|b| String::from_utf8_lossy(b).into_owned()),
                ));
            }
            match drive.get(path) {
                Some((_, Some(d))) if d == body => {}
                _ => return Err(format!("{path} is missing or different on Drive")),
            }
        }
        for (path, id) in &self.renamed_ids {
            match drive.get(path) {
                Some((got, _)) if got == id => {}
                other => {
                    return Err(format!(
                        "{path} should still be Drive file {id}, but Drive has {other:?}"
                    ));
                }
            }
        }
        if let Some(extra) = local.keys().find(|p| !self.expected.contains_key(*p)) {
            return Err(format!("unexpected file on disk: {extra}"));
        }
        if let Some(extra) = drive
            .iter()
            .find(|(p, (_, b))| b.is_some() && !self.expected.contains_key(*p))
        {
            return Err(format!("unexpected file on Drive: {}", extra.0));
        }
        Ok(())
    }

    fn wait_settled(&mut self, agent: &mut Agent, what: &str) {
        let started = Instant::now();
        loop {
            if let Some(status) = agent.0.try_wait().unwrap() {
                self.fail(&format!("{what}: the agent exited on its own ({status})"));
            }
            let last = match self.settled() {
                Ok(()) => return,
                Err(why) => why,
            };
            if started.elapsed() > SETTLE_TIMEOUT {
                self.fail(&format!(
                    "{what}: did not settle in {SETTLE_TIMEOUT:?}: {last}"
                ));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn run(&mut self, rounds: usize) {
        // Warm up: an empty Drive plus a `docs` folder and two files, synced by a live agent.
        self.drive.add_file(ROOT_ID, "docs", FOLDER_MIME, b"");
        for _ in 0..3 {
            let path = self.name("w");
            let body = self.body();
            fs::write(self.root.join(&path), &body).unwrap();
            self.log(format!("create local {path} (warm-up)"));
            self.expected.insert(path, body);
        }
        let docs = self.folder_id("docs").unwrap();
        let (path, body) = (self.name("w"), self.body());
        self.drive.add_file(&docs, &path, "text/plain", &body);
        self.expected.insert(format!("docs/{path}"), body);
        fs::create_dir_all(self.root.join("docs")).unwrap();
        let mut agent = self.spawn_agent();
        self.wait_settled(&mut agent, "warm-up");
        agent.kill();
        self.log("warm-up settled");

        for round in 1..=rounds {
            for _ in 0..(2 + self.rng.below(3)) {
                self.random_op();
            }
            // Sometimes die during startup, otherwise somewhere in the first two seconds.
            let ms = if self.rng.below(4) == 0 {
                self.rng.below(150)
            } else {
                self.rng.below(2000)
            };
            let mut agent = self.spawn_agent();
            std::thread::sleep(Duration::from_millis(ms as u64));
            let died = agent.0.try_wait().unwrap();
            agent.kill();
            self.log(format!(
                "round {round}: SIGKILL after {ms} ms{}",
                died.map(|s| format!(" (it had already exited: {s})"))
                    .unwrap_or_default()
            ));
            self.check_no_loss(&format!("after kill {round}"));
            self.check_no_deletes(&format!("after kill {round}"));
        }

        let mut agent = self.spawn_agent();
        self.wait_settled(&mut agent, "final restart");
        agent.kill();
        self.check_no_loss("final");
        self.check_no_deletes("final");
        self.log("final restart settled; invariants hold");
    }
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            walk(root, &path, out);
        } else if let Ok(body) = fs::read(&path) {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            out.insert(rel, body);
        }
    }
}

/// Bodies of every regular file under `dir` (small ones only): the sync folder and Holding.
fn collect_bodies(dir: &Path, out: &mut BTreeSet<Vec<u8>>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            collect_bodies(&path, out);
        } else if meta.is_file()
            && meta.len() < 1 << 20
            && let Ok(b) = fs::read(&path)
        {
            out.insert(b);
        }
    }
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

#[test]
fn killing_the_agent_at_random_moments_loses_nothing() {
    let seed = env_u64("GDROX_KILL_SEED").unwrap_or(DEFAULT_SEED);
    let rounds = env_u64("GDROX_KILL_ROUNDS")
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_ROUNDS);
    Harness::new(seed).run(rounds);
}

#[test]
fn the_checks_catch_a_lost_body_and_a_trashed_file() {
    let mut h = Harness::new(1);
    h.expected
        .insert("a.txt".into(), b"only-in-expected".to_vec());
    let lost = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h.check_no_loss("t")));
    assert!(
        lost.is_err(),
        "a body that exists nowhere must fail the no-loss check"
    );

    let h = Harness::new(2);
    let id = h.drive.add_file(ROOT_ID, "x.txt", "text/plain", b"x");
    h.drive.set_trashed(&id, true);
    let trashed =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h.check_no_deletes("t")));
    assert!(
        trashed.is_err(),
        "a trashed item must fail the no-deletes check"
    );
}
