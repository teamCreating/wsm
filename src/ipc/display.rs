use super::*;
use crate::surface::{Frame, Surface, SurfaceDesc};

#[derive(Serialize, Deserialize)]
pub(crate) enum Display {
    Create(SurfaceDesc),
    Lookup(u32),
    LookupPort(u32),
    Port(u32),
    Release(u32),
    Lock(u32, u32),
    Unlock(u32, bool),
    Swap(u32),
    Acquire(u32),
    Finish(u64),
    UseCount(u32, bool),
    SetImageOriginAndExtents(u32, [u32; 6]),
    Mode,
}

/// A session owns its boot mode. All workers read it from the kernel, never
/// from their own environment or the shared firmware's template preferences.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DisplayMode {
    width: u32,
    height: u32,
    scale: u32,
}

impl Default for DisplayMode {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            scale: 1,
        }
    }
}

impl DisplayMode {
    pub(crate) fn from_env() -> std::io::Result<Self> {
        match std::env::var("WSM_DISPLAY_MODE") {
            Err(std::env::VarError::NotPresent) => Ok(Self::default()),
            other => other
                .ok()
                .as_deref()
                .and_then(Self::parse)
                .ok_or_else(|| std::io::Error::other("invalid WSM_DISPLAY_MODE")),
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (points, scale) = text.split_once('@')?;
        let (width, height) = points.split_once('x')?;
        let scale = match scale {
            "1" => 1,
            "2" => 2,
            _ => return None,
        };
        let dimension = |s: &str| {
            if !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse::<u32>().ok()
        };
        let (width, height) = (dimension(width)?, dimension(height)?);
        // At most 4K BGRA8, including HiDPI. Check before multiplication.
        ((1024..=3840 / scale).contains(&width) && (640..=2160 / scale).contains(&height))
            .then_some(Self {
                width,
                height,
                scale,
            })
    }

    pub(crate) fn pixels(self) -> (u32, u32) {
        (self.width * self.scale, self.height * self.scale)
    }

    pub(crate) fn scale(self) -> u32 {
        self.scale
    }

    pub(crate) fn ppi(self) -> u32 {
        110 * self.scale
    }

    pub(crate) fn inches(self) -> [f32; 2] {
        let (w, h) = self.pixels();
        [w, h].map(|n| n as f32 / self.ppi() as f32)
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct View {
    pub id: u32,
    pub desc: SurfaceDesc,
    pub name: String,
    pub state: String,
}

impl View {
    fn open(&self) -> Kr<SharedMapping> {
        let len = self.desc.allocation_size().ok_or(INVALID_VALUE)?;
        SharedMapping::open(&self.name, len).map_err(|_| 6)
    }
}

impl Drop for Frame<'_> {
    fn drop(&mut self) {
        let _ = self.client.display(Display::Finish(self.serial));
    }
}

impl Client {
    pub(crate) fn display_mode(&mut self) -> Kr<DisplayMode> {
        match self.display(Display::Mode)? {
            Reply::DisplayMode(mode) => Ok(mode),
            _ => Err(5),
        }
    }

    fn display(&mut self, req: Display) -> Kr<Reply> {
        match self.call(Request::Display(req)) {
            Reply::Value(Err(e)) => Err(e),
            reply => Ok(reply),
        }
    }

    fn surface_view(&mut self, req: Display) -> Kr<Surface> {
        let Reply::Surface(view) = self.display(req)? else {
            return Err(5);
        };
        let mapping = view.open().inspect_err(|_| {
            let _ = self.release_surface(view.id);
        })?;
        let state = SharedMapping::open(&view.state, 0x4000).map_err(|_| {
            let _ = self.release_surface(view.id);
            6u32
        })?;
        Ok(Surface {
            state: Arc::new(state),
            id: view.id,
            desc: view.desc,
            mapping: Arc::new(mapping),
        })
    }

    pub fn create_surface(&mut self, desc: SurfaceDesc) -> Kr<Surface> {
        self.surface_view(Display::Create(desc))
    }

    pub fn lookup_surface(&mut self, id: u32) -> Kr<Surface> {
        self.surface_view(Display::Lookup(id))
    }

    pub fn lookup_surface_port(&mut self, name: u32) -> Kr<Surface> {
        self.surface_view(Display::LookupPort(name))
    }

    /// Make a transferable send right which pins the backing even in transit.
    pub fn surface_port(&mut self, id: u32) -> Kr<u32> {
        self.value(Request::Display(Display::Port(id)))
    }

    pub fn release_surface(&mut self, id: u32) -> Kr<()> {
        self.value(Request::Display(Display::Release(id))).map(drop)
    }

    /// Acquire an exclusive producer lock. Zero polls, 49 indicates timeout.
    pub fn lock_surface(&mut self, id: u32, timeout_ms: u32) -> Kr<()> {
        self.lock_surface_seed(id, timeout_ms).map(drop)
    }

    pub(crate) fn lock_surface_seed(&mut self, id: u32, timeout_ms: u32) -> Kr<u32> {
        self.value(Request::Display(Display::Lock(id, timeout_ms)))
    }

    pub fn unlock_surface(&mut self, id: u32) -> Kr<()> {
        self.unlock_surface_seed(id, true).map(drop)
    }

    pub(crate) fn unlock_surface_seed(&mut self, id: u32, modified: bool) -> Kr<u32> {
        self.value(Request::Display(Display::Unlock(id, modified)))
    }

    pub(crate) fn surface_use_count(&mut self, id: u32, increment: bool) -> Kr<()> {
        self.value(Request::Display(Display::UseCount(id, increment)))
            .map(drop)
    }

    pub(crate) fn set_surface_image(&mut self, id: u32, image: [u32; 6]) -> Kr<()> {
        let request = Display::SetImageOriginAndExtents(id, image);
        self.value(Request::Display(request)).map(drop)
    }

    /// Commit the current contents and hand any producer lock to the display.
    pub fn swap_surface(&mut self, id: u32) -> Kr<u64> {
        match self.display(Display::Swap(id))? {
            Reply::Serial(n) => Ok(n),
            _ => Err(5),
        }
    }

    /// Block until the next committed image is ready or the timeout elapses.
    pub fn acquire_frame(&mut self, timeout_ms: u32) -> Kr<Option<Frame<'_>>> {
        match self.display(Display::Acquire(timeout_ms))? {
            Reply::Frame(None) => Ok(None),
            Reply::Frame(Some((view, serial, producer_pid))) => {
                let mapping = view.open().inspect_err(|_| {
                    let _ = self.display(Display::Finish(serial));
                })?;
                Ok(Some(Frame {
                    id: view.id,
                    desc: view.desc,
                    serial,
                    producer_pid,
                    mapping,
                    client: self,
                }))
            }
            _ => Err(5),
        }
    }
}
