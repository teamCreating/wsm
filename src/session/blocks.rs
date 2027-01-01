//! A session shares unlinked translations, never a process's live JIT. The
//! optional on-disk profile contains only A64 location descriptors (PC + FPCR).
use crate::commpage::HostClock;
use crate::dynarmic::DynarmicCpu;
use crate::shared::SharedMapping;
use crate::vm::{PROT_EXEC, PROT_READ, VmSpace};
use std::env;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use wsm_dynarmic_sys as ffi;

const SECTION: &str = "WSM_SESSION_BLOCKS";
const SIZE: usize = 768 << 20;
const MAX_LOCATIONS: usize = 2 << 20;
const PC_MASK: u64 = (1 << 56) - 1;
const FPCR_MASK: u64 = 0x07c8_0000 << 37;

pub(super) struct Cache(Option<SharedMapping>);

// Most daemons translate tens of MiB of startup code, then spend their
// lifetime in a small event loop. Release private code when a substantial
// JIT has gone idle. A busy GUI process outgrows the window and opts out.
pub(crate) struct IdleWindow {
    start: Option<std::time::Instant>,
    waiting: std::time::Duration,
}

impl IdleWindow {
    pub(crate) fn new() -> Self {
        Self {
            start: worker_cache().map(|_| std::time::Instant::now()),
            waiting: Default::default(),
        }
    }

    pub(crate) fn trim(&mut self, before: std::time::Instant) -> bool {
        let Some(start) = self.start else {
            return false;
        };
        let now = std::time::Instant::now();
        self.waiting += now - before;
        let total = now - start;
        if total.as_millis() < 450 {
            return false;
        }
        let hits = unsafe { ffi::wsm_dynarmic_cache_hits() };
        let idle = self.waiting >= total * 8 / 10 && hits >= 24000;
        self.start = (hits < 130000).then_some(now);
        self.waiting = Default::default();
        idle && hits < 130000
    }
}

impl Cache {
    pub(super) fn new(phase5: bool) -> Self {
        Self(
            if phase5
                && env::var_os("WSM_REIMS_DLL").is_some()
                && env::var_os("WSM_DISABLE_BLOCK_CACHE").is_none()
            {
                SharedMapping::create(SIZE).ok()
            } else {
                None
            },
        )
    }

    pub(super) fn configure(&self, cmd: &mut Command) {
        cmd.env_remove(SECTION);
        if let Some(cache) = &self.0 {
            cmd.env(SECTION, cache.name());
        }
    }
}

pub(crate) fn worker_cache() -> Option<&'static SharedMapping> {
    static CACHE: OnceLock<Option<SharedMapping>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let name = env::var(SECTION).ok()?;
            SharedMapping::open(&name, SIZE).ok()
        })
        .as_ref()
}

fn profile() -> Option<PathBuf> {
    env::var_os("WSM_REIMS_DLL")?;
    profile_path(
        env::var_os("WSM_GRAPHICS_CACHE"),
        env::var_os("LOCALAPPDATA"),
    )
}

fn profile_path(
    explicit: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(path) = explicit {
        let path = PathBuf::from(path);
        // Invalid private paths must never fall back to a shared profile.
        return (path.is_absolute() && path.file_name().is_some()).then_some(path);
    }
    Some(PathBuf::from(home?).join("WSM").join("graphics-v1.pcs"))
}

#[test]
fn private_profiles_do_not_fall_back_to_the_shared_cache() {
    let home = || Some(std::ffi::OsString::from(r"C:\test"));
    let path = PathBuf::from(r"D:\测试\Cache\build\graphics-v1.pcs");
    assert_eq!(profile_path(Some(path.clone().into()), None), Some(path));
    assert_eq!(profile_path(Some("relative.pcs".into()), home()), None);
    assert_eq!(profile_path(Some("".into()), home()), None);
    assert_eq!(
        profile_path(None, home()),
        Some(PathBuf::from(r"C:\test\WSM\graphics-v1.pcs"))
    );
}

impl Drop for Cache {
    fn drop(&mut self) {
        let (Some(cache), Some(path)) = (&self.0, profile()) else {
            return;
        };
        let mut locations = Vec::<u64>::with_capacity(MAX_LOCATIONS);
        // The C++ side acquires each published slot before copying its PC.
        unsafe {
            let n = ffi::wsm_dynarmic_profile(
                cache.page_ptr(0).cast(),
                locations.as_mut_ptr(),
                locations.capacity(),
            );
            locations.set_len(n);
        }
        if locations.len() < 100_000 {
            return;
        }
        locations.sort_unstable();
        let dir = path.parent().unwrap();
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        let Ok(mut file) = tempfile::NamedTempFile::new_in(dir) else {
            return;
        };
        let mut bytes = Vec::with_capacity(8 * locations.len());
        for loc in locations {
            bytes.extend_from_slice(&loc.to_le_bytes());
        }
        if file.write_all(&bytes).is_ok() {
            let _ = file.persist(path);
        }
    }
}

pub(crate) fn precompile(source: &VmSpace) {
    let (Some(_), Some(path)) = (worker_cache(), profile()) else {
        return;
    };
    let Ok(file) = std::fs::File::open(path) else {
        return;
    };
    let mut bytes = Vec::new();
    if file
        .take((MAX_LOCATIONS * 8 + 1) as u64)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return;
    }
    // Profiles are hints only. Reject partial or malformed records before
    // starting any workers. Never map a file or an address from the profile.
    if bytes.is_empty()
        || bytes.len() % 8 != 0
        || !bytes
            .chunks_exact(8)
            .map(|chunk| u64::from_le_bytes(chunk.try_into().unwrap()))
            .is_sorted()
    {
        return;
    }
    let files = source.code_files();
    let workers = std::thread::available_parallelism().map_or(1, |n| (n.get() / 4).clamp(1, 3));
    let bytes = std::sync::Arc::new(bytes);
    for id in 0..workers {
        let files = files.clone();
        let bytes = bytes.clone();
        let _ = std::thread::Builder::new()
            .name("wsm-translate".into())
            .spawn(move || {
                let mut vm = VmSpace::new();
                let rx = PROT_READ | PROT_EXEC;
                for (base, size, file, offset) in files {
                    let _ = vm.map_file_fixed(base, size, file, offset, rx, rx, false);
                }
                let clock = HostClock::new();
                let Ok(mut cpu) = DynarmicCpu::new(&mut vm, &clock, 0) else {
                    return;
                };
                for chunk in bytes.chunks_exact(8).skip(id).step_by(workers) {
                    let loc = u64::from_le_bytes(chunk.try_into().unwrap());
                    if loc & !(PC_MASK | FPCR_MASK) == 0
                        && (loc & PC_MASK) < crate::vm::GUEST_VA_MAX
                        && vm.fetch_code_u32(loc & PC_MASK).is_some()
                    {
                        cpu.pretranslate(&mut vm, &clock, loc);
                    }
                }
            });
    }
}
