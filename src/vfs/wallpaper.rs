//! Cache only the firmware's stock still, at the virtual display's pixel size.
//! LoginUIKit still builds the windows and composites all login content.
use super::{GuestVfs, checked_child};
use crate::ipc::DisplayMode;
use jpeg_decoder::{Decoder, PixelFormat};
use std::io::{BufReader, Write};

pub(super) const SELECTOR: &str = "/System/Library/CoreServices/DefaultDesktop.heic";
const AGENT: &str = "/System/Library/Frameworks/Security.framework/Versions/A/MachServices/SecurityAgent.bundle/Contents/MacOS/SecurityAgent";
const HEIC: &str = "/System/Library/Wallpapers/.default/DefaultAerial.heic";
const JPEG: &str = "/System/Library/Wallpapers/.default/DefaultAerial.jpg";

// Top-down, DWORD-aligned BGR24 DIB. Fill the screen without stretching the
// original still. Pixel centers are mapped through a single centered crop.
fn bitmap(rgb: &[u8], (sw, sh): (u32, u32), (w, h): (u32, u32)) -> Option<Vec<u8>> {
    if [sw, sh, w, h].iter().any(|n| !(1..=3840).contains(n)) || rgb.len() != (sw * sh * 3) as usize
    {
        return None;
    }
    let pitch = (w * 3).next_multiple_of(4);
    let size = 54 + pitch * h;
    let mut bitmap = vec![0; size as usize];
    bitmap[..2].copy_from_slice(b"BM");
    for (at, value) in [
        (2, size as i32),
        (10, 54),
        (14, 40),
        (18, w as i32),
        (22, -(h as i32)),
        (26, 1 | 24 << 16),
        (34, (pitch * h) as i32),
    ] {
        bitmap[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    let step = (sw as f64 / w as f64).min(sh as f64 / h as f64);
    let axis = |src: u32, dst: u32| {
        let start = (src as f64 - step * dst as f64 + step - 1.) * 0.5;
        (0..dst)
            .map(|i| {
                let coord = (start + step * i as f64).clamp(0., (src - 1) as f64);
                let lo = coord as u32;
                let frac = (coord.fract() * 256.).round() as u32;
                (lo, (lo + 1).min(src - 1), frac)
            })
            .collect::<Vec<_>>()
    };
    let xs = axis(sw, w);
    let blend = |a: u32, b: u32, frac: u32| a * (256 - frac) + b * frac;
    for ((y0, y1, fy), row) in axis(sh, h)
        .into_iter()
        .zip(bitmap[54..].chunks_exact_mut(pitch as usize))
    {
        for (&(x0, x1, fx), pixel) in xs.iter().zip(row.chunks_exact_mut(3)) {
            for (channel, out) in pixel.iter_mut().rev().enumerate() {
                let sample = |x, y| u32::from(rgb[((y * sw + x) * 3) as usize + channel]);
                let a = blend(sample(x0, y0), sample(x1, y0), fx);
                let b = blend(sample(x0, y1), sample(x1, y1), fx);
                *out = ((blend(a, b, fy) + 32768) >> 16) as u8;
            }
        }
    }
    Some(bitmap)
}

impl GuestVfs {
    pub(crate) fn configure_login_wallpaper(
        &mut self,
        image: &str,
        mode: impl FnOnce() -> Option<DisplayMode>,
    ) {
        self.login_wallpaper = None;
        if self.plugin_root.is_some()
            && image == AGENT
            && self.index.symlink_target(SELECTOR) == Some(HEIC)
            && self
                .index
                .symlink_target("/System/Library/CoreServices/DefaultBackground.jpg")
                == Some(JPEG)
        {
            self.login_wallpaper = mode().and_then(|mode| self.decode_wallpaper(mode.pixels()));
        }
    }

    fn decode_wallpaper(&self, target: (u32, u32)) -> Option<tempfile::NamedTempFile> {
        let src = checked_child(&self.rootfs_dir, &self.index.lookup(JPEG)?.host_rel_path).ok()?;
        let mut decoder = Decoder::new(BufReader::new(std::fs::File::open(src).ok()?));
        decoder.read_info().ok()?;
        let info = decoder.info()?;
        if (info.width, info.height, info.pixel_format) != (3840, 2160, PixelFormat::RGB24) {
            return None;
        }
        let (sw, sh) = if target.0 <= 1920 && target.1 <= 1080 {
            decoder.scale(1920, 1080).ok()?
        } else {
            (info.width, info.height)
        };
        let pixels = bitmap(&decoder.decode().ok()?, (sw.into(), sh.into()), target)?;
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
            vfs.configure_login_wallpaper(AGENT, || Some(DisplayMode::default()));
            assert_eq!(vfs.read_symlink_direct(SELECTOR).as_deref(), Some(HEIC));
        }
    }

    #[test]
    #[ignore = "requires the prepared stock wallpaper pair"]
    fn decoded_stock_still_is_local_to_security_agent() {
        let runtime = std::env::var_os("WSM_RUNTIME_DIR").unwrap_or_else(|| "runtime-out".into());
        let mut vfs = GuestVfs::open(runtime).unwrap();
        vfs.plugin_root = Some(vfs.runtime_dir.clone());
        vfs.configure_login_wallpaper(AGENT, || Some(DisplayMode::default()));
        let st = vfs.stat("/", SELECTOR, true).unwrap();
        assert_eq!(st.size, 54 + 1920 * 1080 * 3);
        let path = st.host_path.unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len() as u64, st.size);
        assert_eq!(&bytes[..2], b"BM");
        assert_eq!(
            vfs.for_exec().read_symlink_direct(SELECTOR).as_deref(),
            Some(HEIC)
        );
        vfs.configure_login_wallpaper("/usr/libexec/xpcproxy", || None);
        assert!(!path.exists());
        assert_eq!(vfs.read_symlink_direct(SELECTOR).as_deref(), Some(HEIC));
    }

    #[test]
    fn custom_aspect_crops_the_center_and_pads_each_scanline() {
        let pixels = (0..30).collect::<Vec<u8>>();
        let bmp = bitmap(&pixels, (5, 2), (3, 2)).unwrap();
        assert_eq!(bmp.len(), 54 + 2 * 12);
        assert_eq!(&bmp[2..6], &78u32.to_le_bytes());
        assert_eq!(&bmp[18..22], &3u32.to_le_bytes());
        assert_eq!(&bmp[22..26], &(-2i32).to_le_bytes());
        assert_eq!(&bmp[54..66], &[5, 4, 3, 8, 7, 6, 11, 10, 9, 0, 0, 0]);
        assert_eq!(&bmp[66..], &[20, 19, 18, 23, 22, 21, 26, 25, 24, 0, 0, 0]);
        assert!(bitmap(&pixels, (4, 2), (1, 1)).is_none());
    }
}
