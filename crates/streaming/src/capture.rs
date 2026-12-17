//! Safe wrapper around `csrc/capture.c`: PipeWire frames with the cursor drawn in.

use anyhow::{Context, Result};
use std::ffi::{c_int, c_void};
use std::os::fd::{IntoRawFd, OwnedFd};
use std::ptr::NonNull;
use tracing::{error, trace};

/// A screen-cast stream handed out by the desktop portal.
pub struct PipewireSource {
    pub fd: OwnedFd,
    pub node_id: u32,
}

type Callback = extern "C" fn(*mut c_void, c_int, *const c_void, usize);

extern "C" {
    fn se_capture_start(
        fd: c_int, node: u32, width: c_int, height: c_int, fps: c_int,
        cb: Callback, user: *mut c_void,
    ) -> *mut c_void;
    fn se_capture_stop(c: *mut c_void);
}

type FrameFn = Box<dyn FnMut(&[u8]) + Send>;

/// Running capture; stops when dropped.
pub struct Capture {
    raw: NonNull<c_void>,
    /// Owned by us, used by the capture thread until `se_capture_stop` returns.
    user: *mut FrameFn,
}

// The handle is only used to stop the capture, which joins its thread.
unsafe impl Send for Capture {}
unsafe impl Sync for Capture {}

extern "C" fn trampoline(user: *mut c_void, event: c_int, data: *const c_void, size: usize) {
    // SAFETY: C passes `size` valid bytes, and `user` outlives the thread.
    let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, size) };
    if event == 0 {
        let on_frame = unsafe { &mut *(user as *mut FrameFn) };
        on_frame(bytes);
    } else if event == 2 {
        trace!("{}", String::from_utf8_lossy(bytes));
    } else {
        error!("Screen capture: {}", String::from_utf8_lossy(bytes));
    }
}

impl Capture {
    /// `on_frame` gets tightly packed BGRx images on the capture thread.
    pub fn start(
        source: PipewireSource,
        (width, height): (u32, u32),
        fps: u32,
        on_frame: impl FnMut(&[u8]) + Send + 'static,
    ) -> Result<Self> {
        let user = Box::into_raw(Box::new(Box::new(on_frame) as FrameFn));
        // SAFETY: the fd is passed by ownership; `user` is freed only after stop.
        let raw = unsafe {
            se_capture_start(
                source.fd.into_raw_fd(), source.node_id,
                width as c_int, height as c_int, fps.max(1) as c_int,
                trampoline, user as *mut c_void,
            )
        };
        match NonNull::new(raw) {
            Some(raw) => Ok(Self { raw, user }),
            None => {
                drop(unsafe { Box::from_raw(user) });
                None.context("Could not start PipeWire capture")
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: stop joins the thread, after which nothing uses `user`.
        unsafe {
            se_capture_stop(self.raw.as_ptr());
            drop(Box::from_raw(self.user));
        }
    }
}
