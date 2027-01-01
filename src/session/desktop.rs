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
    marker_seen: AtomicBool,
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
            marker_seen: AtomicBool::new(false),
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
        // Catch a marker written just before exit, still under the volume lock.
        self.observe_setup_marker(&data);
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

    /// Session-local evidence only. Neither bit implies a usable login.
    /// The UI thread never waits for a worker or performs filesystem I/O.
    pub fn setup(&self) -> u32 {
        u32::from(self.kernel.setup_started())
            | (u32::from(self.marker_seen.load(Ordering::Relaxed)) << 1)
    }

    pub(super) fn observe_setup_marker(&self, data: &Path) {
        if !self.marker_seen.load(Ordering::Relaxed) {
            self.observe_marker_file(&data.join("private/var/db/.AppleSetupDone"));
        }
    }

    fn observe_marker_file(&self, marker: &Path) {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        // Data is canonical and pinned. Reject redirected ancestors and links,
        // and treat missing or unreadable metadata as absence of evidence.
        if let Ok(meta) = marker.symlink_metadata()
            && meta.is_file()
            && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && marker.canonicalize().is_ok_and(|path| path == marker)
        {
            self.marker_seen.store(true, Ordering::Relaxed);
        }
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
    fn setup_requires_execution_of_an_exact_image_and_is_session_local() {
        use crate::ipc::{Reply, Request, SETUP_ASSISTANT, SETUP_SPRINGBOARD};

        for path in [SETUP_SPRINGBOARD, SETUP_ASSISTANT] {
            let host = DesktopHost::new(UnusedPanel);
            let kernel = &host.kernel;
            let task = kernel.attach();
            let other = kernel.attach();
            assert_eq!(host.setup(), 0);
            kernel.dispatch(task, Request::SetImage("/tmp/Setup Assistant".into(), 1, 1));
            assert!(matches!(
                kernel.dispatch(task, Request::SetupStarted),
                Reply::Value(Err(_))
            ));
            kernel.dispatch(task, Request::SetImage(path.into(), 1, 1));
            kernel.dispatch(other, Request::SetupStarted);
            assert_eq!(host.setup(), 0);
            assert!(matches!(
                kernel.dispatch(task, Request::SetupStarted),
                Reply::Value(Ok(0))
            ));
            kernel.dispatch(task, Request::SetupExit(0));
            kernel.detach(task);
            kernel.detach(other);
            assert_eq!(host.setup(), 1);
            assert_eq!(DesktopHost::new(UnusedPanel).setup(), 0);
        }
    }

    #[test]
    fn setup_marker_observation_is_read_only_and_independent_of_process_state() {
        use crate::ipc::{Request, SETUP_ASSISTANT};

        let root = tempfile::tempdir().unwrap();
        let data = root.path().canonicalize().unwrap();
        let host = DesktopHost::new(UnusedPanel);
        host.observe_setup_marker(&data);
        assert!(fs::read_dir(&data).unwrap().next().is_none());
        let db = data.join("private/var/db");
        fs::create_dir_all(&db).unwrap();
        host.observe_marker_file(&db);
        // Exercise the positive metadata check with an unrelated file.
        let probe = db.join("probe");
        fs::write(&probe, b"untouched").unwrap();
        host.observe_setup_marker(&data);
        assert_eq!(host.setup(), 0);
        host.observe_marker_file(&probe);
        assert_eq!(host.setup(), 2);
        assert_eq!(fs::read(&probe).unwrap(), b"untouched");
        fs::remove_file(&probe).unwrap();
        host.observe_setup_marker(&data);
        assert_eq!(host.setup(), 2);
        let task = host.kernel.attach();
        host.kernel
            .dispatch(task, Request::SetImage(SETUP_ASSISTANT.into(), 1, 1));
        host.kernel.dispatch(task, Request::SetupStarted);
        host.kernel.detach(task);
        assert_eq!(host.setup(), 3);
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
