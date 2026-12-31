//! Darwin pipe(2). Never block the emulation thread on a sibling guest thread.
use super::*;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::ptr::{null, null_mut};
use windows_sys::Win32::System::Pipes::{
    CreatePipe, PIPE_NOWAIT, PeekNamedPipe, SetNamedPipeHandleState,
};

fn pair() -> io::Result<(File, File)> {
    let (mut reader, mut writer) = (null_mut(), null_mut());
    // Handles are non-inheritable. Only spawn's explicit descriptor transfer
    // duplicates them into another worker, preserving EOF on last close.
    if unsafe { CreatePipe(&mut reader, &mut writer, null(), 65536) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreatePipe succeeded and gave us ownership of both handles.
    let pair = unsafe { (File::from_raw_handle(reader), File::from_raw_handle(writer)) };
    for handle in [reader, writer] {
        if unsafe { SetNamedPipeHandleState(handle, &PIPE_NOWAIT, null(), null()) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(pair)
}

pub(super) fn available(reader: &File) -> Option<u32> {
    let mut n = 0;
    let ok = unsafe {
        PeekNamedPipe(
            reader.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut n,
            null_mut(),
        )
    };
    (ok != 0).then_some(n)
}

pub(super) fn read(file: &mut File, buf: &mut [u8]) -> Result<usize, i32> {
    match file.read(buf) {
        // Windows also reports an empty nonblocking byte pipe as a
        // successful zero-byte read. Only a disconnected pipe is EOF.
        Ok(0) if !buf.is_empty() && available(file).is_some() => Err(35),
        Err(e) if e.raw_os_error() == Some(232) => Err(35), // ERROR_NO_DATA
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(0),
        result => result.map_err(files::errno),
    }
}

pub(super) fn write(file: &mut File, data: &[u8]) -> Result<usize, i32> {
    match file.write(data) {
        Ok(0) if !data.is_empty() => Err(35),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe || e.raw_os_error() == Some(232) => Err(32),
        result => result.map_err(files::errno),
    }
}

impl DarwinProcess {
    pub(super) fn sys_pipe(&mut self, options: u32) {
        if options & !0x01000004 != 0 {
            return self.set_bsd_err(EINVAL);
        }
        if self.fds.len() > 10238 {
            return self.set_bsd_err(24);
        }
        let (reader, writer) = match pair() {
            Ok(p) => p,
            Err(e) => return self.set_bsd_err(files::errno(e)),
        };
        let mut install = |file, flags| {
            self.alloc_fd(FdEntry {
                kind: FdKind::Pipe(file),
                flags: flags | (options & 4),
                cloexec: options & 0x01000000 != 0,
            })
        };
        let (r, w) = (install(reader, 0), install(writer, 1));
        // Darwin's libc wrapper stores the two return registers in its array.
        self.set_bsd_ok(r as u64);
        self.ctx.x[1] = w as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anonymous_pipe_delivers_output_and_eof_after_last_writer() {
        let (mut reader, writer) = pair().unwrap();
        let mut dup = writer.try_clone().unwrap();
        drop(writer);
        let mut buf = [0; 16];
        assert_eq!(read(&mut reader, &mut buf), Err(35));
        assert_eq!(write(&mut dup, b"test"), Ok(4));
        assert_eq!(available(&reader), Some(4));
        assert_eq!(read(&mut reader, &mut buf), Ok(4));
        assert_eq!(&buf[..4], b"test");
        drop(dup);
        assert_eq!(read(&mut reader, &mut buf), Ok(0));
        assert_eq!(available(&reader), None);
    }
}
