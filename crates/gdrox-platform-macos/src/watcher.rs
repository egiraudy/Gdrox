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

//! macOS FSEvents filesystem watcher with persisted `FSEventStreamEventId` resume token.
//!
//! Translates FSEvents flags directly into [`gdrox_core::WatchEvent`] (`Dirty`, `Lost`,
//! `RootChanged`) so overflows, history gaps, and volume unmounts always trigger safe
//! rescanning or pausing.

use std::collections::HashSet;
use std::ffi::{CStr, CString, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use gdrox_core::{HostError, RelPath, WatchEvent, Watcher};

#[cfg(target_os = "macos")]
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(
        alloc: *const c_void,
        c_str: *const libc::c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFArrayCreate(
        allocator: *const c_void,
        values: *const *const c_void,
        num_values: isize,
        callbacks: *const c_void,
    ) -> *const c_void;
    fn CFRelease(cf: *const c_void);

    static kCFTypeArrayCallBacks: c_void;
}

#[cfg(target_os = "macos")]
#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventStreamCreate(
        allocator: *const c_void,
        callback: FSEventStreamCallback,
        context: *const FSEventStreamContext,
        paths_to_watch: *const c_void,
        since_when: u64,
        latency: f64,
        flags: u32,
    ) -> *mut c_void;
    fn FSEventStreamSetDispatchQueue(stream: *mut c_void, q: *mut c_void);
    fn FSEventStreamStart(stream: *mut c_void) -> bool;
    fn FSEventStreamStop(stream: *mut c_void);
    fn FSEventStreamInvalidate(stream: *mut c_void);
    fn FSEventStreamRelease(stream: *mut c_void);
    fn FSEventStreamFlushSync(stream: *mut c_void);
    fn FSEventsGetCurrentEventId() -> u64;
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn dispatch_queue_create(label: *const libc::c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_release(object: *mut c_void);
    fn dispatch_sync_f(queue: *mut c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
}

#[cfg(target_os = "macos")]
extern "C" fn noop_drain(_ctx: *mut c_void) {}

#[cfg(target_os = "macos")]
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
#[cfg(target_os = "macos")]
const K_FSEVENT_STREAM_EVENT_ID_SINCE_NOW: u64 = 0xFFFF_FFFF_FFFF_FFFF;
#[cfg(target_os = "macos")]
const K_FSEVENT_STREAM_CREATE_FLAG_FILE_EVENTS: u32 = 0x0000_0010;
#[cfg(target_os = "macos")]
const K_FSEVENT_STREAM_CREATE_FLAG_NO_DEFER: u32 = 0x0000_0002;
/// Report `RootChanged` when the root or any folder above it is moved, renamed or deleted.
const K_FSEVENT_STREAM_CREATE_FLAG_WATCH_ROOT: u32 = 0x0000_0004;

// Event flags indicating overflow, gap, or root/mount change.
#[cfg(target_os = "macos")]
const K_FSEVENT_FLAG_MUST_SCAN_SUBDIRS: u32 = 0x0000_0001;
#[cfg(target_os = "macos")]
const K_FSEVENT_FLAG_USER_DROPPED: u32 = 0x0000_0002;
#[cfg(target_os = "macos")]
const K_FSEVENT_FLAG_KERNEL_DROPPED: u32 = 0x0000_0004;
#[cfg(target_os = "macos")]
const K_FSEVENT_FLAG_EVENT_IDS_WRAPPED: u32 = 0x0000_0008;
#[cfg(target_os = "macos")]
const K_FSEVENT_FLAG_HISTORY_DONE: u32 = 0x0000_0010;
#[cfg(target_os = "macos")]
const K_FSEVENT_FLAG_ROOT_CHANGED: u32 = 0x0000_0020;
#[cfg(target_os = "macos")]
const K_FSEVENT_FLAG_MOUNT: u32 = 0x0000_0040;
#[cfg(target_os = "macos")]
const K_FSEVENT_FLAG_UNMOUNT: u32 = 0x0000_0080;
/// Item flags that mean the item itself changed (created … xattr modified).
const K_FSEVENT_ITEM_CHANGE_FLAGS: u32 = 0x0000_FF00;
const K_FSEVENT_FLAG_ITEM_CLONED: u32 = 0x0040_0000;

/// An APFS clone (our upload snapshots) is reported on the source file, which did not change.
fn is_clone_only(flags: u32) -> bool {
    flags & K_FSEVENT_FLAG_ITEM_CLONED != 0 && flags & K_FSEVENT_ITEM_CHANGE_FLAGS == 0
}

#[cfg(target_os = "macos")]
type FSEventStreamCallback = unsafe extern "C" fn(
    stream_ref: *const c_void,
    client_callback_info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const u32,
    event_ids: *const u64,
);

#[cfg(target_os = "macos")]
#[repr(C)]
struct FSEventStreamContext {
    version: isize,
    info: *mut c_void,
    retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<unsafe extern "C" fn(*const c_void)>,
    copy_description: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
}

/// What the next local scan must cover, as recorded by the watcher since the last
/// [`MacOsWatcher::take_dirty`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirtyScan {
    /// Events were lost, the root changed, too many paths changed, or this is the first scan.
    Full,
    /// Only these paths (files or folders, which may no longer exist) changed.
    Paths(Vec<RelPath>),
}

/// Above this many changed paths a full rescan is cheaper than per-path rescans.
const MAX_DIRTY_PATHS: usize = 10_000;

#[derive(Debug)]
struct DirtyPaths {
    full: bool,
    paths: HashSet<RelPath>,
}

impl DirtyPaths {
    fn new() -> Self {
        Self {
            full: true, // the first scan is always full
            paths: HashSet::new(),
        }
    }

    fn mark_full(&mut self) {
        self.full = true;
        self.paths.clear();
    }

    fn insert(&mut self, path: RelPath) {
        if self.full {
            return;
        }
        // An event on the root itself (or an overflowing set) means rescan everything.
        if path.segments().is_empty() || self.paths.len() >= MAX_DIRTY_PATHS {
            self.mark_full();
        } else {
            self.paths.insert(path);
        }
    }

    fn take(&mut self) -> DirtyScan {
        let out = if self.full {
            DirtyScan::Full
        } else {
            DirtyScan::Paths(self.paths.drain().collect())
        };
        self.full = false;
        self.paths.clear();
        out
    }
}

#[cfg(target_os = "macos")]
struct CallbackState {
    root_canon: PathBuf,
    tx: mpsc::Sender<WatchEvent>,
    last_event_id: Arc<AtomicU64>,
    dirty: Arc<Mutex<DirtyPaths>>,
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn fsevents_trampoline(
    _stream_ref: *const c_void,
    client_callback_info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const u32,
    event_ids: *const u64,
) {
    if client_callback_info.is_null() || event_paths.is_null() || num_events == 0 {
        return;
    }
    let state = unsafe { &*(client_callback_info as *const CallbackState) };
    let paths_ptr = event_paths as *const *const libc::c_char;

    for i in 0..num_events {
        let flags = unsafe { *event_flags.add(i) };
        let event_id = unsafe { *event_ids.add(i) };

        if (flags & K_FSEVENT_FLAG_HISTORY_DONE) != 0 {
            continue;
        }
        if event_id != 0 && event_id != K_FSEVENT_STREAM_EVENT_ID_SINCE_NOW {
            state.last_event_id.store(event_id, Ordering::SeqCst);
        }
        if (flags & (K_FSEVENT_FLAG_ROOT_CHANGED | K_FSEVENT_FLAG_MOUNT | K_FSEVENT_FLAG_UNMOUNT))
            != 0
        {
            if let Ok(mut d) = state.dirty.lock() {
                d.mark_full();
            }
            let _ = state.tx.send(WatchEvent::RootChanged);
            continue;
        }
        if (flags
            & (K_FSEVENT_FLAG_MUST_SCAN_SUBDIRS
                | K_FSEVENT_FLAG_USER_DROPPED
                | K_FSEVENT_FLAG_KERNEL_DROPPED
                | K_FSEVENT_FLAG_EVENT_IDS_WRAPPED))
            != 0
        {
            if let Ok(mut d) = state.dirty.lock() {
                d.mark_full();
            }
            let _ = state.tx.send(WatchEvent::Lost);
            continue;
        }

        if is_clone_only(flags) {
            continue;
        }

        let c_ptr = unsafe { *paths_ptr.add(i) };
        if c_ptr.is_null() {
            continue;
        }
        let raw_str = unsafe { CStr::from_ptr(c_ptr) }.to_string_lossy();
        let path = Path::new(raw_str.as_ref());
        if let Ok(rel) = path.strip_prefix(&state.root_canon) {
            let segs: Vec<String> = rel
                .components()
                .filter_map(|c| c.as_os_str().to_str().map(str::to_string))
                .collect();
            if segs
                .first()
                .map(|s| s == ".gdrox-internal" || s == ".gdrox-marker")
                .unwrap_or(false)
            {
                continue;
            }
            let path = RelPath::new(segs);
            // Recorded before echo suppression: the agent's own writes still change what's on
            // disk, so the next scan must look at them.
            if let Ok(mut d) = state.dirty.lock() {
                d.insert(path.clone());
            }
            let _ = state.tx.send(WatchEvent::Dirty {
                path,
                recursive: false,
            });
        }
    }
}

#[cfg(target_os = "macos")]
struct StreamHandle {
    stream: *mut c_void,
    queue: *mut c_void,
    state_ptr: *mut CallbackState,
}

#[cfg(target_os = "macos")]
unsafe impl Send for StreamHandle {}

pub struct MacOsWatcher {
    rx: Mutex<mpsc::Receiver<WatchEvent>>,
    last_event_id: Arc<AtomicU64>,
    dirty: Arc<Mutex<DirtyPaths>>,
    #[cfg(target_os = "macos")]
    handle: Mutex<Option<StreamHandle>>,
}

impl MacOsWatcher {
    /// Starts an FSEvents stream on `root`, optionally resuming from `since_event_id`.
    #[cfg(target_os = "macos")]
    pub fn start(root: &Path, since_event_id: Option<u64>) -> Result<Self, HostError> {
        let root_canon = std::fs::canonicalize(root)
            .map_err(|e| HostError::Other(format!("canonicalizing {}: {e}", root.display())))?;
        let c_root = CString::new(root_canon.to_string_lossy().as_bytes())
            .map_err(|_| HostError::Other("root path contains interior NUL".into()))?;

        let (tx, rx) = mpsc::channel();
        let initial_id = since_event_id
            .filter(|id| *id != 0 && *id != K_FSEVENT_STREAM_EVENT_ID_SINCE_NOW)
            .unwrap_or_else(|| unsafe { FSEventsGetCurrentEventId() });
        let last_event_id = Arc::new(AtomicU64::new(initial_id));
        let since_when = since_event_id
            .filter(|id| *id != 0 && *id != K_FSEVENT_STREAM_EVENT_ID_SINCE_NOW)
            .unwrap_or(K_FSEVENT_STREAM_EVENT_ID_SINCE_NOW);

        let dirty = Arc::new(Mutex::new(DirtyPaths::new()));
        let state_ptr = Box::into_raw(Box::new(CallbackState {
            root_canon,
            tx,
            last_event_id: last_event_id.clone(),
            dirty: dirty.clone(),
        }));

        let (stream, queue) = unsafe {
            let cf_path = CFStringCreateWithCString(
                std::ptr::null(),
                c_root.as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let arr_vals = [cf_path];
            let cf_paths = CFArrayCreate(
                std::ptr::null(),
                arr_vals.as_ptr(),
                1,
                &kCFTypeArrayCallBacks as *const c_void,
            );
            let ctx = FSEventStreamContext {
                version: 0,
                info: state_ptr.cast(),
                retain: None,
                release: None,
                copy_description: None,
            };
            let stream = FSEventStreamCreate(
                std::ptr::null(),
                fsevents_trampoline,
                &ctx,
                cf_paths,
                since_when,
                0.5,
                K_FSEVENT_STREAM_CREATE_FLAG_FILE_EVENTS
                    | K_FSEVENT_STREAM_CREATE_FLAG_NO_DEFER
                    | K_FSEVENT_STREAM_CREATE_FLAG_WATCH_ROOT,
            );
            CFRelease(cf_paths);
            CFRelease(cf_path);

            if stream.is_null() {
                drop(Box::from_raw(state_ptr));
                return Err(HostError::Other("FSEventStreamCreate returned null".into()));
            }

            let queue = dispatch_queue_create(c"com.gdrox.fsevents".as_ptr(), std::ptr::null());
            if queue.is_null() {
                FSEventStreamRelease(stream);
                drop(Box::from_raw(state_ptr));
                return Err(HostError::Other(
                    "dispatch_queue_create returned null".into(),
                ));
            }

            FSEventStreamSetDispatchQueue(stream, queue);
            if !FSEventStreamStart(stream) {
                FSEventStreamInvalidate(stream);
                FSEventStreamRelease(stream);
                dispatch_sync_f(queue, std::ptr::null_mut(), noop_drain);
                dispatch_release(queue);
                drop(Box::from_raw(state_ptr));
                return Err(HostError::Other("FSEventStreamStart failed".into()));
            }
            (stream, queue)
        };

        Ok(Self {
            rx: Mutex::new(rx),
            last_event_id,
            dirty,
            handle: Mutex::new(Some(StreamHandle {
                stream,
                queue,
                state_ptr,
            })),
        })
    }

    /// Returns the latest observed `FSEventStreamEventId` to persist in SQLite `cursor.watcher_token`.
    pub fn latest_event_id(&self) -> u64 {
        self.last_event_id.load(Ordering::SeqCst)
    }

    /// Delivers any pending FSEvents, then returns and resets what changed since the last call.
    /// Call it right before scanning, so changes made earlier (including our own writes) are seen.
    pub fn take_dirty(&self) -> DirtyScan {
        #[cfg(target_os = "macos")]
        if let Some(h) = self.handle.lock().ok().as_ref().and_then(|g| g.as_ref()) {
            // SAFETY: the stream stays valid while the handle is held; FlushSync runs the
            // callback on its own dispatch queue, never on this thread.
            unsafe { FSEventStreamFlushSync(h.stream) };
        }
        self.dirty
            .lock()
            .map(|mut d| d.take())
            .unwrap_or(DirtyScan::Full)
    }

    pub fn try_next_event(&self) -> Option<WatchEvent> {
        self.rx.lock().ok()?.try_recv().ok()
    }
}

impl Watcher for MacOsWatcher {
    fn next_event(&mut self) -> Option<WatchEvent> {
        self.rx.lock().ok()?.recv().ok()
    }
}

impl Drop for MacOsWatcher {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        {
            if let Some(h) = self.handle.lock().ok().and_then(|mut g| g.take()) {
                unsafe {
                    FSEventStreamStop(h.stream);
                    FSEventStreamInvalidate(h.stream);
                    FSEventStreamRelease(h.stream);
                    // Wait for any already-dispatched callback on the serial queue to exit
                    // before freeing CallbackState and releasing the queue.
                    dispatch_sync_f(h.queue, std::ptr::null_mut(), noop_drain);
                    dispatch_release(h.queue);
                    drop(Box::from_raw(h.state_ptr));
                }
            }
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn dirty_paths_start_full_then_collect_and_overflow_to_full() {
        let mut d = DirtyPaths::new();
        d.insert(RelPath::new(vec!["a".into()]));
        assert_eq!(d.take(), DirtyScan::Full);

        d.insert(RelPath::new(vec!["a".into()]));
        d.insert(RelPath::new(vec!["a".into()]));
        assert_eq!(
            d.take(),
            DirtyScan::Paths(vec![RelPath::new(vec!["a".into()])])
        );
        assert_eq!(d.take(), DirtyScan::Paths(vec![]));

        d.insert(RelPath::root());
        assert_eq!(d.take(), DirtyScan::Full);

        for i in 0..=MAX_DIRTY_PATHS {
            d.insert(RelPath::new(vec![format!("f{i}")]));
        }
        assert_eq!(d.take(), DirtyScan::Full);
    }

    #[test]
    fn clone_only_events_are_ignored_but_real_changes_are_not() {
        assert!(is_clone_only(0x0041_0000)); // file + cloned (seen live during uploads)
        assert!(!is_clone_only(0x0041_1000)); // cloned + modified in the same batch
        assert!(!is_clone_only(0x0041_0100)); // cloned + created
        assert!(!is_clone_only(0x0001_1000)); // plain modify
    }

    #[test]
    fn history_done_and_sentinel_event_ids_never_overwrite_saved_cursor() {
        let tmp = tempfile::tempdir().unwrap();
        let root_canon = std::fs::canonicalize(tmp.path()).unwrap();
        let (tx, rx) = mpsc::channel();
        let last_event_id = Arc::new(AtomicU64::new(100));
        let dirty = Arc::new(Mutex::new(DirtyPaths {
            full: false,
            paths: HashSet::new(),
        }));
        let state = CallbackState {
            root_canon: root_canon.clone(),
            tx,
            last_event_id: last_event_id.clone(),
            dirty: dirty.clone(),
        };

        let file_path =
            CString::new(root_canon.join("doc.txt").to_string_lossy().as_bytes()).unwrap();
        let root_c = CString::new(root_canon.to_string_lossy().as_bytes()).unwrap();
        let mut paths = [file_path.as_ptr(), root_c.as_ptr(), root_c.as_ptr()];
        let flags = [0u32, K_FSEVENT_FLAG_HISTORY_DONE, 0u32];
        let ids = [42_000u64, 0u64, K_FSEVENT_STREAM_EVENT_ID_SINCE_NOW];

        unsafe {
            fsevents_trampoline(
                std::ptr::null(),
                (&state as *const CallbackState as *mut CallbackState).cast(),
                3,
                paths.as_mut_ptr().cast(),
                flags.as_ptr(),
                ids.as_ptr(),
            );
        }

        assert_eq!(
            last_event_id.load(Ordering::SeqCst),
            42_000,
            "HistoryDone (id=0) and SinceNow sentinels must never overwrite the saved cursor"
        );
        // Only the real file event should be emitted (plus root_c if not filtered, wait: event 2 had flags=0 on root_c).
        let first = rx.try_recv().expect("expected dirty event for doc.txt");
        assert!(matches!(first, WatchEvent::Dirty { .. }));
        // The last event is on the root itself, which demands a full rescan.
        assert_eq!(dirty.lock().unwrap().take(), DirtyScan::Full);
    }

    /// #121, mandatory scenario #8: renaming a folder above the sync root (real APFS + FSEvents)
    /// must report `RootChanged`.
    #[test]
    fn renaming_the_roots_parent_reports_root_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("parent/Gdrox");
        std::fs::create_dir_all(&root).unwrap();
        let watcher = MacOsWatcher::start(&root, None).expect("watcher start");
        // FSEvents can take over a second to start reporting on a loaded CI runner.
        std::thread::sleep(std::time::Duration::from_millis(2000));

        std::fs::rename(tmp.path().join("parent"), tmp.path().join("moved")).unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut seen = Vec::new();
        while std::time::Instant::now() < deadline {
            while let Some(ev) = watcher.try_next_event() {
                if matches!(ev, WatchEvent::RootChanged) {
                    return;
                }
                seen.push(format!("{ev:?}"));
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("no RootChanged within 10 s; saw {seen:?}");
    }

    #[test]
    fn rapid_start_and_drop_never_deadlocks_or_crashes() {
        let tmp = tempfile::tempdir().unwrap();
        for _ in 0..25 {
            let watcher = MacOsWatcher::start(tmp.path(), None).expect("watcher start");
            drop(watcher);
        }
    }

    #[test]
    fn trampoline_classifies_root_changed_lost_and_filters_internal_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root_canon = std::fs::canonicalize(tmp.path()).unwrap();
        let (tx, rx) = mpsc::channel();
        let last_event_id = Arc::new(AtomicU64::new(10));
        let state = CallbackState {
            root_canon: root_canon.clone(),
            tx,
            last_event_id: last_event_id.clone(),
            dirty: Arc::new(Mutex::new(DirtyPaths::new())),
        };

        let internal = CString::new(
            root_canon
                .join(".gdrox-internal/staging/op-1.stage")
                .to_string_lossy()
                .as_bytes(),
        )
        .unwrap();
        let marker = CString::new(
            root_canon
                .join(".gdrox-marker")
                .to_string_lossy()
                .as_bytes(),
        )
        .unwrap();
        let outside = CString::new("/tmp/completely-outside-root/file.txt").unwrap();
        let nested = CString::new(
            root_canon
                .join("Work/Notes.txt")
                .to_string_lossy()
                .as_bytes(),
        )
        .unwrap();
        let root_c = CString::new(root_canon.to_string_lossy().as_bytes()).unwrap();

        let mut paths = [
            root_c.as_ptr(),
            root_c.as_ptr(),
            root_c.as_ptr(),
            root_c.as_ptr(),
            internal.as_ptr(),
            marker.as_ptr(),
            outside.as_ptr(),
            nested.as_ptr(),
        ];
        let flags = [
            K_FSEVENT_FLAG_ROOT_CHANGED,
            K_FSEVENT_FLAG_UNMOUNT,
            K_FSEVENT_FLAG_MUST_SCAN_SUBDIRS,
            K_FSEVENT_FLAG_KERNEL_DROPPED,
            0,
            0,
            0,
            0,
        ];
        let ids = [11, 12, 13, 14, 15, 16, 17, 18];

        unsafe {
            fsevents_trampoline(
                std::ptr::null(),
                (&state as *const CallbackState as *mut CallbackState).cast(),
                paths.len(),
                paths.as_mut_ptr().cast(),
                flags.as_ptr(),
                ids.as_ptr(),
            );
        }

        assert_eq!(last_event_id.load(Ordering::SeqCst), 18);
        let events: Vec<WatchEvent> = rx.try_iter().collect();
        assert_eq!(
            events,
            vec![
                WatchEvent::RootChanged,
                WatchEvent::RootChanged,
                WatchEvent::Lost,
                WatchEvent::Lost,
                WatchEvent::Dirty {
                    path: RelPath::new(vec!["Work".into(), "Notes.txt".into()]),
                    recursive: false,
                },
            ]
        );
    }
}
