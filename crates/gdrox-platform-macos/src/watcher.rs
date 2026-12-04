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

use std::ffi::{CStr, CString, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;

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
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: *mut c_void);

    static kCFRunLoopDefaultMode: *const c_void;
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
    fn FSEventStreamScheduleWithRunLoop(
        stream: *mut c_void,
        run_loop: *mut c_void,
        run_loop_mode: *const c_void,
    );
    fn FSEventStreamStart(stream: *mut c_void) -> bool;
    fn FSEventStreamStop(stream: *mut c_void);
    fn FSEventStreamInvalidate(stream: *mut c_void);
    fn FSEventStreamRelease(stream: *mut c_void);
    fn FSEventsGetCurrentEventId() -> u64;
}

#[cfg(target_os = "macos")]
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
#[cfg(target_os = "macos")]
const K_FSEVENT_STREAM_EVENT_ID_SINCE_NOW: u64 = 0xFFFF_FFFF_FFFF_FFFF;
#[cfg(target_os = "macos")]
const K_FSEVENT_STREAM_CREATE_FLAG_FILE_EVENTS: u32 = 0x0000_0010;
#[cfg(target_os = "macos")]
const K_FSEVENT_STREAM_CREATE_FLAG_NO_DEFER: u32 = 0x0000_0002;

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

#[cfg(target_os = "macos")]
struct CallbackState {
    root_canon: PathBuf,
    tx: mpsc::Sender<WatchEvent>,
    last_event_id: Arc<AtomicU64>,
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
        state.last_event_id.store(event_id, Ordering::SeqCst);

        if (flags & K_FSEVENT_FLAG_HISTORY_DONE) != 0 {
            continue;
        }
        if (flags & (K_FSEVENT_FLAG_ROOT_CHANGED | K_FSEVENT_FLAG_MOUNT | K_FSEVENT_FLAG_UNMOUNT))
            != 0
        {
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
            let _ = state.tx.send(WatchEvent::Lost);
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
            let _ = state.tx.send(WatchEvent::Dirty {
                path: RelPath::new(segs),
                recursive: false,
            });
        }
    }
}

pub struct MacOsWatcher {
    rx: Mutex<mpsc::Receiver<WatchEvent>>,
    last_event_id: Arc<AtomicU64>,
    run_loop_ptr: Arc<AtomicU64>,
    stop_requested: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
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
        let initial_id = since_event_id.unwrap_or_else(|| unsafe { FSEventsGetCurrentEventId() });
        let last_event_id = Arc::new(AtomicU64::new(initial_id));
        let last_clone = last_event_id.clone();
        let run_loop_ptr = Arc::new(AtomicU64::new(0));
        let rl_clone = run_loop_ptr.clone();
        let stop_requested = Arc::new(AtomicBool::new(false));
        let stop_clone = stop_requested.clone();

        let since_when = since_event_id.unwrap_or(K_FSEVENT_STREAM_EVENT_ID_SINCE_NOW);

        let thread = std::thread::Builder::new()
            .name("gdrox-fsevents".into())
            .spawn(move || {
                let state = Box::new(CallbackState {
                    root_canon,
                    tx,
                    last_event_id: last_clone,
                });
                let state_ptr = Box::into_raw(state);

                unsafe {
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
                            | K_FSEVENT_STREAM_CREATE_FLAG_NO_DEFER,
                    );
                    CFRelease(cf_paths);
                    CFRelease(cf_path);

                    if !stream.is_null() {
                        let rl = CFRunLoopGetCurrent();
                        rl_clone.store(rl as usize as u64, Ordering::SeqCst);
                        // Guard against drop() firing before run_loop_ptr was published.
                        if !stop_clone.load(Ordering::SeqCst) {
                            FSEventStreamScheduleWithRunLoop(stream, rl, kCFRunLoopDefaultMode);
                            if FSEventStreamStart(stream) {
                                if !stop_clone.load(Ordering::SeqCst) {
                                    CFRunLoopRun();
                                }
                                FSEventStreamStop(stream);
                            }
                            FSEventStreamInvalidate(stream);
                        }
                        FSEventStreamRelease(stream);
                    }

                    drop(Box::from_raw(state_ptr));
                }
            })
            .map_err(|e| HostError::Other(format!("spawning FSEvents thread: {e}")))?;

        Ok(Self {
            rx: Mutex::new(rx),
            last_event_id,
            run_loop_ptr,
            stop_requested,
            thread: Some(thread),
        })
    }

    /// Returns the latest observed `FSEventStreamEventId` to persist in SQLite `cursor.watcher_token`.
    pub fn latest_event_id(&self) -> u64 {
        self.last_event_id.load(Ordering::SeqCst)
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
        self.stop_requested.store(true, Ordering::SeqCst);
        #[cfg(target_os = "macos")]
        {
            let ptr = self.run_loop_ptr.load(Ordering::SeqCst) as usize as *mut c_void;
            if !ptr.is_null() {
                unsafe { CFRunLoopStop(ptr) };
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}
