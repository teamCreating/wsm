//! One embedded desktop per guest process. The supervisor never parses UI
//! arguments or launches another copy of the WinUI executable.
use super::{Kernel, SESSION_ENV, lock_volume, supervise};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use wsm_display::{Composition, InputState, Panel};
use wsm_fwprep::data::pin_data_directory;

#[derive(Debug, PartialEq, Eq)]
pub enum DesktopError {
    Worker,
    Stopped,
    Configuration,
    Data,
    Display,
}

pub struct DesktopHost {
    kernel: Arc<Kernel>,
    target: Arc<Composition>,
    input: Mutex<InputState>,
    started: AtomicBool,
    running: AtomicBool,
    stop: AtomicBool,
}

struct Attached<'a>(&'a DesktopHost);

// The store's preflight and CreateProcess are separate from host startup.
// Reject a changed directory before creating even the lock file. Recheck the
// canonical target under the session lock, and retain both handles until exit.
fn registered_volume(
    runtime: &Path,
    data: &Path,
    expected: &str,
) -> Result<(PathBuf, File, File), DesktopError> {
    let pin = |path: &Path| {
        let (dir, identity) = pin_data_directory(path).map_err(|_| DesktopError::Data)?;
        (identity == expected)
            .then_some(dir)
            .ok_or(DesktopError::Data)
    };
    let dir = pin(data)?;
    let (canonical, lock) = lock_volume(runtime, data, false).map_err(|_| DesktopError::Data)?;
    pin(&canonical)?;
    Ok((canonical, lock, dir))
}

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::Release);
        self.0.kernel.detach_panel();
        self.0.target.clear();
    }
}

impl DesktopHost {
    pub fn new(panel: impl Panel + 'static) -> Self {
        Self {
            kernel: Arc::new(Kernel::default()),
            target: Arc::new(Composition::new(panel)),
            input: Mutex::default(),
            started: AtomicBool::new(false),
            running: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        }
    }

    pub fn run(&self, worker: &Path, runtime: &Path, data: &Path) -> Result<(), DesktopError> {
        if self.started.swap(true, Ordering::AcqRel) {
            return Err(DesktopError::Configuration);
        }
        if self.stop.load(Ordering::Acquire) {
            return Err(DesktopError::Stopped);
        }
        if !worker.is_absolute()
            || !worker.is_file()
            || !runtime.is_absolute()
            || !runtime.is_dir()
            || !data.is_absolute()
            || std::env::var_os(SESSION_ENV).is_some()
        {
            return Err(DesktopError::Configuration);
        }
        let mode = crate::ipc::DisplayMode::from_env().map_err(|_| DesktopError::Configuration)?;
        let identity = std::env::var("WSM_DATA_KEY").map_err(|_| DesktopError::Data)?;
        let (data, _lock, _directory) = registered_volume(runtime, data, &identity)?;
        self.kernel.set_initial_display(mode);
        self.kernel.attach_panel(self.target.clone());
        let _attached = Attached(self);
        self.running.store(true, Ordering::Release);
        let outcome = supervise(
            true,
            Some((runtime, &data)),
            worker,
            &self.kernel,
            Some(self),
        );
        if self.stop.load(Ordering::Acquire) {
            Err(DesktopError::Stopped)
        } else if self.target.failed() {
            Err(DesktopError::Display)
        } else if matches!(outcome, Ok(0)) {
            Ok(())
        } else {
            Err(DesktopError::Worker)
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub(super) fn finished(&self) -> bool {
        self.stop.load(Ordering::Acquire) || self.target.failed()
    }

    pub fn input(&self, message: u32, w: usize, l: isize, width: i32, height: i32) {
        if self.running.load(Ordering::Acquire) && !self.finished() {
            for event in self
                .input
                .lock()
                .unwrap()
                .translate(message, w, l, width, height)
            {
                self.kernel.input(event);
            }
        }
    }

    pub fn preview(&self, dest: &mut [u8], width: u32, height: u32, previous: u64) -> u64 {
        if !self.running.load(Ordering::Acquire) || self.finished() {
            return 0;
        }
        let serial = self.target.preview(dest, width, height, previous);
        if self.running.load(Ordering::Acquire) && !self.finished() {
            serial
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct UnusedPanel;
    impl Panel for UnusedPanel {
        fn bind(&self, _: *mut std::ffi::c_void, _: u32, _: u32) -> bool {
            panic!("cancelled startup reached the panel")
        }
        fn cursor(&self, _: *mut std::ffi::c_void) {
            panic!("cancelled startup reached the cursor")
        }
    }

    #[test]
    fn cancellation_before_start_requires_no_firmware_or_display() {
        let host = DesktopHost::new(UnusedPanel);
        host.stop();
        host.stop();
        let missing = Path::new("");
        assert_eq!(
            host.run(missing, missing, missing),
            Err(DesktopError::Stopped)
        );
        assert_eq!(
            host.run(missing, missing, missing),
            Err(DesktopError::Configuration)
        );
        let mut pixels = [0xab; 4];
        assert_eq!(host.preview(&mut pixels, 1, 1, 0), 0);
        assert_eq!(pixels, [0xab; 4]);
    }

    #[test]
    fn switched_directory_is_rejected_and_active_volume_cannot_move() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime");
        let data = root.path().join("Data");
        let original = root.path().join("offline");
        fs::create_dir(&runtime).unwrap();
        fs::create_dir(&data).unwrap();
        let identity = pin_data_directory(&data).unwrap().1;
        fs::rename(&data, &original).unwrap();
        fs::create_dir(&data).unwrap();
        assert_eq!(
            registered_volume(&runtime, &data, &identity).unwrap_err(),
            DesktopError::Data
        );
        assert!(fs::read_dir(&data).unwrap().next().is_none());
        fs::remove_dir(&data).unwrap();
        fs::rename(&original, &data).unwrap();
        let guard = registered_volume(&runtime, &data, &identity).unwrap();
        assert!(registered_volume(&runtime, &data, &identity).is_err());
        assert!(fs::rename(&data, &original).is_err());
        drop(guard);
        fs::rename(&data, &original).unwrap();
    }

    #[test]
    fn managed_volume_is_required_exclusive_and_external() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime");
        let template = runtime.join("Data");
        fs::create_dir_all(&template).unwrap();
        let data = root.path().join("实例 A").join("Data");
        assert!(lock_volume(&runtime, &data, false).is_err());
        assert!(!data.exists());
        assert!(lock_volume(&runtime, &template, false).is_err());
        assert!(lock_volume(&runtime, root.path(), false).is_err());
        assert!(!template.join(".wsm-session.lock").exists());
        // The CLI can still initialize its old default volume.
        let (_, lock) = lock_volume(&runtime, &data, true).unwrap();
        assert!(lock_volume(&runtime, &data, false).is_err());
        assert!(fs::remove_file(data.join(".wsm-session.lock")).is_err());
        let second = root.path().join("实例 B");
        fs::create_dir(&second).unwrap();
        let (_, _other) = lock_volume(&runtime, &second, false).unwrap();
        drop(lock);
        lock_volume(&runtime, &data, false).unwrap();
    }
}
