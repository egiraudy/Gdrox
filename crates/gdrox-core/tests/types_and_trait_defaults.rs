// Mutation gaps in `types.rs`, `updater.rs` and the default methods of `traits.rs` (#239):
// small helpers the sync engine leans on, and what a platform that doesn't override a default
// gets (no free-space limit, no content peek, nothing held, no stored secrets).

use std::path::{Path, PathBuf};

use gdrox_core::{
    Depth, DurableItem, Entry, FeedId, Fingerprint, FsError, Held, Host, HostConditions, HostError,
    Installed, ItemTag, LocalFs, OpId, ProfileId, PurgePermit, RelPath, Replaced, RootInfo, Scan,
    SemVer, Snapshot, Staged, VolumeRules,
};

#[test]
fn only_a_shared_drive_feed_names_a_shared_drive() {
    assert_eq!(FeedId::MyDrive.shared_drive_id(), None);
    assert_eq!(
        FeedId::SharedDrive("sd-1".into()).shared_drive_id(),
        Some("sd-1")
    );
}

#[test]
fn only_the_empty_path_is_the_root() {
    assert!(RelPath::root().is_root());
    assert!(RelPath::new(vec![]).is_root());
    assert!(!RelPath::root().join("a").is_root());
}

#[test]
fn volume_rules_saved_before_slash_mapping_existed_keep_the_macos_slash_mapping() {
    // Rules stored before #197 have no `slash_maps_to_colon`; they came from macOS volumes.
    let mut json = serde_json::to_value(VolumeRules::macos_apfs_default()).unwrap();
    json.as_object_mut().unwrap().remove("slash_maps_to_colon");
    let rules: VolumeRules = serde_json::from_value(json).unwrap();
    assert!(rules.slash_maps_to_colon);
}

#[test]
fn malformed_version_numbers_are_refused() {
    // A `+` starts build metadata, so a signed part leaves too few core parts.
    for raw in ["1.+2.3", "+1.2.3", "1.2.+3", "1..3", "1.2.x", "1.02.3"] {
        assert!(SemVer::parse(raw).is_err(), "{raw}");
    }
    let v = SemVer::parse("1.2.3").unwrap();
    assert_eq!((v.major, v.minor, v.patch), (1, 2, 3));
}

// ---- trait defaults ----------------------------------------------------------------------

/// A filesystem that implements only what `LocalFs` requires, so its defaults show.
struct BareFs;

impl LocalFs for BareFs {
    fn probe(&self, _: &Path) -> Result<RootInfo, FsError> {
        unimplemented!()
    }
    fn scan(&self, _: &RelPath, _: Depth) -> Result<Scan, FsError> {
        unimplemented!()
    }
    fn stat(&self, _: &RelPath) -> Result<Option<Entry>, FsError> {
        unimplemented!()
    }
    fn open_staging(&self, _: OpId) -> Result<Staged, FsError> {
        unimplemented!()
    }
    fn write_staged(&self, _: &Staged, _: u64, _: &[u8]) -> Result<(), FsError> {
        unimplemented!()
    }
    fn staged_len(&self, _: &Staged) -> Result<u64, FsError> {
        unimplemented!()
    }
    fn hash_staged(&self, _: &Staged) -> Result<(u64, String, String), FsError> {
        unimplemented!()
    }
    fn hash_held(&self, _: &Held) -> Result<(u64, String, String), FsError> {
        unimplemented!()
    }
    fn scan_held(&self, _: &Held) -> Result<Scan, FsError> {
        unimplemented!()
    }
    fn prepare_staged_metadata(
        &self,
        _: &Staged,
        _: Option<&RelPath>,
        _: Option<i128>,
    ) -> Result<(), FsError> {
        unimplemented!()
    }
    fn discard_staged(&self, _: &Staged) -> Result<(), FsError> {
        unimplemented!()
    }
    fn snapshot(&self, _: &RelPath, _: OpId) -> Result<Snapshot, FsError> {
        unimplemented!()
    }
    fn hash_snapshot(&self, _: &Snapshot) -> Result<(u64, String, String), FsError> {
        unimplemented!()
    }
    fn read_snapshot_range(&self, _: &Snapshot, _: u64, _: usize) -> Result<Vec<u8>, FsError> {
        unimplemented!()
    }
    fn discard_snapshot(&self, _: &Snapshot) -> Result<(), FsError> {
        unimplemented!()
    }
    fn create(&self, _: &Staged, _: &RelPath) -> Result<Installed, FsError> {
        unimplemented!()
    }
    fn create_dir(&self, _: &RelPath) -> Result<Installed, FsError> {
        unimplemented!()
    }
    fn remove_empty_dir(&self, _: &RelPath) -> Result<(), FsError> {
        unimplemented!()
    }
    fn replace(&self, _: &Staged, _: &RelPath, _: &Fingerprint) -> Result<Replaced, FsError> {
        unimplemented!()
    }
    fn rename(&self, _: &RelPath, _: &RelPath, _: &Fingerprint) -> Result<(), FsError> {
        unimplemented!()
    }
    fn hold(&self, _: &RelPath, _: OpId) -> Result<Held, FsError> {
        unimplemented!()
    }
    fn restore(&self, _: &Held, _: &RelPath) -> Result<(), FsError> {
        unimplemented!()
    }
    fn purge(&self, _: &Held, _: PurgePermit) -> Result<(), FsError> {
        unimplemented!()
    }
    fn set_tag(&self, _: &RelPath, _: &ItemTag) -> Result<(), FsError> {
        unimplemented!()
    }
    fn remove_tag(&self, _: &RelPath, _: &str) -> Result<(), FsError> {
        unimplemented!()
    }
    fn make_durable(&self, _: &[DurableItem]) -> Result<(), FsError> {
        unimplemented!()
    }
}

#[test]
fn a_filesystem_without_a_free_space_probe_has_no_limit() {
    assert_eq!(BareFs.available_bytes().unwrap(), u64::MAX);
}

#[test]
fn a_filesystem_without_read_head_says_it_is_unsupported() {
    // The ransomware guard skips its content check on this error instead of reading nothing.
    let err = BareFs
        .read_head(&RelPath::root().join("a"), 16)
        .unwrap_err();
    assert!(matches!(err, FsError::Unsupported(_)), "{err:?}");
}

#[test]
fn a_filesystem_without_held_at_finds_nothing_held() {
    assert_eq!(BareFs.held_at(OpId(7)), None);
}

/// A host that implements only what `Host` requires.
struct BareHost;

impl Host for BareHost {
    fn get_secret(&self, _: &ProfileId, _: &str) -> Result<Option<String>, HostError> {
        unimplemented!()
    }
    fn set_secret(&self, _: &ProfileId, _: &str, _: &str) -> Result<(), HostError> {
        unimplemented!()
    }
    fn delete_secret(&self, _: &ProfileId, _: &str) -> Result<(), HostError> {
        unimplemented!()
    }
    fn data_dir(&self) -> Result<PathBuf, HostError> {
        unimplemented!()
    }
    fn socket_path(&self, _: &ProfileId) -> Result<PathBuf, HostError> {
        unimplemented!()
    }
    fn open_google_url(&self, _: &str) -> Result<(), HostError> {
        unimplemented!()
    }
    fn conditions(&self) -> HostConditions {
        unimplemented!()
    }
}

#[test]
fn a_host_without_a_secret_listing_lists_no_secrets() {
    let profile = ProfileId::new("p1").unwrap();
    assert!(BareHost.list_secret_keys(&profile).unwrap().is_empty());
}
