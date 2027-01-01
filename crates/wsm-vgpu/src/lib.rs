//! Host end of WSM's optional reims-vgpu bridge. The bridge has a separate
//! toolchain and dependency graph. See scripts/build-vgpu.ps1.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::{os::windows::ffi::OsStrExt, path::Path, sync::OnceLock};
use windows_sys::Win32::{
    Foundation::FreeLibrary,
    System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
};

type Submit = unsafe extern "C" fn(u32, u32, u32, *const u8, *mut u8) -> i32;
type Control = unsafe extern "C" fn(u32, u32, *const u8, usize, *mut u8, usize) -> i32;
static BACKEND: OnceLock<(std::path::PathBuf, Submit, Option<Control>)> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Context {
    pub id: u32,
    pub va_base: u64,
    pub va_span: u64,
}

pub struct Reims {
    submit: Submit,
    dispatch: Option<Control>,
}

impl Reims {
    /// Absence of WSM_REIMS_DLL leaves the regular display path untouched.
    /// A requested backend is mandatory, including after initialisation.
    pub fn from_env() -> Result<Option<Self>, String> {
        std::env::var_os("WSM_REIMS_DLL")
            .map(|path| Self::load(Path::new(&path)))
            .transpose()
    }

    /// Load the bridge from a trusted absolute host path, including in a
    /// short-lived launcher probe with no inherited WSM environment.
    pub fn load(path: &Path) -> Result<Self, String> {
        if !path.is_absolute() {
            return Err("WSM_REIMS_DLL must be an absolute path".into());
        }
        let path = path
            .canonicalize()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if BACKEND.get().is_none() {
            let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            // Explicit trusted host configuration only. The guest cannot name
            // a DLL. Keep one reference for process-wide reims OS callbacks.
            unsafe {
                let module = LoadLibraryExW(
                    name.as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                );
                if module.is_null() {
                    return Err(format!(
                        "{}: {}",
                        path.display(),
                        std::io::Error::last_os_error()
                    ));
                }
                let Some(proc) = GetProcAddress(module, c"wsm_reims_bgra_v1".as_ptr().cast())
                else {
                    FreeLibrary(module);
                    return Err("WSM_REIMS_DLL lacks wsm_reims_bgra_v1".into());
                };
                let submit =
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, Submit>(proc);
                let dispatch =
                    GetProcAddress(module, c"wsm_reims_control_v1".as_ptr().cast()).map(|proc| {
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, Control>(proc)
                    });
                if BACKEND.set((path.clone(), submit, dispatch)).is_err() {
                    FreeLibrary(module);
                }
            }
        }
        let (loaded, submit, dispatch) = BACKEND.get().unwrap();
        if *loaded != path {
            return Err("cannot change the reims-vgpu DLL in a live process".into());
        }
        Ok(Self {
            submit: *submit,
            dispatch: *dispatch,
        })
    }

    fn request(&self, op: u32, arg: u32, data: &[u8], capacity: usize) -> Result<Vec<u8>, String> {
        let dispatch = self
            .dispatch
            .ok_or("WSM_REIMS_DLL lacks wsm_reims_control_v1")?;
        let mut result = vec![0u8; capacity];
        // SAFETY: these distinct buffers cover their advertised lengths and
        // remain alive for this synchronous operation.
        let n = unsafe {
            dispatch(
                op,
                arg,
                data.as_ptr(),
                data.len(),
                result.as_mut_ptr(),
                capacity,
            )
        };
        if n < 0 || n as usize > capacity {
            return Err(format!("reims-vgpu operation {op} failed (code {n})"));
        }
        result.truncate(n as usize);
        Ok(result)
    }

    fn words<const N: usize>(&self, op: u32) -> Result<[u64; N], String> {
        let bytes = self.request(op, 0, &[], N * 8)?;
        if bytes.len() != N * 8 {
            return Err("short reims-vgpu response".into());
        }
        Ok(std::array::from_fn(|i| {
            u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap())
        }))
    }

    /// Native RgfxDeviceInfo wire record from BAR 2.
    pub fn device_info(&mut self) -> Result<Vec<u8>, String> {
        self.request(1, 0, &[], 32768)
    }
    pub fn open_context(&mut self) -> Result<Context, String> {
        let [id, va_base, va_span] = self.words(2)?;
        Ok(Context {
            id: id as u32,
            va_base,
            va_span,
        })
    }
    pub fn close_context(&mut self, context: u32) -> Result<(), String> {
        self.request(3, context, &[], 0).map(drop)
    }
    /// Send one complete wire command. Unanswered commands yield an empty vector.
    pub fn control(&mut self, context: u32, message: &[u8]) -> Result<Vec<u8>, String> {
        self.request(4, context, message, 32768)
    }
    /// Process-local BAR 2 storage owned by the process-wide device. The caller
    /// must synchronize all access with the GPU and leave ring zero private.
    pub fn region(&mut self) -> Result<(*mut u8, usize), String> {
        let [ptr, len] = self.words(5)?;
        Ok((ptr as *mut u8, len as usize))
    }
    /// Negotiated RGFX feature words (LO, HI, EXT).
    pub fn features(&mut self) -> Result<[u32; 3], String> {
        Ok(self.words::<3>(6)?.map(|v| v as u32))
    }
    pub fn doorbell(&mut self, ring: u32) -> Result<(), String> {
        self.request(7, ring, &[], 0).map(drop)
    }

    /// Process one BGRA8 plane at byte offset zero. Only active pixels
    /// are written. The caller holds the frame lease until this returns.
    pub fn blit(
        &mut self,
        width: u32,
        height: u32,
        stride: u32,
        pixels: &[u8],
        output: &mut [u8],
    ) -> Result<(), String> {
        let size = u64::from(stride) * u64::from(height);
        if !(1..=16384).contains(&width)
            || !(1..=16384).contains(&height)
            || stride < width * 4
            || size > 256 * 1024 * 1024
            || size > pixels.len().min(output.len()) as u64
        {
            return Err("invalid reims-vgpu BGRA8 layout".into());
        }
        // Both buffers are disjoint and cover every row for the synchronous call.
        let code =
            unsafe { (self.submit)(width, height, stride, pixels.as_ptr(), output.as_mut_ptr()) };
        if code != 0 {
            return Err(format!("reims-vgpu blit failed (code {code})"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Serialize Vulkan initialization across ignored tests in the same process:
    // `wsm_reims_bgra_v1` and `GraphicsDevice::new` use separate RtPlatform
    // instances whose concurrent `vkEnumerateInstanceExtensionProperties` calls
    // race in the Windows Vulkan loader (VK_INCOMPLETE / HostResources -2).
    static VULKAN_TEST: Mutex<()> = Mutex::new(());

    #[test]
    fn rejects_relative_dll() {
        assert!(Reims::load(Path::new("wsm_reims.dll")).is_err());
    }

    #[test]
    #[ignore = "requires a Vulkan GPU and WSM_REIMS_DLL, see docs/reims-vgpu.md"]
    fn native_control_and_context_lifetime() {
        let _guard = VULKAN_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let mut gpu = Reims::from_env().unwrap().expect("WSM_REIMS_DLL");
        let info = gpu.device_info().unwrap();
        assert_eq!(info.len(), 11672);
        assert_eq!(info[..4], 3u32.to_le_bytes());
        assert_ne!(gpu.features().unwrap(), [0; 3]);
        let (base, size) = gpu.region().unwrap();
        assert_eq!(size, 1 << 30);
        assert!(!base.is_null());
        let first = gpu.open_context().unwrap();
        let next = gpu.open_context().unwrap();
        assert_ne!(first.id, next.id);
        assert_eq!(first.va_base + first.va_span, next.va_base);
        let packet = |kind: u32, payload: &[u64]| {
            let mut bytes = kind.to_le_bytes().to_vec();
            bytes.extend((16 + 8 * payload.len() as u32).to_le_bytes());
            bytes.extend(42u64.to_le_bytes());
            bytes.extend(payload.iter().flat_map(|v| v.to_le_bytes()));
            bytes
        };
        let id = first.id;
        let obj = (u64::from(id) << 40) | 1;
        // A missing no-copy buffer reports NOT_FOUND plus a null address.
        let missing = packet(0x23d, &[obj + 3]);
        assert_eq!(gpu.control(id, &missing).unwrap(), packet(0x100, &[4, 0]));
        let lookup = packet(0x213, &[obj + 4, 32, 0, 0, 0, 0]);
        assert_eq!(gpu.control(id, &lookup).unwrap(), packet(0x100, &[4]));
        let grant = packet(0x2f3, &[id.into(), 0x08400000, 0x40000]);
        assert!(gpu.control(id, &grant).unwrap().is_empty());
        let overlap = packet(0x2f3, &[next.id.into(), 0x08410000, 0x40000]);
        assert!(gpu.control(next.id, &overlap).is_err());
        let cursor = packet(0x2f3, &[id.into(), 0x3ffc0000, 0x40000]);
        assert!(gpu.control(id, &cursor).is_err());
        let queue = packet(0x200, &[obj, 0x08400000, 0x08420000, 0x800000008000, 0]);
        assert!(gpu.control(next.id, &queue).is_err());
        let response = gpu.control(id, &queue).unwrap();
        assert_eq!(response, packet(0x100, &[0]));
        // The host copies the first library chunk and acknowledges it
        // through the BAR. A non-final chunk has no control-ring reply.
        let ack = 0x0841_0100;
        let chunk = packet(
            0x212,
            &[obj + 4, 0x0841_0000, 16, 32, 0, ack, 77, 0, 0, 0, 0, 0],
        );
        assert!(gpu.control(id, &chunk).unwrap().is_empty());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        // SAFETY: a reserved, 8-byte aligned word in our granted BAR block.
        let word = unsafe { std::sync::atomic::AtomicU64::from_ptr(base.add(ack as usize).cast()) };
        while word.load(std::sync::atomic::Ordering::Acquire) != 77 {
            assert!(
                std::time::Instant::now() < deadline,
                "library copy timed out"
            );
            std::thread::yield_now();
        }
        // An out-of-order final chunk gets an INVALID_ARGUMENT completion.
        let bad = packet(
            0x212,
            &[obj + 4, 0x0841_0000, 8, 32, 24, ack, 78, 0, 0, 0, 0, 0],
        );
        assert_eq!(gpu.control(id, &bad).unwrap(), packet(0x100, &[3]));
        // Submit a guest-encoded blit into the new queue. Its destination is
        // an independent Shared buffer granted from BAR 2, outside both rings.
        let offset = 0x08440000;
        let block = [id.into(), offset, 0x10000];
        gpu.control(id, &packet(0x2f3, &block)).unwrap();
        let buffer = obj + 1;
        gpu.control(
            id,
            &packet(0x205, &[buffer, first.va_base, offset, 0x10000, 0]),
        )
        .unwrap();
        let begin = (8u64 << 32) | 3;
        let fill = (40u64 << 32) | 0x3009;
        let end = (8u64 << 32) | 4;
        let cb = packet(
            0x300,
            &[obj, obj + 2, 56, begin, fill, buffer, 0, 4096, 0xa5, end],
        );
        // SAFETY: the queue and buffer blocks are granted to this test
        // only. Publish with release ordering and acquire the completion
        // before observing the GPU's writes or reusing any ring storage.
        unsafe {
            use std::sync::atomic::{AtomicU64, Ordering};
            let submit = base.add(0x08400000);
            let complete = base.add(0x08420000);
            std::ptr::copy_nonoverlapping(cb.as_ptr(), submit.add(256), cb.len());
            AtomicU64::from_ptr(submit.cast()).store(cb.len() as u64, Ordering::SeqCst);
            gpu.doorbell(0x08400000).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let mut taken = 0;
            loop {
                assert!(
                    std::time::Instant::now() < deadline,
                    "queue completion timed out"
                );
                let produced =
                    AtomicU64::from_ptr(complete.cast()).load(Ordering::Acquire) as usize;
                if produced == taken {
                    std::thread::yield_now();
                    continue;
                }
                assert!((taken + 16..=32768).contains(&produced));
                let ptr = complete.add(256 + taken);
                let kind = ptr.cast::<u32>().read_unaligned();
                let size = ptr.add(4).cast::<u32>().read_unaligned() as usize;
                assert!((16..=produced - taken).contains(&size));
                if kind == 0x400 {
                    assert!(size >= 48);
                    assert_eq!(ptr.add(16).cast::<u64>().read_unaligned(), obj + 2);
                    assert_eq!(ptr.add(40).cast::<u32>().read_unaligned(), 0);
                }
                taken += size;
                AtomicU64::from_ptr(complete.add(64).cast()).store(taken as u64, Ordering::Release);
                if kind == 0x400 {
                    break;
                }
            }
            let result = std::slice::from_raw_parts(base.add(offset as usize), 4096);
            assert!(result.iter().all(|&byte| byte == 0xa5));
        }
        gpu.control(id, &packet(0x201, &[buffer])).unwrap();
        assert_eq!(
            gpu.control(id, &packet(0x2f2, &block)).unwrap(),
            packet(0x100, &[0])
        );
        assert!(gpu.control(id, &packet(0x201, &[obj])).unwrap().is_empty());
        let release = packet(0x2f2, &[id.into(), 0x08400000, 0x40000]);
        assert_eq!(gpu.control(id, &release).unwrap(), packet(0x100, &[0]));
        let command = packet(1, &[]);
        for _ in 0..2050 {
            let displays = gpu.control(id, &command).unwrap();
            assert_eq!(displays[0..4], 0x101u32.to_le_bytes());
            assert_eq!(displays[8..16], 42u64.to_le_bytes());
        }
        gpu.close_context(first.id).unwrap();
        assert!(gpu.control(first.id, &command).is_err());
        gpu.close_context(next.id).unwrap();
    }

    #[test]
    #[ignore = "requires a Vulkan GPU and WSM_REIMS_DLL, see docs/reims-vgpu.md"]
    fn reims_vulkan_bgra_blit() {
        let _guard = VULKAN_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let mut gpu = Reims::from_env().unwrap().expect("WSM_REIMS_DLL");
        for (width, height, stride) in [(17, 11, 91), (17, 11, 68), (1280, 720, 5120), (1, 1, 4)] {
            let size = (stride * height) as usize;
            let src: Vec<_> = (0..size)
                .map(|i| (i * 67 + stride as usize) as u8)
                .collect();
            let mut out = vec![0xa5; size];
            assert!(
                gpu.blit(width, height, stride, &src[1..], &mut out)
                    .is_err()
            );
            assert!(
                gpu.blit(width, height, stride, &src, &mut out[1..])
                    .is_err()
            );
            assert!(
                gpu.blit(width, height, width * 4 - 1, &src, &mut out)
                    .is_err()
            );
            assert!(gpu.blit(u32::MAX, height, stride, &src, &mut out).is_err());
            assert!(gpu.blit(width, 0, stride, &src, &mut out).is_err());
            gpu.blit(width, height, stride, &src, &mut out).unwrap();
            let row = width as usize * 4;
            for (a, b) in src
                .chunks_exact(stride as usize)
                .zip(out.chunks_exact(stride as usize))
            {
                assert_eq!(&a[..row], &b[..row]);
                assert!(b[row..].iter().all(|&v| v == 0xa5));
            }
        }
    }
}
