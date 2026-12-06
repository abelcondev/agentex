//! Debug snapshots of the app's own window, for visual QA without screen
//! recording permission: macOS lets a process capture its own windows.
//!
//! With `AGENTEX_SNAPSHOT=/path/shot.png` set, the frontmost window of this
//! process is written to that path about once a second.

use std::ffi::{CString, c_void};
use std::path::{Path, PathBuf};
use std::time::Duration;

const INTERVAL: Duration = Duration::from_secs(1);

/// Starts the snapshot thread if `AGENTEX_SNAPSHOT` is set.
pub fn start_from_env() {
    let Some(path) = std::env::var_os("AGENTEX_SNAPSHOT").map(PathBuf::from) else {
        return;
    };
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(INTERVAL);
            if let Err(e) = capture(&path) {
                eprintln!("snapshot: {e}");
            }
        }
    });
}

#[cfg(target_os = "macos")]
fn capture(path: &Path) -> Result<(), String> {
    use ffi::*;
    unsafe {
        let Some(window) = own_window() else {
            return Err("no window yet".into());
        };
        let image = CGWindowListCreateImage(
            CGRect::NULL,
            LIST_INCLUDING_WINDOW,
            window,
            IMAGE_BOUNDS_IGNORE_FRAMING | IMAGE_BEST_RESOLUTION,
        );
        if image.is_null() {
            return Err("could not capture the window".into());
        }
        let tmp = path.with_extension("tmp.png");
        let result = write_png(image, &tmp);
        CGImageRelease(image);
        result?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    }
}

#[cfg(not(target_os = "macos"))]
fn capture(_path: &Path) -> Result<(), String> {
    Err("snapshots are only supported on macOS".into())
}

/// The id of this process's frontmost on-screen window at the normal level.
#[cfg(target_os = "macos")]
unsafe fn own_window() -> Option<u32> {
    use ffi::*;
    unsafe {
        let pid = std::process::id() as i64;
        let list = CGWindowListCopyWindowInfo(LIST_ON_SCREEN_ONLY | LIST_EXCLUDE_DESKTOP, 0);
        if list.is_null() {
            return None;
        }
        let k_pid = cfstr("kCGWindowOwnerPID");
        let k_num = cfstr("kCGWindowNumber");
        let k_layer = cfstr("kCGWindowLayer");
        let mut found = None;
        for i in 0..CFArrayGetCount(list) {
            let info = CFArrayGetValueAtIndex(list, i);
            let num = |key| {
                let v = CFDictionaryGetValue(info, key);
                let mut out: i64 = 0;
                (!v.is_null() && CFNumberGetValue(v, NUMBER_SINT64, &mut out as *mut _ as _))
                    .then_some(out)
            };
            if num(k_pid) == Some(pid) && num(k_layer) == Some(0) {
                found = num(k_num).map(|n| n as u32);
                break;
            }
        }
        CFRelease(k_pid);
        CFRelease(k_num);
        CFRelease(k_layer);
        CFRelease(list);
        found
    }
}

#[cfg(target_os = "macos")]
unsafe fn write_png(image: *const c_void, path: &Path) -> Result<(), String> {
    use ffi::*;
    unsafe {
        let bytes = path.to_string_lossy();
        let url = CFURLCreateFromFileSystemRepresentation(
            std::ptr::null(),
            bytes.as_ptr(),
            bytes.len() as isize,
            false,
        );
        let png = cfstr("public.png");
        let dest = CGImageDestinationCreateWithURL(url, png, 1, std::ptr::null());
        CFRelease(png);
        CFRelease(url);
        if dest.is_null() {
            return Err(format!("cannot write {}", path.display()));
        }
        CGImageDestinationAddImage(dest, image, std::ptr::null());
        let ok = CGImageDestinationFinalize(dest);
        CFRelease(dest);
        if ok {
            Ok(())
        } else {
            Err(format!("cannot encode {}", path.display()))
        }
    }
}

#[cfg(target_os = "macos")]
unsafe fn cfstr(s: &str) -> *const c_void {
    let c = CString::new(s).expect("no NUL");
    unsafe { ffi::CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), ffi::UTF8) }
}

#[cfg(target_os = "macos")]
#[allow(non_snake_case)]
mod ffi {
    use std::ffi::{c_char, c_void};

    pub type Ref = *const c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CGRect {
        pub x: f64,
        pub y: f64,
        pub w: f64,
        pub h: f64,
    }

    impl CGRect {
        /// `CGRectNull`: capture the window's own bounds.
        pub const NULL: CGRect = CGRect {
            x: f64::INFINITY,
            y: f64::INFINITY,
            w: 0.0,
            h: 0.0,
        };
    }

    pub const LIST_ON_SCREEN_ONLY: u32 = 1 << 0;
    pub const LIST_INCLUDING_WINDOW: u32 = 1 << 3;
    pub const LIST_EXCLUDE_DESKTOP: u32 = 1 << 4;
    pub const IMAGE_BOUNDS_IGNORE_FRAMING: u32 = 1 << 0;
    pub const IMAGE_BEST_RESOLUTION: u32 = 1 << 3;
    pub const NUMBER_SINT64: isize = 4;
    pub const UTF8: u32 = 0x0800_0100;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        pub fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> Ref;
        pub fn CGWindowListCreateImage(bounds: CGRect, option: u32, window: u32, image: u32)
        -> Ref;
        pub fn CGImageRelease(image: Ref);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub fn CFRelease(cf: Ref);
        pub fn CFArrayGetCount(array: Ref) -> isize;
        pub fn CFArrayGetValueAtIndex(array: Ref, ix: isize) -> Ref;
        pub fn CFDictionaryGetValue(dict: Ref, key: Ref) -> Ref;
        pub fn CFNumberGetValue(number: Ref, kind: isize, out: *mut c_void) -> bool;
        pub fn CFStringCreateWithCString(alloc: Ref, s: *const c_char, encoding: u32) -> Ref;
        pub fn CFURLCreateFromFileSystemRepresentation(
            alloc: Ref,
            buf: *const u8,
            len: isize,
            is_dir: bool,
        ) -> Ref;
    }

    #[link(name = "ImageIO", kind = "framework")]
    unsafe extern "C" {
        pub fn CGImageDestinationCreateWithURL(url: Ref, kind: Ref, count: usize, opts: Ref)
        -> Ref;
        pub fn CGImageDestinationAddImage(dest: Ref, image: Ref, props: Ref);
        pub fn CGImageDestinationFinalize(dest: Ref) -> bool;
    }
}
