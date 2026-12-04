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

//! Safe Rust wrappers over `objc/macos_bridge.m` (`NWPathMonitor`, `IOPSCopyPowerSourcesInfo`,
//! and `NSFileCoordinator` with cancellation timeouts).

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use gdrox_core::{FsError, HostConditions};

/// Default timeout (ms) before cancelling a blocked `NSFileCoordinator` request.
pub const DEFAULT_COORDINATION_TIMEOUT_MS: u64 = 5_000;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn gdrox_nw_monitor_start();
    fn gdrox_nw_monitor_get(out_online: *mut c_int, out_metered: *mut c_int);
    fn gdrox_power_is_on_battery() -> c_int;
    fn gdrox_coordinate_read_without_changes(
        path_utf8: *const c_char,
        timeout_ms: u64,
        cb: extern "C" fn(*mut c_void, *const c_char) -> c_int,
        ctx: *mut c_void,
        cb_rc: *mut c_int,
    ) -> c_int;
    fn gdrox_coordinate_write_for_replacing(
        path_utf8: *const c_char,
        timeout_ms: u64,
        cb: extern "C" fn(*mut c_void, *const c_char) -> c_int,
        ctx: *mut c_void,
        cb_rc: *mut c_int,
    ) -> c_int;
    fn gdrox_coordinate_write_for_moving(
        from_utf8: *const c_char,
        to_utf8: *const c_char,
        timeout_ms: u64,
        cb: extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int,
        ctx: *mut c_void,
        cb_rc: *mut c_int,
    ) -> c_int;
}

pub fn start_network_monitor() {
    #[cfg(target_os = "macos")]
    unsafe {
        gdrox_nw_monitor_start();
    }
}

pub fn query_host_conditions() -> HostConditions {
    #[cfg(target_os = "macos")]
    {
        let mut online: c_int = 1;
        let mut metered: c_int = 0;
        unsafe {
            gdrox_nw_monitor_get(&mut online, &mut metered);
        }
        let on_battery = unsafe { gdrox_power_is_on_battery() } != 0;
        HostConditions {
            network_online: online != 0,
            network_metered: metered != 0,
            on_battery,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        HostConditions {
            network_online: true,
            network_metered: false,
            on_battery: false,
        }
    }
}

#[cfg(target_os = "macos")]
fn path_to_cstr(p: &Path) -> Result<CString, FsError> {
    CString::new(p.as_os_str().as_bytes())
        .map_err(|_| FsError::Io("path contains interior NUL byte".into()))
}

#[cfg(target_os = "macos")]
fn cstr_to_path<'a>(raw: *const c_char) -> &'a Path {
    let bytes = unsafe { CStr::from_ptr(raw) }.to_bytes();
    Path::new(std::ffi::OsStr::from_bytes(bytes))
}

/// Runs `f` inside an `NSFileCoordinator` coordinated read with `.withoutChanges` and a
/// cancellation timeout (so open apps are never forced to save, and hangs return `FsError::Busy`).
pub fn coordinate_read_without_changes<T, F>(
    path: &Path,
    timeout_ms: u64,
    f: F,
) -> Result<T, FsError>
where
    F: FnOnce(&Path) -> Result<T, FsError>,
{
    #[cfg(target_os = "macos")]
    {
        struct State<T, F> {
            func: Option<F>,
            result: Option<Result<T, FsError>>,
        }

        extern "C" fn trampoline<T, F>(ctx: *mut c_void, coord_path: *const c_char) -> c_int
        where
            F: FnOnce(&Path) -> Result<T, FsError>,
        {
            let st = unsafe { &mut *(ctx.cast::<State<T, F>>()) };
            if let Some(func) = st.func.take() {
                let p = cstr_to_path(coord_path);
                let res = func(p);
                let ok = res.is_ok();
                st.result = Some(res);
                if ok { 0 } else { 1 }
            } else {
                1
            }
        }

        let c_path = path_to_cstr(path)?;
        let mut state = State {
            func: Some(f),
            result: None,
        };
        let mut cb_rc: c_int = 0;
        let rc = unsafe {
            gdrox_coordinate_read_without_changes(
                c_path.as_ptr(),
                timeout_ms,
                trampoline::<T, F>,
                (&mut state as *mut State<T, F>).cast(),
                &mut cb_rc,
            )
        };
        match rc {
            0 => state.result.unwrap_or_else(|| {
                Err(FsError::Io(
                    "NSFileCoordinator read accessor produced no result".into(),
                ))
            }),
            -2 => Err(FsError::Busy),
            _ => {
                // If NSFileCoordinator itself errored before invoking accessor (e.g. non-existent
                // path or sandbox quirk), fall back to running `f` directly so caller sees the
                // authentic filesystem error.
                if let Some(func) = state.func.take() {
                    func(path)
                } else {
                    Err(FsError::Io("NSFileCoordinator read failed".into()))
                }
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = timeout_ms;
        f(path)
    }
}

/// Runs `f` inside an `NSFileCoordinator` coordinated write (`WritingForReplacing`) with a
/// cancellation timeout.
pub fn coordinate_write_for_replacing<T, F>(
    path: &Path,
    timeout_ms: u64,
    f: F,
) -> Result<T, FsError>
where
    F: FnOnce(&Path) -> Result<T, FsError>,
{
    #[cfg(target_os = "macos")]
    {
        struct State<T, F> {
            func: Option<F>,
            result: Option<Result<T, FsError>>,
        }

        extern "C" fn trampoline<T, F>(ctx: *mut c_void, coord_path: *const c_char) -> c_int
        where
            F: FnOnce(&Path) -> Result<T, FsError>,
        {
            let st = unsafe { &mut *(ctx.cast::<State<T, F>>()) };
            if let Some(func) = st.func.take() {
                let p = cstr_to_path(coord_path);
                let res = func(p);
                let ok = res.is_ok();
                st.result = Some(res);
                if ok { 0 } else { 1 }
            } else {
                1
            }
        }

        let c_path = path_to_cstr(path)?;
        let mut state = State {
            func: Some(f),
            result: None,
        };
        let mut cb_rc: c_int = 0;
        let rc = unsafe {
            gdrox_coordinate_write_for_replacing(
                c_path.as_ptr(),
                timeout_ms,
                trampoline::<T, F>,
                (&mut state as *mut State<T, F>).cast(),
                &mut cb_rc,
            )
        };
        match rc {
            0 => state.result.unwrap_or_else(|| {
                Err(FsError::Io(
                    "NSFileCoordinator write accessor produced no result".into(),
                ))
            }),
            -2 => Err(FsError::Busy),
            _ => {
                if let Some(func) = state.func.take() {
                    func(path)
                } else {
                    Err(FsError::Io("NSFileCoordinator write failed".into()))
                }
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = timeout_ms;
        f(path)
    }
}

/// Runs `f` inside an `NSFileCoordinator` coordinated move (`WritingForMoving` + `itemAtURL:didMoveToURL:`)
/// with a cancellation timeout.
pub fn coordinate_write_for_moving<T, F>(
    from: &Path,
    to: &Path,
    timeout_ms: u64,
    f: F,
) -> Result<T, FsError>
where
    F: FnOnce(&Path, &Path) -> Result<T, FsError>,
{
    #[cfg(target_os = "macos")]
    {
        struct State<T, F> {
            func: Option<F>,
            result: Option<Result<T, FsError>>,
        }

        extern "C" fn trampoline<T, F>(
            ctx: *mut c_void,
            coord_from: *const c_char,
            coord_to: *const c_char,
        ) -> c_int
        where
            F: FnOnce(&Path, &Path) -> Result<T, FsError>,
        {
            let st = unsafe { &mut *(ctx.cast::<State<T, F>>()) };
            if let Some(func) = st.func.take() {
                let f_path = cstr_to_path(coord_from);
                let t_path = cstr_to_path(coord_to);
                let res = func(f_path, t_path);
                let ok = res.is_ok();
                st.result = Some(res);
                if ok { 0 } else { 1 }
            } else {
                1
            }
        }

        let c_from = path_to_cstr(from)?;
        let c_to = path_to_cstr(to)?;
        let mut state = State {
            func: Some(f),
            result: None,
        };
        let mut cb_rc: c_int = 0;
        let rc = unsafe {
            gdrox_coordinate_write_for_moving(
                c_from.as_ptr(),
                c_to.as_ptr(),
                timeout_ms,
                trampoline::<T, F>,
                (&mut state as *mut State<T, F>).cast(),
                &mut cb_rc,
            )
        };
        match rc {
            0 => state.result.unwrap_or_else(|| {
                Err(FsError::Io(
                    "NSFileCoordinator move accessor produced no result".into(),
                ))
            }),
            -2 => Err(FsError::Busy),
            _ => {
                if let Some(func) = state.func.take() {
                    func(from, to)
                } else {
                    Err(FsError::Io("NSFileCoordinator move failed".into()))
                }
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = timeout_ms;
        f(from, to)
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn large_timeout_clamps_without_overflow_across_all_coordinators() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("coord.txt");
        let moved = tmp.path().join("coord-moved.txt");
        std::fs::write(&file, b"hello").unwrap();

        // Both `u64::MAX` and the smallest value that overflows `int64_t` when multiplied
        // by `NSEC_PER_MSEC` must clamp cleanly instead of firing an immediate cancel.
        let overflow_ms = (i64::MAX as u64 / 1_000_000) + 1;
        for timeout in [u64::MAX, overflow_ms, 0] {
            let read_res = coordinate_read_without_changes(&file, timeout, |p| {
                std::fs::read(p).map_err(|e| FsError::Io(e.to_string()))
            });
            assert_eq!(
                read_res.expect("read coordinator must clamp large timeout instead of cancelling"),
                b"hello"
            );

            let write_res = coordinate_write_for_replacing(&file, timeout, |p| {
                std::fs::write(p, b"hello").map_err(|e| FsError::Io(e.to_string()))
            });
            write_res.expect("write coordinator must clamp large timeout instead of cancelling");

            let move_res = coordinate_write_for_moving(&file, &moved, timeout, |f, t| {
                std::fs::rename(f, t).map_err(|e| FsError::Io(e.to_string()))
            });
            move_res.expect("move coordinator must clamp large timeout instead of cancelling");
            std::fs::rename(&moved, &file).unwrap();
        }
    }

    #[test]
    fn rapid_short_timeout_timer_cancellation_is_memory_safe() {
        let tmp = tempfile::tempdir().unwrap();
        let mut handles = Vec::new();
        for worker in 0..4usize {
            let file = tmp.path().join(format!("race-{worker}.txt"));
            let moved = tmp.path().join(format!("race-{worker}-moved.txt"));
            std::fs::write(&file, b"payload").unwrap();
            handles.push(std::thread::spawn(move || {
                for i in 0..50u64 {
                    let sleep_us = (i % 4) * 400;
                    let _ = coordinate_read_without_changes(&file, 1, |_| {
                        if sleep_us > 0 {
                            std::thread::sleep(Duration::from_micros(sleep_us));
                        }
                        Ok(())
                    });
                    let _ = coordinate_write_for_replacing(&file, 1, |_| {
                        if sleep_us > 0 {
                            std::thread::sleep(Duration::from_micros(sleep_us));
                        }
                        Ok(())
                    });
                    let _ = coordinate_write_for_moving(&file, &moved, 1, |f, t| {
                        std::fs::rename(f, t).map_err(|e| FsError::Io(e.to_string()))
                    });
                    if moved.exists() {
                        std::fs::rename(&moved, &file).unwrap();
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        // Allow any cancelled GCD timer callbacks to drain without touching freed stack memory.
        std::thread::sleep(Duration::from_millis(30));
    }
}
