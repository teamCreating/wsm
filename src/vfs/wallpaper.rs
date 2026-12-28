//! Cache only the firmware's stock still, at the virtual display's pixel size.
//! LoginUIKit still builds the windows and composites all login content.
use super::{GuestVfs, checked_child};
use jpeg_decoder::{Decoder, PixelFormat};
use std::io::{BufReader, Write};

pub(super) const SELECTOR: &str = "/System/Library/CoreServices/DefaultDesktop.heic";
const AGENT: &str = "/System/Library/Frameworks/Security.framework/Versions/A/MachServices/SecurityAgent.bundle/Contents/MacOS/SecurityAgent";
const HEIC: &str = "/System/Library/Wallpapers/.default/DefaultAerial.heic";
const JPEG: &str = "/System/Library/Wallpapers/.default/DefaultAerial.jpg";
const WIDTH: u16 = 1920;
const HEIGHT: u16 = 1080;
pub(super) const SIZE: u64 = 54 + WIDTH as u64 * HEIGHT as u64 * 3;

impl GuestVfs {
    pub(crate) fn configure_login_wallpaper(&mut self, image: &str) {
        self.login_wallpaper = None;
        if self.plugin_root.is_some()
            && image == AGENT
            && self.index.symlink_target(SELECTOR) == Some(HEIC)
            && self
                .index
                .symlink_target("/System/Library/CoreServices/DefaultBackground.jpg")
                == Some(JPEG)
        {
            self.login_wallpaper = self.decode_wallpaper();
        }
    }

    fn decode_wallpaper(&self) -> Option<tempfile::NamedTempFile> {
        let src = checked_child(&self.rootfs_dir, &self.index.lookup(JPEG)?.host_rel_path).ok()?;
        let mut decoder = Decoder::new(BufReader::new(std::fs::File::open(src).ok()?));
        decoder.read_info().ok()?;
        let info = decoder.info()?;
        if (info.width, info.height, info.pixel_format) != (3840, 2160, PixelFormat::RGB24)
            || decoder.scale(WIDTH, HEIGHT).ok()? != (WIDTH, HEIGHT)
        {
            return None;
        }
        let mut pixels = decoder.decode().ok()?;
        if pixels.len() as u64 + 54 != SIZE {
            return None;
        }
        for pixel in pixels.chunks_exact_mut(3) {
            pixel.swap(0, 2);
        }
        // Top-down BGR24 DIB. Each 1920 pixel scanline is already DWORD aligned.
        let mut header = [0u8; 54];
        header[..2].copy_from_slice(b"BM");
        for (at, value) in [
            (2, SIZE as i32),
            (10, 54),
            (14, 40),
            (18, WIDTH.into()),
            (22, -i32::from(HEIGHT)),
            (26, 1 | 24 << 16),
        ] {
            header[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        // A session may terminate this worker without running destructors.
        // Windows removes the file after the last guest handle closes.
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;
        let mut file = tempfile::Builder::new()
            .make(|path| {
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
                    .open(path)
            })
            .ok()?;
        file.write_all(&header).ok()?;
        file.write_all(&pixels).ok()?;
        Some(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::{FsMetaEntry, FsMetaIndex, S_IFLNK, S_IFREG};

    #[test]
    fn unavailable_or_malformed_still_keeps_the_original_link() {
        let runtime = tempfile::tempdir().unwrap();
        let entry = |name: &str, target: &str| FsMetaEntry {
            guest_path: name.into(),
            host_rel_path: name[1..].into(),
            mode: if target.is_empty() { S_IFREG } else { S_IFLNK } | 0o444,
            symlink_target: target.into(),
            uid: 0,
            gid: 0,
            size: 0,
            bsd_flags: 0,
            xattrs: Default::default(),
        };
        let entries = vec![
            entry(SELECTOR, HEIC),
            entry("/System/Library/CoreServices/DefaultBackground.jpg", JPEG),
            entry(JPEG, ""),
        ];
        FsMetaIndex { entries }
            .write_to_file(runtime.path().join("fsmeta.bin"))
            .unwrap();
        let mut vfs = GuestVfs::open(runtime.path()).unwrap();
        vfs.plugin_root = Some(runtime.path().to_owned());
        let path = vfs.rootfs_dir.join(&JPEG[1..]);
        for malformed in [false, true] {
            if malformed {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, b"no jpeg").unwrap();
            }
            vfs.configure_login_wallpaper(AGENT);
            assert_eq!(vfs.read_symlink_direct(SELECTOR).as_deref(), Some(HEIC));
        }
    }

    #[test]
    #[ignore = "requires the prepared stock wallpaper pair"]
    fn decoded_stock_still_is_local_to_security_agent() {
        let runtime = std::env::var_os("WSM_RUNTIME_DIR").unwrap_or_else(|| "runtime-out".into());
        let mut vfs = GuestVfs::open(runtime).unwrap();
        vfs.plugin_root = Some(vfs.runtime_dir.clone());
        vfs.configure_login_wallpaper(AGENT);
        let st = vfs.stat("/", SELECTOR, true).unwrap();
        assert_eq!(st.size, SIZE);
        let path = st.host_path.unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len() as u64, SIZE);
        assert_eq!(&bytes[..2], b"BM");
        assert_eq!(
            vfs.for_exec().read_symlink_direct(SELECTOR).as_deref(),
            Some(HEIC)
        );
        vfs.configure_login_wallpaper("/usr/libexec/xpcproxy");
        assert!(!path.exists());
        assert_eq!(vfs.read_symlink_direct(SELECTOR).as_deref(), Some(HEIC));
    }
}
