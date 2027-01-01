//! A display shares the session's task IDs and wakeups. The queue owns each
//! committed image until its consumer acknowledges or disconnects.
mod cursor;
use super::*;
use crate::ipc::display::{Display, View};
use crate::surface::SurfaceDesc;
use cursor::{Cursor, ImageRect};
use std::io::{BufWriter, Write};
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
    pub(super) mode: DisplayMode,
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
    image: Option<ImageRect>,
    mapping: Arc<SharedMapping>,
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
                image: None,
                mapping: Arc::new(mapping),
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
    pub(crate) fn set_initial_display(&self, mode: DisplayMode) {
        let mut state = self.state.lock().unwrap();
        debug_assert!(state.tasks.is_empty());
        state.display.mode = mode;
    }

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
                Display::Mode => return Ok(Reply::DisplayMode(display.mode)),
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
                    mark("lock", task, id as Id, 0, 0);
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
                    mark("unlock", task, id as Id, modified as Id, 0);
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
                Display::SetImageOriginAndExtents(id, image) => {
                    let entry = display.owned(task, id)?;
                    entry.image = ImageRect::checked(entry.desc.planes[0], image)?;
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
    target: Target,
    gpu: Option<wsm_vgpu::Reims>,
    desktop: Option<DesktopFrame>,
    snapshot: Vec<u8>,
    readback: Vec<u8>,
    completed: u64,
    nonuniform: bool,
    nonuniform_count: u64,
    widespread: bool,
    widespread_count: u64,
    cursor: Option<Cursor>,
    capture_dir: Option<PathBuf>,
    watch: Option<FrameWatch>,
    pub(super) change_qpc: u64,
}

#[derive(Default)]
enum Target {
    #[default]
    Win32,
    Panel(Arc<wsm_display::Composition>),
    Detached,
}

struct FrameWatch {
    rect: [u32; 4],
    pixels: usize,
    reference: Vec<u8>,
    wait_for_match: bool,
}

impl DesktopFrame {
    fn region(&self, [x, y, w, h]: [u32; 4]) -> Option<impl Iterator<Item = &[u8]>> {
        if w == 0 || h == 0 || x.checked_add(w)? > self.width || y.checked_add(h)? > self.height {
            return None;
        }
        Some(
            self.rendered
                .chunks_exact(self.width as usize * 4)
                .skip(y as usize)
                .take(h as usize)
                .map(move |row| &row[x as usize * 4..(x + w) as usize * 4]),
        )
    }
}

impl FrameWatch {
    fn triggered(&self, frame: &DesktopFrame) -> bool {
        let Some(rows) = frame.region(self.rect) else {
            return false;
        };
        let different = rows
            .flat_map(|row| row.chunks_exact(4))
            .zip(self.reference.chunks_exact(4))
            .filter(|(a, b)| (0..3).any(|i| a[i].abs_diff(b[i]) > 32))
            .nth(self.pixels - 1)
            .is_some();
        different != self.wait_for_match
    }
}

struct DesktopFrame {
    width: u32,
    height: u32,
    source: Vec<u8>,
    rendered: Arc<Vec<u8>>,
}

// Opt-in snapshots of the exact, tightly packed BGRA8 image handed to DXGI.
// One file per selected serial, even if several milestones coincide.
fn capture_frame(dir: &Path, serial: u64, w: u32, h: u32, bgra: &[u8]) -> std::io::Result<()> {
    let path = dir.join(format!("wsm-{}-frame-{serial:06}.webp", std::process::id()));
    let mut rgba = bgra.to_vec();
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }

    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    {
        let mut writer = BufWriter::new(file.as_file_mut());
        image_webp::WebPEncoder::new(&mut writer)
            .encode(&rgba, w, h, image_webp::ColorType::Rgba8)
            .map_err(std::io::Error::other)?;
        writer.flush()?;
    }
    file.persist_noclobber(&path).map_err(|error| error.error)?;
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

// Writable guest aliases preclude borrowing a Rust slice. The section stays
// pinned through submission. Compare live pixels before copying, so a repeat
// (including a cursor position change) never rewrites the scratch buffer.
fn snapshot_plane(
    mapping: &SharedMapping,
    plane: crate::surface::Plane,
    previous: Option<&[u8]>,
    packed: &mut Vec<u8>,
) -> bool {
    unsafe extern "C" {
        fn memcmp(a: *const u8, b: *const u8, len: usize) -> i32;
    }
    let pitch = plane.width as usize * 4;
    let stride = plane.stride as usize;
    let offset = plane.offset as usize;
    let rows = plane.height as usize;
    assert!(pitch <= stride && offset + stride * rows <= mapping.len());
    let len = pitch * rows;
    // SAFETY: the checked plane fits the mapping. Compare only initialized
    // bytes and never alias the independent, host-owned destination.
    unsafe {
        let src = mapping.page_ptr(0).add(offset);
        if let Some(previous) = previous.filter(|bytes| bytes.len() == len) {
            let same = if pitch == stride {
                memcmp(src, previous.as_ptr(), len) == 0
            } else {
                previous
                    .chunks_exact(pitch)
                    .enumerate()
                    .all(|(y, row)| memcmp(src.add(y * stride), row.as_ptr(), pitch) == 0)
            };
            if same {
                return false;
            }
        }
        packed.resize(len, 0);
        if pitch == stride {
            std::ptr::copy_nonoverlapping(src, packed.as_mut_ptr(), packed.len());
        } else {
            for (y, dst) in packed.chunks_exact_mut(pitch).enumerate() {
                std::ptr::copy_nonoverlapping(src.add(y * stride), dst.as_mut_ptr(), pitch);
            }
        }
    }
    true
}

impl Presenter {
    pub(super) fn watch(&mut self, rect: [u32; 4], pixels: u32) -> Kr<u32> {
        if self.capture_dir.is_none() {
            return Err(INVALID_RIGHT);
        }
        if pixels == 0 || pixels > rect[2].saturating_mul(rect[3]) {
            return Err(INVALID_VALUE);
        }
        let rows = self
            .desktop
            .as_ref()
            .and_then(|frame| frame.region(rect))
            .ok_or(INVALID_VALUE)?;
        self.watch = Some(FrameWatch {
            rect,
            pixels: pixels as usize,
            reference: rows.flatten().copied().collect(),
            wait_for_match: false,
        });
        self.change_qpc = 0;
        Ok(0)
    }

    pub(super) fn watch_match(
        &mut self,
        rect: [u32; 4],
        reference: Vec<u8>,
        max_different: u32,
    ) -> Kr<u32> {
        if self.capture_dir.is_none() {
            return Err(INVALID_RIGHT);
        }
        let frame = self.desktop.as_ref().ok_or(INVALID_VALUE)?;
        let area = rect[2].checked_mul(rect[3]).ok_or(INVALID_VALUE)?;
        if frame.region(rect).is_none()
            || reference.len() != area as usize * 4
            || max_different >= area
        {
            return Err(INVALID_VALUE);
        }
        let watch = FrameWatch {
            rect,
            pixels: max_different as usize + 1,
            reference,
            wait_for_match: true,
        };
        if watch.triggered(frame) {
            return Err(INVALID_VALUE);
        }
        if std::env::var_os("WSM_TRACE_BUTTON").is_some() {
            MARKS.lock().unwrap().clear();
            TRACING.store(true, Ordering::Relaxed);
        }
        self.watch = Some(watch);
        self.change_qpc = 0;
        Ok(0)
    }

    fn record_desktop(&mut self, width: u32, bgra: &[u8]) {
        if self.widespread_count >= 64 && width == 1920 && bgra.len() == 1920*1080*4 {
            let lit = bgra.chunks_exact(1920*4).skip(64).take(900).step_by(30)
                .flat_map(|row| row.chunks_exact(4).step_by(32))
                .filter(|p| p[..3].iter().any(|v| *v>32)).count();
            let mut bands = [0usize;5];
            for row in bgra.chunks_exact(1920*4).take(27) {
                for (i,n) in bands.iter_mut().enumerate(){
                    *n+=(i*96+1..(i+1)*96).filter(|x|row[4*x+1].abs_diff(row[4*x-3])>=64).count();
                }
            }
            let menu=bands.iter().filter(|&&n| n>=40).count()>=3;
            let wall=bgra[(135*1920+480)*4..][..3].iter().any(|v| *v>32);
            let now=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros();
            eprintln!("diag-frame {now} {} {lit} {menu} {wall}",self.completed+1);
        }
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

    fn set_cursor(&mut self, cursor: Cursor) -> Result<(), String> {
        if let Some((_, _, window)) = &mut self.window {
            if window.is_closed() {
                return Err("WSM window closed".into());
            }
            if self
                .cursor
                .as_ref()
                .is_none_or(|old| old.image != cursor.image)
            {
                cursor.apply(window)?;
            }
        }
        self.cursor = Some(cursor);
        Ok(())
    }

    fn submit(
        &mut self,
        kernel: &Arc<Kernel>,
        desc: &SurfaceDesc,
        mapping: &SharedMapping,
        cursor: bool,
        image: Option<ImageRect>,
    ) -> Result<(), String> {
        let plane = desc.planes[0];
        let (w, h) = (plane.width, plane.height);
        if desc.format != crate::surface::BGRA {
            return Err(format!("unsupported scanout format {:#010x}", desc.format));
        }
        if cursor {
            if let Some(next) = Cursor::snapshot(mapping, plane, image, self.cursor.as_ref())? {
                self.set_cursor(next)?;
            } else if self
                .window
                .as_ref()
                .is_some_and(|(_, _, window)| window.is_closed())
            {
                return Err("WSM window closed".into());
            }
            return Ok(());
        }
        let previous = self
            .desktop
            .as_ref()
            .filter(|frame| (w, h) == (frame.width, frame.height))
            .map(|frame| frame.source.as_slice());
        mark("scanout", 0, 0, 0, 0);
        if !snapshot_plane(mapping, plane, previous, &mut self.snapshot) {
            // Byte-identical desktop frames need no GPU upload or conversion.
            // The cached output still belongs to this successful guest submission.
            if self.window.as_ref().is_none_or(|(_, _, window)| window.is_closed()) {
                return Err("WSM window closed".into());
            }
            self.record_repeat();
            self.capture_desktop(kernel);
            return Ok(());
        }
        if self.gpu.is_none() {
            self.gpu = wsm_vgpu::Reims::from_env()?;
        }
        let gpu = self
            .gpu
            .as_mut()
            .ok_or("set WSM_REIMS_DLL for Phase 5 display")?;
        self.readback.resize(self.snapshot.len(), 0);
        mark("blit", 0, 0, 0, 0);
        gpu.blit(w, h, w * 4, &self.snapshot, &mut self.readback)?;
        if !matches!(self.window,Some((a,b,_)) if (a,b)==(w,h)) {
            let mut window = match &self.target {
                Target::Win32 => {
                    let weak = Arc::downgrade(kernel);
                    wsm_display::Window::open(w, h, move |event| {
                        if let Some(kernel) = weak.upgrade() {
                            kernel.input(event);
                        }
                    })?
                }
                Target::Panel(panel) => {
                    // Retire the renderer before binding its replacement so a
                    // stale device recovery cannot reclaim the XAML panel.
                    self.window.take();
                    wsm_display::Window::composition(w, h, panel.clone())?
                }
                Target::Detached => return Err("display detached".into()),
            };
            if let Some(cursor) = &self.cursor {
                cursor.apply(&mut window)?;
            }
            self.window = Some((w, h, window));
        }
        mark("dxgi", 0, 0, 0, 0);
        let (rendered, presented) = self
            .window
            .as_mut()
            .unwrap()
            .2
            .present_owned(std::mem::take(&mut self.readback))?;
        self.record_desktop(w, &rendered);
        let frame = DesktopFrame {
            width: w,
            height: h,
            source: std::mem::take(&mut self.snapshot),
            rendered: Arc::new(rendered),
        };
        if let Target::Panel(panel) = &self.target {
            panel.publish(self.completed, w, h, frame.rendered.clone());
        }
        if let Some(watch) = &self.watch
            && watch.triggered(&frame)
        {
            TRACING.store(false, Ordering::Relaxed);
            let mut v = MARKS.lock().unwrap();
            if !v.is_empty() {
                let mut out = format!("timing: {presented}");
                for (q,k,a,b,c,d) in v.drain(..) { out.push_str(&format!(" {q}/{k}/{a}/{b}/{c}/{d}")); }
                use std::io::Write as _;
                let mut file = std::fs::OpenOptions::new().create(true).append(true).open(std::env::var_os("WSM_TRACE_BUTTON").unwrap()).unwrap();
                writeln!(file, "{out}").unwrap();
            }
            self.change_qpc = presented;
            self.watch = None;
        }
        // Keep the last successful pair intact until both GPU stages succeed.
        if let Some(old) = self.desktop.replace(frame) {
            self.snapshot = old.source;
            // A concurrent thumbnail reader can still own the old image.
            self.readback = Arc::try_unwrap(old.rendered).unwrap_or_default();
        }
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
            && (kernel.capture_next.swap(false, Ordering::Relaxed) || self.capture_due() || self.completed % 180 == 0 || (dir.join("request").exists() && std::fs::remove_file(dir.join("request")).is_ok()))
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
    pub(crate) fn attach_panel(&self, panel: Arc<wsm_display::Composition>) {
        self.presenter.lock().unwrap().target = Target::Panel(panel);
    }

    pub(crate) fn detach_panel(&self) {
        // Synchronize with in-flight Present and join the composition thread
        // before returning ownership of the callback context to the UI.
        let mut presenter = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        *presenter = Presenter { target: Target::Detached, ..Default::default() };
    }

    pub(crate) fn display_closed(&self) -> bool {
        self.presenter
            .lock()
            .unwrap()
            .window
            .as_ref()
            .is_some_and(|(_, _, window)| window.is_closed())
    }

    pub(super) fn present(
        self: &Arc<Self>,
        task: Id,
        id: u32,
        cursor: bool,
        destination: Option<[i32; 4]>,
    ) -> Kr<()> {
        let mut presenter = self.presenter.lock().unwrap();
        if matches!(presenter.target, Target::Detached) {
            return Err(5);
        }
        if cursor && id == 0 {
            presenter.set_cursor(Cursor::default()).map_err(|_| 5u32)?;
            self.state
                .lock()
                .unwrap()
                .display
                .record_cursor(task, 0, destination);
            return Ok(());
        }
        let (desc, mapping, image, rect) = {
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
            (
                entry.desc.clone(),
                Arc::clone(&entry.mapping),
                image,
                entry.image,
            )
        };
        // Neither input delivery nor other Mach traffic waits on the copy.
        let result = presenter.submit(self, &desc, &mapping, cursor, rect);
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
                if !cursor && let Target::Panel(panel) = &presenter.target {
                    panel.fail();
                }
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
    fn scanout_copies_only_live_pixels_and_reuses_storage() {
        let mapping = SharedMapping::create(64).unwrap();
        let bytes: Vec<u8> = (0..64).collect();
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapping.page_ptr(0), bytes.len()) };
        let mut plane = SurfaceDesc::bgra(2, 2).planes[0];
        plane.offset = 4;
        plane.stride = 12;
        let mut packed = Vec::new();
        assert!(snapshot_plane(&mapping, plane, None, &mut packed));
        assert_eq!(packed, [&bytes[4..12], &bytes[16..24]].concat());
        let mut scratch = vec![0xcc; 16];
        unsafe { *mapping.page_ptr(0).add(12) = 0xff }; // padding
        assert!(!snapshot_plane(
            &mapping,
            plane,
            Some(&packed),
            &mut scratch
        ));
        assert_eq!(scratch, [0xcc; 16]);
        unsafe { *mapping.page_ptr(0).add(12) = 12 };
        let ptr = packed.as_ptr();
        plane.stride = 8;
        assert!(snapshot_plane(&mapping, plane, Some(&scratch), &mut packed));
        assert_eq!(ptr, packed.as_ptr());
        assert_eq!(packed, bytes[4..20]);
        assert!(!snapshot_plane(
            &mapping,
            plane,
            Some(&packed),
            &mut scratch
        ));
        unsafe { *mapping.page_ptr(0).add(19) = 0xfe };
        assert!(snapshot_plane(&mapping, plane, Some(&packed), &mut scratch));
        assert_eq!(scratch[15], 0xfe);
    }

    #[test]
    fn frame_watch_only_counts_distinct_changed_pixels_in_the_requested_area() {
        let mut presenter = Presenter {
            desktop: Some(DesktopFrame {
                width: 4,
                height: 3,
                source: vec![],
                rendered: Arc::new(vec![0; 48]),
            }),
            ..Default::default()
        };
        let rect = [1, 1, 2, 2];
        assert_eq!(presenter.watch(rect, 2), Err(INVALID_RIGHT));
        presenter.capture_dir = Some(PathBuf::new());
        for bad in [[u32::MAX, 0, 2, 1], [0, 2, 1, 2], [1, 1, 0, 2]] {
            assert_eq!(presenter.watch(bad, 1), Err(INVALID_VALUE));
        }
        for pixels in [0, 5] {
            assert_eq!(presenter.watch(rect, pixels), Err(INVALID_VALUE));
        }
        presenter.watch(rect, 2).unwrap();
        let frame = presenter.desktop.as_mut().unwrap();
        let watch = presenter.watch.as_ref().unwrap();
        let pixels = Arc::get_mut(&mut frame.rendered).unwrap();
        pixels[..20].fill(255); // outside the rectangle
        pixels[20..24].fill(255); // one pixel, all four channels
        pixels[40..43].fill(32);
        pixels[43] = 255; // alpha
        assert!(!watch.triggered(frame));
        Arc::get_mut(&mut frame.rendered).unwrap()[42] += 1;
        assert!(watch.triggered(frame));
    }

    #[test]
    fn frame_match_requires_the_expected_pixels_not_just_a_change() {
        let mut presenter = Presenter {
            desktop: Some(DesktopFrame {
                width: 4,
                height: 3,
                source: vec![],
                rendered: Arc::new(vec![0; 48]),
            }),
            ..Default::default()
        };
        let rect = [1, 1, 2, 2];
        let target = vec![255; 16];
        assert_eq!(
            presenter.watch_match(rect, target.clone(), 1),
            Err(INVALID_RIGHT)
        );
        presenter.capture_dir = Some(PathBuf::new());
        assert_eq!(
            presenter.watch_match(rect, vec![0; 16], 0),
            Err(INVALID_VALUE)
        );
        assert_eq!(
            presenter.watch_match(rect, vec![0; 15], 0),
            Err(INVALID_VALUE)
        );
        assert_eq!(
            presenter.watch_match(rect, target.clone(), 4),
            Err(INVALID_VALUE)
        );
        assert_eq!(
            presenter.watch_match([3, 1, 2, 2], target.clone(), 0),
            Err(INVALID_VALUE)
        );
        presenter.watch_match(rect, target, 1).unwrap();
        let frame = presenter.desktop.as_mut().unwrap();
        let watch = presenter.watch.as_ref().unwrap();
        Arc::get_mut(&mut frame.rendered).unwrap().fill(100); // highlight
        assert!(!watch.triggered(frame));
        Arc::get_mut(&mut frame.rendered).unwrap()[20..28].fill(255);
        assert!(!watch.triggered(frame));
        Arc::get_mut(&mut frame.rendered).unwrap()[36..39].fill(223); // ignore alpha and a 32-level variation
        assert!(watch.triggered(frame));
    }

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
    fn webp_retains_top_down_pixels_and_never_overwrites() {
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
            .join(format!("wsm-{}-frame-000017.webp", std::process::id()));
        let reader = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        let mut decoder = image_webp::WebPDecoder::new(reader).unwrap();
        assert_eq!(decoder.dimensions(), (1, 2));
        assert!(decoder.has_alpha());
        let mut rgba = [0; 8];
        decoder.read_image(&mut rgba).unwrap();
        assert_eq!(rgba, [3, 2, 1, 255, 6, 5, 4, 0]);
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }
}
