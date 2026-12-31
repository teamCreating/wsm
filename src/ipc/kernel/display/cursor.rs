//! WindowServer moves a surface over the desktop and can also move the
//! glyph within that surface. Only a change of glyph belongs in an HCURSOR.
use super::{INVALID_VALUE, Kr, MAX_CURSOR_EDGE, SharedMapping, snapshot_plane};
use crate::surface::Plane;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ImageRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    hotspot: [u32; 2],
}

impl ImageRect {
    pub(super) fn checked(
        plane: Plane,
        [x, y, width, height, hot_x, hot_y]: [u32; 6],
    ) -> Kr<Option<Self>> {
        if width == 0 && height == 0 {
            return Ok(None);
        }
        let width = width.min(plane.width.saturating_sub(x));
        let height = height.min(plane.height.saturating_sub(y));
        if !(x..x + width).contains(&hot_x) || !(y..y + height).contains(&hot_y) {
            return Err(INVALID_VALUE);
        }
        Ok(Some(Self {
            x,
            y,
            width,
            height,
            hotspot: [hot_x - x, hot_y - y],
        }))
    }

    // Older swaps have no IOSurface image metadata. In a 128x128 layer
    // pinned to the bottom or right edge, the transparent leading rows or
    // columns grow as the pointer moves. They are not part of the glyph.
    fn visible(plane: Plane, pixels: &[u8], rect: Option<Self>) -> Option<Self> {
        let (x0, y0, x1, y1) = match rect {
            Some(r) => (r.x, r.y, r.x + r.width, r.y + r.height),
            None => (0, 0, plane.width, plane.height),
        };
        let (mut left, mut top, mut right, mut bottom) = (plane.width, plane.height, 0, 0);
        for y in y0..y1 {
            for x in x0..x1 {
                if pixels[((y * plane.width + x) * 4 + 3) as usize] != 0 {
                    left = left.min(x);
                    top = top.min(y);
                    right = right.max(x + 1);
                    bottom = bottom.max(y + 1);
                }
            }
        }
        if right <= left {
            return None;
        }
        // An I-beam or crosshair can have a transparent hotspot. Keep that
        // pixel inside the cropped image even when all neighbours are clear.
        let [hx, hy] = rect.map_or([left, top], |r| [r.x + r.hotspot[0], r.y + r.hotspot[1]]);
        left = left.min(hx);
        top = top.min(hy);
        Some(Self {
            x: left,
            y: top,
            width: right.max(hx + 1) - left,
            height: bottom.max(hy + 1) - top,
            hotspot: [hx - left, hy - top],
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Image {
    width: u32,
    height: u32,
    hotspot: [u32; 2],
    pixels: Vec<u8>,
}

impl Image {
    fn is_clipped_from(&self, full: &Self) -> bool {
        self.hotspot == full.hotspot
            && self.width <= full.width
            && self.height <= full.height
            && (self.width < full.width || self.height < full.height)
            && self
                .pixels
                .chunks_exact((self.width * 4) as usize)
                .zip(full.pixels.chunks_exact((full.width * 4) as usize))
                .all(|(row, original)| original.starts_with(row))
    }
}

#[derive(Default)]
pub(super) struct Cursor {
    // Keep the packed source for the unchanged-surface fast path, even if
    // the native image was cropped or retained across an edge clip.
    size: [u32; 2],
    rect: Option<ImageRect>,
    source: Vec<u8>,
    pub(super) image: Image,
}

impl Cursor {
    pub(super) fn snapshot(
        mapping: &SharedMapping,
        plane: Plane,
        rect: Option<ImageRect>,
        previous: Option<&Self>,
    ) -> Result<Option<Self>, String> {
        let size = [plane.width, plane.height];
        if size.iter().any(|&edge| edge > MAX_CURSOR_EDGE) {
            return Err("cursor exceeds 256x256".into());
        }
        let old = previous
            .filter(|c| c.size == size && c.rect == rect)
            .map(|c| c.source.as_slice());
        let mut source = Vec::new();
        if !snapshot_plane(mapping, plane, old, &mut source) {
            return Ok(None);
        }
        let mut image = Image::default();
        if let Some(area) = ImageRect::visible(plane, &source, rect) {
            image.width = area.width;
            image.height = area.height;
            image.hotspot = area.hotspot;
            let pitch = (area.width * 4) as usize;
            image.pixels.reserve(pitch * area.height as usize);
            for y in area.y..area.y + area.height {
                let start = ((y * plane.width + area.x) * 4) as usize;
                image
                    .pixels
                    .extend_from_slice(&source[start..start + pitch]);
            }
            // At the last few pixels a legacy layer can contain only the
            // top-left part of the same glyph. Keep the complete host image.
            if rect.is_none()
                && (area.x + area.width == plane.width || area.y + area.height == plane.height)
                && let Some(old) = previous.filter(|c| c.rect.is_none()).map(|c| &c.image)
                && image.is_clipped_from(old)
            {
                image.clone_from(old);
            }
        }
        Ok(Some(Self {
            size,
            rect,
            source,
            image,
        }))
    }

    pub(super) fn apply(&self, window: &mut wsm_display::Window) -> Result<(), String> {
        let image = &self.image;
        window.cursor_with_hotspot(image.width, image.height, image.hotspot, &image.pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{Client, Kernel};
    use crate::surface::SurfaceDesc;
    use std::sync::Arc;

    #[test]
    fn moving_and_clipping_a_padded_glyph_keeps_one_native_image() {
        let plane = SurfaceDesc::bgra(128, 128).planes[0];
        let mapping = SharedMapping::create(128 * 128 * 4).unwrap();
        let frame = |x: usize, y: usize, color: u8, old: Option<&Cursor>| {
            let mut pixels = vec![0u8; mapping.len()];
            for dy in 0..6.min(128 - y) {
                for dx in 0..4.min(128 - x) {
                    let at = ((y + dy) * 128 + x + dx) * 4;
                    pixels[at..at + 4].copy_from_slice(&[color, dy as u8, dx as u8, 255]);
                }
            }
            unsafe {
                std::ptr::copy_nonoverlapping(pixels.as_ptr(), mapping.page_ptr(0), pixels.len())
            };
            Cursor::snapshot(&mapping, plane, None, old).unwrap()
        };
        let mut cursor = frame(8, 9, 0, None).unwrap();
        assert_eq!((cursor.image.width, cursor.image.height), (4, 6));
        assert!(frame(8, 9, 0, Some(&cursor)).is_none());
        for (x, y) in [(8, 105), (8, 124), (8, 127), (127, 127), (127, 9), (8, 9)] {
            let moved = frame(x, y, 0, Some(&cursor)).unwrap();
            assert_eq!(moved.image, cursor.image);
            cursor = moved;
        }
        let changed = frame(8, 9, 1, Some(&cursor)).unwrap();
        assert_ne!(changed.image, cursor.image);
    }

    #[test]
    fn surface_metadata_controls_hotspot_independently_of_position_and_pixels() {
        let kernel = Arc::new(Kernel::default());
        let mut client = Client::local(kernel.clone());
        let surface = client.create_surface(SurfaceDesc::bgra(12, 10)).unwrap();
        let id = surface.id;
        // A solid image at (3, 4) with a transparent hotspot and an unrelated
        // pixel outside the declared image rectangle.
        unsafe {
            let base = surface.mapping.page_ptr(0);
            base.add(3).write(255);
            base.add((4 * 12 + 3) * 4).write_bytes(255, 4 * 5);
        }
        let current = || {
            kernel
                .presenter
                .lock()
                .unwrap()
                .cursor
                .as_ref()
                .unwrap()
                .image
                .clone()
        };
        client.set_surface_image(id, [2, 3, 8, 6, 5, 6]).unwrap();
        client.present_cursor(id, Some([21, 130, 12, 10])).unwrap();
        let first = current();
        assert_eq!((first.width, first.height, first.hotspot), (5, 3, [2, 2]));
        client.present_cursor(id, Some([21, 1070, 12, 10])).unwrap();
        assert_eq!(current(), first);
        client.set_surface_image(id, [2, 3, 8, 6, 6, 6]).unwrap();
        client.present_cursor(id, None).unwrap();
        assert_eq!(current().hotspot, [3, 2]);
        for invalid in [
            [2, 3, 8, 6, 10, 6],
            [2, u32::MAX, 8, 6, 5, 6],
            [2, 3, 0, 6, 5, 6],
        ] {
            assert_eq!(client.set_surface_image(id, invalid), Err(INVALID_VALUE));
        }
        client.present_cursor(id, None).unwrap();
        assert_eq!(current().hotspot, [3, 2]);
        client.present_cursor(0, None).unwrap();
        assert_eq!(current(), Image::default());
    }
}
