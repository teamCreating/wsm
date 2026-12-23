//! A display shares the session's task IDs and wakeups. The queue owns each
//! committed image until its consumer acknowledges or disconnects.
use super::*;
use crate::ipc::display::{Display, View};
use crate::surface::SurfaceDesc;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

const MAX_SURFACES: usize = 4096;
const MAX_SURFACE_BYTES: usize = 1024 * 1024 * 1024;
const MAX_FRAMES: usize = 3;
const MAX_CURSOR_EDGE: u32 = 256;
const NO_SPACE: u32 = 3;
const TIMED_OUT: u32 = 49;

#[derive(Default)]
pub(super) struct DisplayState {
    pub(super) last: Option<crate::surface::Presentation>,
    pub(super) last_cursor: Option<crate::surface::CursorPresentation>,
    next_id: u32,
    next_frame: u64,
    surfaces: BTreeMap<u32, Entry>,
    ports: BTreeMap<Id, u32>,
    frames: VecDeque<Image>,
}

struct Entry {
    desc: SurfaceDesc,
    mapping: SharedMapping,
    state: SharedMapping,
    refs: BTreeMap<Id, u32>,
    port: Option<Id>,
    writer: Option<Id>,
    pending: bool,
}

struct Image {
    id: u32,
    producer_pid: u32,
    serial: u64,
    snapshot: SharedMapping,
    reader: Option<Id>,
}

impl Entry {
    fn seed(&self) -> &AtomicU32 {
        // Offset 12 is the aligned generation field in the shared state page.
        unsafe { AtomicU32::from_ptr(self.state.page_ptr(0).add(12).cast()) }
    }

    fn unused(&self) -> bool {
        self.refs.is_empty() && self.port.is_none() && !self.pending
    }

    fn forget(&mut self, task: Id) {
        self.refs.remove(&task);
        if self.writer == Some(task) {
            self.writer = None;
        }
    }
}

impl DisplayState {
    fn record_cursor(&mut self, task: Id, surface: u32, destination: Option<[i32; 4]>) {
        self.last_cursor = Some(crate::surface::CursorPresentation {
            serial: self.last_cursor.map_or(1, |c| c.serial + 1),
            producer_pid: task as u32,
            surface,
            destination,
        });
    }

    pub(super) fn mappings(&self) -> usize {
        2 * self.surfaces.len() + self.frames.len()
    }

    pub(super) fn port_ids(&self) -> impl Iterator<Item = &Id> {
        self.ports.keys()
    }

    pub(super) fn is_surface_port(&self, id: Id) -> bool {
        self.ports.contains_key(&id)
    }

    pub(super) fn drop_port(&mut self, port: Id) {
        if let Some(id) = self.ports.remove(&port) {
            let entry = self.surfaces.get_mut(&id).unwrap();
            entry.port = None;
            if entry.unused() {
                self.surfaces.remove(&id);
            }
        }
    }

    pub(super) fn detach(&mut self, task: Id) {
        if self.frames.front().is_some_and(|f| f.reader == Some(task)) {
            self.complete();
        }
        self.surfaces.retain(|_, entry| {
            entry.forget(task);
            !entry.unused()
        });
    }

    fn complete(&mut self) {
        let frame = self.frames.pop_front().unwrap();
        let entry = self.surfaces.get_mut(&frame.id).unwrap();
        entry.pending = false;
        if entry.unused() {
            self.surfaces.remove(&frame.id);
        }
    }

    fn owned(&mut self, task: Id, id: u32) -> Kr<&mut Entry> {
        let entry = self.surfaces.get_mut(&id).ok_or(INVALID_NAME)?;
        if !entry.refs.contains_key(&task) {
            return Err(INVALID_RIGHT);
        }
        Ok(entry)
    }

    fn lookup(&mut self, task: Id, id: u32) -> Kr<Reply> {
        let entry = self.surfaces.get_mut(&id).ok_or(INVALID_NAME)?;
        let refs = entry.refs.entry(task).or_default();
        *refs = refs.checked_add(1).ok_or(NO_SPACE)?;
        Ok(Reply::Surface(View {
            id,
            desc: entry.desc.clone(),
            name: entry.mapping.name().into(),
            state: entry.state.name().into(),
        }))
    }

    fn create(&mut self, task: Id, desc: SurfaceDesc) -> Kr<Reply> {
        let len = desc.allocation_size().ok_or(4u32)?;
        if self.surfaces.len() >= MAX_SURFACES
            || self
                .surfaces
                .values()
                .map(|e| e.mapping.len())
                .sum::<usize>()
                + len
                > MAX_SURFACE_BYTES
        {
            return Err(NO_SPACE);
        }
        let id = self.next_id.checked_add(1).ok_or(NO_SPACE)?;
        let mapping = SharedMapping::create(len).map_err(|_| NO_SPACE)?;
        let state = SharedMapping::create(0x4000).map_err(|_| NO_SPACE)?;
        // Shared IOSurface state is initialized before publication to any client.
        unsafe {
            let base = state.page_ptr(0);
            base.cast::<u64>().write(0x100001000 + id as u64);
            base.add(12).cast::<u32>().write(1);
            base.add(45).write(1);
        }
        self.next_id = id;
        self.surfaces.insert(
            id,
            Entry {
                desc,
                mapping,
                state,
                refs: BTreeMap::new(),
                port: None,
                writer: None,
                pending: false,
            },
        );
        self.lookup(task, id)
    }

    fn swap(&mut self, task: Id, producer_pid: u32, id: u32) -> Kr<Reply> {
        if self.frames.len() >= MAX_FRAMES {
            return Err(NO_SPACE);
        }
        let serial = self.next_frame.checked_add(1).ok_or(NO_SPACE)?;
        let entry = self.owned(task, id)?;
        if entry.pending || entry.writer.is_some_and(|owner| owner != task) {
            return Err(TIMED_OUT);
        }
        // A producer may have imported the section into multiple guest VMs.
        // Keep committed pixels stable even if a stale writable alias is used.
        let len = entry.mapping.len();
        let snapshot = SharedMapping::create(len).map_err(|_| NO_SPACE)?;
        unsafe {
            std::ptr::copy_nonoverlapping(entry.mapping.page_ptr(0), snapshot.page_ptr(0), len);
        }
        entry.writer = None;
        entry.pending = true;
        self.next_frame = serial;
        self.frames.push_back(Image {
            id,
            producer_pid,
            serial,
            snapshot,
            reader: None,
        });
        Ok(Reply::Serial(serial))
    }
}

impl Kernel {
    pub(super) fn display(
        &self,
        mut state: MutexGuard<State>,
        task: Id,
        req: Display,
    ) -> Kr<Reply> {
        let mut deadline = None;
        loop {
            if !state.tasks.contains_key(&task) {
                return Err(37);
            }
            let display = &mut state.display;
            let timeout = match req {
                Display::Create(desc) => return display.create(task, desc),
                Display::Lookup(id) => return display.lookup(task, id),
                Display::Port(id) => {
                    let port = match display.owned(task, id)?.port {
                        Some(port) => port,
                        None => {
                            let port = state.port(Port::default());
                            state.display.ports.insert(port, id);
                            state.display.surfaces.get_mut(&id).unwrap().port = Some(port);
                            port
                        }
                    };
                    return state
                        .copyout_send(task, port)
                        .map(|name| Reply::Value(Ok(name)));
                }
                Display::LookupPort(name) => {
                    let port = state.space(task).copy_send(name)?;
                    let id = *state.display.ports.get(&port).ok_or(INVALID_RIGHT)?;
                    return state.display.lookup(task, id);
                }
                Display::Release(id) => {
                    let entry = display.owned(task, id)?;
                    let count = entry.refs.get_mut(&task).unwrap();
                    *count -= 1;
                    if *count == 0 {
                        entry.forget(task);
                    }
                    if entry.unused() {
                        display.surfaces.remove(&id);
                    }
                    break;
                }
                Display::Lock(id, timeout) => {
                    let entry = display.owned(task, id)?;
                    if entry.writer == Some(task) {
                        return Err(INVALID_RIGHT);
                    }
                    if !entry.pending && entry.writer.is_none() {
                        entry.writer = Some(task);
                        return Ok(Reply::Value(Ok(entry.seed().load(Ordering::Acquire))));
                    }
                    timeout
                }
                Display::Unlock(id, modified) => {
                    let entry = display.owned(task, id)?;
                    if entry.writer != Some(task) {
                        return Err(INVALID_RIGHT);
                    }
                    let seed = if modified {
                        entry.seed().fetch_add(1, Ordering::AcqRel).wrapping_add(1)
                    } else {
                        entry.seed().load(Ordering::Acquire)
                    };
                    entry.writer = None;
                    return Ok(Reply::Value(Ok(seed)));
                }
                Display::Swap(id) => {
                    let pid = if state.init == Some(task) {
                        1
                    } else {
                        task as u32
                    };
                    return state.display.swap(task, pid, id);
                }
                Display::Acquire(timeout) => {
                    if let Some(frame) = display.frames.front_mut()
                        && frame.reader.is_none()
                    {
                        frame.reader = Some(task);
                        let view = View {
                            id: frame.id,
                            desc: display.surfaces[&frame.id].desc.clone(),
                            name: frame.snapshot.name().into(),
                            state: String::new(),
                        };
                        return Ok(Reply::Frame(Some((view, frame.serial, frame.producer_pid))));
                    }
                    timeout
                }
                Display::Finish(serial) => {
                    if !display
                        .frames
                        .front()
                        .is_some_and(|f| f.reader == Some(task) && f.serial == serial)
                    {
                        return Err(INVALID_RIGHT);
                    }
                    display.complete();
                    break;
                }
                Display::UseCount(id, increment) => {
                    let entry = display.owned(task, id)?;
                    // The state mapping lives for this entire operation. IOSurface
                    // uses a naturally aligned 64-bit use count at byte 24.
                    let count =
                        unsafe { AtomicU64::from_ptr(entry.state.page_ptr(0).add(24).cast()) };
                    count
                        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                            if increment {
                                old.checked_add(1)
                            } else {
                                old.checked_sub(1)
                            }
                        })
                        .map_err(|_| 4u32)?;
                    break;
                }
            };
            let end = *deadline
                .get_or_insert_with(|| Instant::now() + Duration::from_millis(timeout as u64));
            if Instant::now() >= end {
                return match req {
                    Display::Acquire(_) => Ok(Reply::Frame(None)),
                    _ => Err(TIMED_OUT),
                };
            }
            state = self.wait(state, Some(end));
        }
        Ok(Reply::Value(Ok(0)))
    }
}

// GPU work never holds the Mach namespace mutex. Taking the presentation
// mutex first also orders independent producers' submissions.
#[derive(Default)]
pub(super) struct Presenter {
    window: Option<(u32, u32, wsm_display::Window)>,
    gpu: Option<wsm_vgpu::Reims>,
    desktop: Option<DesktopFrame>,
    snapshot: Vec<u8>,
    completed: u64,
    nonuniform: bool,
    nonuniform_count: u64,
    widespread: bool,
    widespread_count: u64,
    cursor: Option<(u32, u32, Vec<u8>)>,
    capture_dir: Option<PathBuf>,
}

struct DesktopFrame {
    width: u32,
    height: u32,
    source: Vec<u8>,
    rendered: Vec<u8>,
}

// Opt-in snapshots of the exact, tightly packed BGRA8 image handed to DXGI.
// One file per selected serial, even if several milestones coincide.
fn capture_frame(dir: &Path, serial: u64, w: u32, h: u32, bgra: &[u8]) -> std::io::Result<()> {
    let path = dir.join(format!("wsm-{}-frame-{serial:06}.bmp", std::process::id()));
    let mut file = std::fs::File::create_new(&path)?;
    // BITMAPFILEHEADER + BITMAPINFOHEADER. Negative height stores top row first.
    let mut header = [0u8; 54];
    header[..2].copy_from_slice(b"BM");
    let size = bgra.len() as u32;
    for (offset, value) in [
        (2, 54 + size),
        (10, 54),
        (14, 40),
        (18, w),
        (22, (-(h as i32)) as u32),
        (26, 1 | (32 << 16)),
        (34, size),
    ] {
        header[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    file.write_all(&header)?;
    file.write_all(bgra)?;
    eprintln!(
        "[wsm] captured desktop frame {serial} at {}",
        path.display()
    );
    Ok(())
}

// Return (nonuniform, widespread) for a tightly packed desktop, ignoring alpha.
fn color_variation(width: u32, bgra: &[u8]) -> (bool, bool) {
    let first = &bgra[..3];
    let Some(diff) = bgra.chunks_exact(4).position(|p| &p[..3] != first) else {
        return (false, false);
    };
    let width = width as usize;
    let limit = MAX_CURSOR_EDGE as usize;
    let stride = width * 4;
    // For each possible background, bound all other colors. Only the first
    // and last differing pixel in each row can expand the horizontal bounds.
    let spans = |background: &[u8], first_row: usize| {
        let (mut left, mut right) = (width, 0);
        let rows = bgra[first_row * stride..].chunks_exact(stride);
        for (dy, row) in rows.enumerate() {
            let differs = |p: &[u8]| &p[..3] != background;
            if let Some(x) = row.chunks_exact(4).position(differs) {
                if dy >= limit {
                    return true;
                }
                left = left.min(x);
                right = right.max(row.chunks_exact(4).rposition(differs).unwrap());
                if right - left >= limit {
                    return true;
                }
            }
        }
        false
    };
    // Whenever the desktop exceeds one cursor, at least one opposite
    // corner must be background. The cursor can cover the first pixel.
    let last = &bgra[bgra.len() - 4..][..3];
    let widespread = spans(first, diff / width) && (last == first || spans(last, 0));
    (true, widespread)
}

impl Presenter {
    fn record_desktop(&mut self, width: u32, bgra: &[u8]) {
        (self.nonuniform, self.widespread) = color_variation(width, bgra);
        self.record_repeat();
    }

    fn record_repeat(&mut self) {
        self.nonuniform_count += u64::from(self.nonuniform);
        self.widespread_count += u64::from(self.widespread);
        self.completed += 1;
    }

    fn capture_due(&self) -> bool {
        self.completed == 1
            || self.nonuniform && matches!(self.nonuniform_count, 1 | 8 | 64)
            || self.widespread && matches!(self.widespread_count, 1 | 8 | 64)
    }

    fn submit(
        &mut self,
        kernel: &Arc<Kernel>,
        desc: &SurfaceDesc,
        pixels: &[u8],
        cursor: bool,
    ) -> Result<(), String> {
        let plane = desc.planes[0];
        let (w, h) = (plane.width, plane.height);
        if desc.format != crate::surface::BGRA {
            return Err(format!("unsupported scanout format {:#010x}", desc.format));
        }
        let pitch = w as usize * 4;
        let rows = pixels[plane.offset as usize..]
            .chunks_exact(plane.stride as usize)
            .take(h as usize)
            .map(|row| &row[..pitch]);
        if !cursor
            && let Some(previous) = &self.desktop
            && (w, h) == (previous.width, previous.height)
            && rows.clone().eq(previous.source.chunks_exact(pitch))
        {
            // Byte-identical desktop frames need no GPU upload or conversion.
            // The cached output still belongs to this successful guest submission.
            if self.window.as_ref().is_none_or(|(_, _, window)| window.is_closed()) {
                return Err("WSM window closed".into());
            }
            self.record_repeat();
            self.capture_desktop(kernel);
            return Ok(());
        }
        let mut packed = vec![0; pitch * h as usize];
        for (dst, src) in packed.chunks_exact_mut(pitch).zip(rows) {
            dst.copy_from_slice(src);
        }
        if cursor {
            if w > MAX_CURSOR_EDGE || h > MAX_CURSOR_EDGE {
                return Err("cursor exceeds 256x256".into());
            }
            if let Some((_, _, window)) = &mut self.window {
                window.cursor(w, h, &packed)?;
            }
            self.cursor = Some((w, h, packed));
            return Ok(());
        }
        if self.gpu.is_none() {
            self.gpu = wsm_vgpu::Reims::from_env()?;
        }
        let gpu = self
            .gpu
            .as_mut()
            .ok_or("set WSM_REIMS_DLL for Phase 5 display")?;
        let mut rendered = vec![0; packed.len()];
        gpu.blit(w, h, w * 4, &packed, &mut rendered)?;
        if !matches!(self.window,Some((a,b,_)) if (a,b)==(w,h)) {
            let weak = Arc::downgrade(kernel);
            let mut window = wsm_display::Window::open(w, h, move |event| {
                if let Some(kernel) = weak.upgrade() {
                    kernel.input(event);
                }
            })?;
            if let Some((cw, ch, bytes)) = &self.cursor {
                window.cursor(*cw, *ch, bytes)?;
            }
            self.window = Some((w, h, window));
        }
        self.window.as_mut().unwrap().2.present(&rendered)?;
        self.record_desktop(w, &rendered);
        self.desktop = Some(DesktopFrame {
            width: w,
            height: h,
            source: packed,
            rendered,
        });
        self.capture_desktop(kernel);
        Ok(())
    }

    fn capture_desktop(&mut self, kernel: &Kernel) {
        if self.completed == 1 {
            self.capture_dir = std::env::var_os("WSM_CAPTURE_FRAMES_DIR")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from);
        }
        if let (Some(dir), Some(frame)) = (&self.capture_dir, &self.desktop)
            && (kernel.capture_next.swap(false, Ordering::Relaxed) || self.capture_due())
            && let Err(error) = capture_frame(
                dir,
                self.completed,
                frame.width,
                frame.height,
                &frame.rendered,
            )
        {
            eprintln!(
                "[wsm] disabling frame capture at {}: {error}",
                dir.display()
            );
            self.capture_dir = None;
        }
    }
}

impl Kernel {
    pub(super) fn present(
        self: &Arc<Self>,
        task: Id,
        id: u32,
        cursor: bool,
        destination: Option<[i32; 4]>,
    ) -> Kr<()> {
        let mut presenter = self.presenter.lock().unwrap();
        if cursor && id == 0 {
            if let Some((_, _, window)) = presenter.window.as_mut() {
                window.cursor(0, 0, &[]).map_err(|_| 5u32)?;
            }
            presenter.cursor = Some((0, 0, Vec::new()));
            self.state
                .lock()
                .unwrap()
                .display
                .record_cursor(task, 0, destination);
            return Ok(());
        }
        let (desc, pixels, image) = {
            let mut state = self.state.lock().unwrap();
            let image = state
                .tasks
                .get(&task)
                .ok_or(INVALID_NAME)?
                .image
                .as_ref()
                .map(|v| v.0.clone())
                .unwrap_or_default();
            let entry = state.display.owned(task, id)?;
            if entry.pending || entry.writer.is_some() {
                return Err(TIMED_OUT);
            }
            entry.pending = true;
            let mut pixels = if cursor {
                Vec::new()
            } else {
                std::mem::take(&mut presenter.snapshot)
            };
            pixels.resize(entry.mapping.len(), 0);
            // The guest retains writable aliases. Only present the snapshot.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    entry.mapping.page_ptr(0),
                    pixels.as_mut_ptr(),
                    pixels.len(),
                );
            }
            (entry.desc.clone(), pixels, image)
        };
        let result = presenter.submit(self, &desc, &pixels, cursor);
        if !cursor {
            presenter.snapshot = pixels;
        }
        let mut state = self.state.lock().unwrap();
        // Pending keeps the backing alive even on simultaneous disconnect.
        let entry = state.display.surfaces.get_mut(&id).unwrap();
        entry.pending = false;
        if entry.unused() {
            state.display.surfaces.remove(&id);
        }
        self.changed.notify_all();
        match result {
            Ok(()) => {
                if cursor {
                    state.display.record_cursor(task, id, destination);
                } else {
                    let plane = desc.planes[0];
                    state.display.last = Some(crate::surface::Presentation {
                        serial: presenter.completed,
                        producer_pid: task as u32,
                        image: image.clone(),
                        surface: id,
                        width: plane.width,
                        height: plane.height,
                        nonuniform: presenter.nonuniform,
                        nonuniform_count: presenter.nonuniform_count,
                        widespread: presenter.widespread,
                        widespread_count: presenter.widespread_count,
                    });
                }
                if !cursor && presenter.completed == 1 {
                    eprintln!(
                        "[wsm] reims-vgpu -> DXGI Present frame=1 pid={task} image={image} IOSurfaceID={id} {}x{}",
                        desc.planes[0].width, desc.planes[0].height
                    );
                }
                Ok(())
            }
            Err(e) => {
                eprintln!("[wsm] display pid={task} IOSurfaceID={id} failed: {e}");
                Err(5)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_variation_ignores_alpha_and_excludes_a_cursor_covering_either_corner() {
        const SIDE: usize = 513;
        let mut pixels = vec![0; SIDE * SIDE * 4];
        pixels[3] = 255;
        assert_eq!(color_variation(SIDE as u32, &pixels), (false, false));
        for origin in [0, 120, SIDE - 256] {
            pixels.fill(0);
            let start = (origin * SIDE + origin) * 4;
            // A multicolored 256×256 sprite, including its extreme pixels.
            pixels[start] = 1;
            pixels[start + (255 * SIDE + 255) * 4 + 1] = 2;
            pixels[start + (80 * SIDE + 40) * 4 + 2] = 3;
            assert_eq!(color_variation(SIDE as u32, &pixels), (true, false));
        }
        for delta in [256, 256 * SIDE] {
            pixels.fill(0);
            pixels[4] = 1;
            pixels[4 + delta * 4] = 1;
            assert_eq!(color_variation(SIDE as u32, &pixels), (true, true));
        }
        // Even when the first pixel differs from the last, neither corner
        // color explains a desktop with two widely separated details.
        pixels[0] = 2;
        assert_eq!(color_variation(SIDE as u32, &pixels), (true, true));
    }

    #[test]
    fn capture_milestones_follow_both_counts_without_repeating_on_solid_frames() {
        let mut presenter = Presenter::default();
        let mut pixels = [0; 520 * 4];
        presenter.record_desktop(520, &pixels);
        assert!(presenter.capture_due());
        pixels[0] = 1;
        for widespread in [false, true] {
            if widespread {
                pixels[300 * 4] = 2;
            }
            for n in 1..=65 {
                presenter.record_desktop(520, &pixels);
                assert_eq!(presenter.widespread, widespread);
                assert_eq!(presenter.capture_due(), matches!(n, 1 | 8 | 64));
                presenter.record_desktop(520, &[0; 520 * 4]);
                assert!(!presenter.capture_due());
            }
        }
        assert_eq!(presenter.completed, 261);
        assert_eq!(presenter.nonuniform_count, 130);
        assert_eq!(presenter.widespread_count, 65);
    }

    #[test]
    fn bmp_retains_top_down_rows_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let pixels = [1, 2, 3, 255, 4, 5, 6, 0];
        capture_frame(dir.path(), 17, 1, 2, &pixels).unwrap();
        assert_eq!(
            capture_frame(dir.path(), 17, 1, 2, &[0; 8])
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::AlreadyExists
        );
        let path = dir
            .path()
            .read_dir()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let bmp = std::fs::read(path).unwrap();
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(&bmp[2..6], &62u32.to_le_bytes());
        assert_eq!(&bmp[10..14], &54u32.to_le_bytes());
        assert_eq!(&bmp[18..22], &1u32.to_le_bytes());
        assert_eq!(&bmp[22..26], &(-2i32).to_le_bytes());
        assert_eq!(&bmp[26..30], &[1, 0, 32, 0]);
        assert_eq!(&bmp[54..], &pixels);
    }
}
