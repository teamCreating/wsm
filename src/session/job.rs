//! Only the session owner keeps a handle open. Workers join before running
//! guest code and their descendants inherit job membership automatically.
use std::env;
use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::Command;
use std::ptr;
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, OpenJobObjectW,
    SetInformationJobObject,
};
use windows_sys::Win32::System::SystemServices::JOB_OBJECT_ASSIGN_PROCESS;
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const JOB_ENV: &str = "WSM_SESSION_JOB";

fn wide(name: &OsStr) -> Vec<u16> {
    name.encode_wide().chain([0]).collect()
}

pub(super) struct WorkerJob {
    owner: OwnedHandle,
    name: String,
}

impl WorkerJob {
    pub(super) fn new() -> io::Result<Self> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
        let id = u128::from_be_bytes(bytes);
        let name = format!(r"Local\wsm-{id:032x}");
        let wide_name = wide(name.as_ref());
        let raw = unsafe { CreateJobObjectW(ptr::null(), wide_name.as_ptr()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let owner = unsafe { OwnedHandle::from_raw_handle(raw) };
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if unsafe {
            SetInformationJobObject(
                owner.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                ptr::from_ref(&limits).cast(),
                size_of_val(&limits) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { owner, name })
    }

    pub(super) fn configure(&self, cmd: &mut Command) {
        cmd.env(JOB_ENV, &self.name);
    }

    /// The embedded supervisor can outlive the workers. Do not signal
    /// completion to the launcher while descendants may still write Data.
    pub(super) fn drain(&self) -> io::Result<()> {
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
            QueryInformationJobObject, TerminateJobObject,
        };
        let job = self.owner.as_raw_handle();
        if unsafe { TerminateJobObject(job, 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        loop {
            let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            if unsafe {
                QueryInformationJobObject(
                    job,
                    JobObjectBasicAccountingInformation,
                    ptr::from_mut(&mut info).cast(),
                    size_of_val(&info) as u32,
                    ptr::null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            if info.ActiveProcesses == 0 {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

pub(super) fn join_from_env() -> io::Result<()> {
    let Some(name) = env::var_os(JOB_ENV) else {
        // Direct connections to an independently managed wsm-sessiond.
        return Ok(());
    };
    let wide_name = wide(&name);
    let raw = unsafe { OpenJobObjectW(JOB_OBJECT_ASSIGN_PROCESS, 0, wide_name.as_ptr()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
