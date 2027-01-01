//! In-process desktop host for Wsm.Guest.exe. See launcher/Host.h.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::{
    env,
    ffi::c_void,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    ptr,
};
use wsm::session::{DesktopError, DesktopHost};

type Bind = extern "C" fn(*mut c_void, *mut c_void, u32, u32) -> bool;
type Cursor = extern "C" fn(*mut c_void, *mut c_void);

#[repr(C)]
pub struct WsmCallbacks {
    size: u32,
    version: u32,
    context: *mut c_void,
    bind: Option<Bind>,
    cursor: Option<Cursor>,
}

struct Callbacks {
    context: usize,
    bind: Bind,
    cursor: Cursor,
}

impl wsm_display::Panel for Callbacks {
    fn bind(&self, chain: *mut c_void, width: u32, height: u32) -> bool {
        (self.bind)(self.context as _, chain, width, height)
    }

    fn cursor(&self, image: *mut c_void) {
        (self.cursor)(self.context as _, image);
    }
}

/// # Safety
/// `callbacks` points to at least its size field and to the declared number
/// of valid bytes. Its context remains valid through the end of run.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wsm_host_create(callbacks: *const WsmCallbacks) -> *mut DesktopHost {
    catch_unwind(|| {
        if callbacks.is_null()
            || unsafe { callbacks.cast::<u32>().read() } < size_of::<WsmCallbacks>() as u32
        {
            return ptr::null_mut();
        }
        let args = unsafe { &*callbacks };
        let (1, Some(bind), Some(cursor)) = (args.version, args.bind, args.cursor) else {
            return ptr::null_mut();
        };
        Box::into_raw(Box::new(DesktopHost::new(Callbacks {
            context: args.context as usize,
            bind,
            cursor,
        })))
    })
    .unwrap_or(ptr::null_mut())
}

fn path(variable: &str) -> Result<PathBuf, DesktopError> {
    env::var_os(variable)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or(DesktopError::Configuration)
}

fn run(host: &DesktopHost) -> Result<(), DesktopError> {
    let worker = env::current_exe()
        .map_err(|_| DesktopError::Configuration)?
        .with_file_name("wsm.exe");
    if !path("WSM_REIMS_DLL")?.is_file() || path("WSM_GRAPHICS_CACHE")?.file_name().is_none() {
        return Err(DesktopError::Configuration);
    }
    host.run(&worker, &path("WSM_RUNTIME_DIR")?, &path("WSM_DATA_DIR")?)
}

/// # Safety
/// The handle must remain live throughout this call, including all callbacks.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wsm_host_run(host: *const DesktopHost) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(host) = (unsafe { host.as_ref() }) else {
            return 3;
        };
        match run(host) {
            Ok(()) => 0,
            Err(DesktopError::Worker) => 1,
            Err(DesktopError::Stopped) => 2,
            Err(DesktopError::Configuration) => 3,
            Err(DesktopError::Data) => 4,
            Err(DesktopError::Display) => 5,
        }
    }))
    .unwrap_or(1)
}

/// # Safety
/// The handle must remain live throughout this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wsm_host_stop(host: *const DesktopHost) {
    if let Some(host) = unsafe { host.as_ref() } {
        host.stop();
    }
}

/// # Safety
/// A non-null handle must remain live throughout this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wsm_host_setup(host: *const DesktopHost) -> u32 {
    unsafe { host.as_ref() }.map_or(0, DesktopHost::setup)
}

/// # Safety
/// The handle must remain live throughout this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wsm_host_input(
    host: *const DesktopHost,
    msg: u32,
    w: usize,
    l: isize,
    width: i32,
    height: i32,
) {
    if let Some(host) = unsafe { host.as_ref() } {
        if catch_unwind(AssertUnwindSafe(|| host.input(msg, w, l, width, height))).is_err() {
            host.stop();
        }
    }
}

/// # Safety
/// The handle must be live. The destination must be exclusively writable for
/// the declared width * height * 4 bytes throughout the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wsm_host_preview(
    host: *const DesktopHost,
    bgra: *mut u8,
    width: u32,
    height: u32,
    previous: u64,
) -> u64 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(host) = (unsafe { host.as_ref() }) else {
            return 0;
        };
        if bgra.is_null() || !(1..=1920).contains(&width) || !(1..=1080).contains(&height) {
            return 0;
        }
        let dst = unsafe { std::slice::from_raw_parts_mut(bgra, (width * height * 4) as usize) };
        host.preview(dst, width, height, previous)
    }))
    .unwrap_or(0)
}

/// # Safety
/// The handle must be the original allocation returned by create, released
/// exactly once after every API call and all callbacks have completed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wsm_host_destroy(host: *mut DesktopHost) {
    if !host.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| unsafe { drop(Box::from_raw(host)) }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn bind(_: *mut c_void, _: *mut c_void, _: u32, _: u32) -> bool {
        false
    }
    extern "C" fn cursor(_: *mut c_void, _: *mut c_void) {}

    #[test]
    fn callbacks_require_a_complete_compatible_abi() {
        let mut callbacks = WsmCallbacks {
            size: size_of::<WsmCallbacks>() as u32,
            version: 0,
            context: ptr::null_mut(),
            bind: Some(bind),
            cursor: Some(cursor),
        };
        assert_eq!(callbacks.size, 32);
        unsafe {
            assert!(wsm_host_create(ptr::null()).is_null());
            assert!(wsm_host_create(&callbacks).is_null());
            callbacks.version = 1;
            callbacks.size -= 1;
            assert!(wsm_host_create(&callbacks).is_null());
            callbacks.size += 1;
            let host = wsm_host_create(&callbacks);
            assert!(!host.is_null());
            assert_eq!(wsm_host_setup(ptr::null()), 0);
            assert_eq!(wsm_host_setup(host), 0);
            let mut pixels = [7; 4];
            assert_eq!(wsm_host_preview(host, pixels.as_mut_ptr(), 1, 1, 0), 0);
            assert_eq!(pixels, [7; 4]);
            wsm_host_stop(host);
            wsm_host_destroy(host);
        }
    }
}
