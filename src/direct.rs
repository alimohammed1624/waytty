//! Direct readback of a fullscreen dmabuf client (KWin 6.8+ composites with
//! OpenGL into linear dmabufs).
//!
//! Composited with Pixman, such a buffer is read with ordinary loads from
//! GPU memory, which is mapped write-combined: measured at about 46 MB/s on
//! an AMD Strix Halo, against about 1.4 GB/s with streaming loads. When the
//! whole output is a single dmabuf surface, as with a nested KWin, waytty
//! skips Pixman and copies just the damaged rectangles straight from the
//! buffer with streaming loads, converting the pixel format on the way.
//! Anything else (popups, subsurfaces, a second window, scaling, an
//! unsupported format, a buffer with alpha that isn't declared opaque and
//! isn't over plain black) goes through Pixman as before.

use smithay::{
    backend::allocator::{
        Buffer as _, Fourcc, Modifier,
        dmabuf::{DmabufMapping, DmabufMappingMode, DmabufSyncFlags, WeakDmabuf},
    },
    backend::renderer::utils::{CommitCounter, with_renderer_surface_state},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Rectangle, Transform},
    wayland::compositor::{RectangleKind, RegionAttributes, SurfaceAttributes, with_states},
    wayland::dmabuf::get_dmabuf,
};

use crate::kitty::Rect;

#[derive(Default)]
pub struct DirectReadback {
    /// The surface read last time, and the commit it was read at.
    last: Option<(WlSurface, CommitCounter)>,
    maps: Vec<(WeakDmabuf, DmabufMapping)>,
    row: Vec<u32>,
    /// Why the last frame didn't qualify (logged when it changes).
    declined: Option<&'static str>,
    /// What the previous read copied, to copy again next time (see `read`).
    recheck: Vec<Rect>,
}

impl DirectReadback {
    /// The next readback must copy everything (the framebuffer was drawn
    /// by something else in between).
    pub fn invalidate(&mut self) {
        self.last = None;
        self.recheck.clear();
    }

    /// The previous read has rectangles to copy again: render another frame.
    pub fn wants_recheck(&self) -> bool {
        !self.recheck.is_empty()
    }

    pub fn is_active(&self) -> bool {
        self.last.is_some()
    }

    /// Copy what changed in `surface`'s dmabuf into `fb` (XRGB8888, stride in
    /// pixels). `black_beneath`: everything below the surface composes to
    /// opaque black. Returns the damage, or None if the surface doesn't
    /// qualify (then nothing was touched).
    pub fn read(&mut self, surface: &WlSurface, black_beneath: bool, size: (u32, u32), fb: &mut [u32], fb_stride: usize) -> Option<Vec<Rect>> {
        let r = self.try_read(surface, black_beneath, size, fb, fb_stride);
        self.note(r.as_ref().err().copied());
        r.ok()
    }

    /// Log when the direct path starts or stops being used, and why.
    pub fn note(&mut self, declined: Option<&'static str>) {
        if declined != self.declined {
            match declined {
                Some(why) => tracing::info!("direct dmabuf readback off: {why}"),
                None => tracing::info!("direct dmabuf readback on"),
            }
            self.declined = declined;
        }
    }

    fn try_read(
        &mut self,
        surface: &WlSurface,
        black_beneath: bool,
        size: (u32, u32),
        fb: &mut [u32],
        fb_stride: usize,
    ) -> Result<Vec<Rect>, &'static str> {
        let (w, h) = size;
        let since = self.last.as_ref().filter(|(s, _)| s == surface).map(|(_, c)| *c);
        let (dmabuf, commit, damage) = with_renderer_surface_state(surface, |s| {
            if s.buffer_scale() != 1 || s.buffer_transform() != Transform::Normal {
                return Err("buffer scale or transform");
            }
            let view = s.view().ok_or("no buffer")?;
            if view.dst.w != w as i32 || view.dst.h != h as i32 || view.src.loc.x != 0.0 || view.src.loc.y != 0.0 {
                return Err("surface size differs from the output");
            }
            if view.src.size.w != w as f64 || view.src.size.h != h as f64 {
                return Err("buffer is cropped or scaled");
            }
            let dmabuf = get_dmabuf(s.buffer().ok_or("no buffer")?).map_err(|_| "not a dmabuf")?.clone();
            let damage: Vec<Rect> = s
                .damage_since(since)
                .iter()
                .filter_map(|r| {
                    let x0 = r.loc.x.clamp(0, w as i32) as u32;
                    let y0 = r.loc.y.clamp(0, h as i32) as u32;
                    let x1 = (r.loc.x + r.size.w).clamp(0, w as i32) as u32;
                    let y1 = (r.loc.y + r.size.h).clamp(0, h as i32) as u32;
                    (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
                })
                .collect();
            Ok((dmabuf, s.current_commit(), damage))
        })
        .ok_or("no renderer state")??;
        let fresh = if since.is_none() { vec![Rect::new(0, 0, w, h)] } else { damage };

        let fmt = dmabuf.format();
        let convert = converter(fmt.code).ok_or("unsupported format")?;
        // The copy drops alpha and hides everything below. That is right for
        // an opaque surface, and for any surface over opaque black (buffers
        // are premultiplied: colour over black is the colour itself).
        if has_alpha(fmt.code) && !black_beneath && !opaque_region_covers(surface, w, h) {
            return Err("alpha format, not declared opaque, over something other than black");
        }
        let bsize = dmabuf.size();
        if dmabuf.num_planes() != 1 || fmt.modifier != Modifier::Linear || (bsize.w, bsize.h) != (w as i32, h as i32) {
            return Err("not a single linear plane of the output's size");
        }
        let stride = dmabuf.strides().next().ok_or("no stride")? as usize;
        if stride < w as usize * 4 || fb.len() < fb_stride * (h as usize - 1) + w as usize {
            return Err("bad stride");
        }

        self.maps.retain(|(d, _)| !d.is_gone());
        let idx = match self.maps.iter().position(|(d, _)| d.upgrade().as_ref() == Some(&dmabuf)) {
            Some(i) => i,
            None => {
                let map = dmabuf.map_plane(0, DmabufMappingMode::READ).map_err(|_| "mapping failed")?;
                self.maps.push((dmabuf.weak(), map));
                self.maps.len() - 1
            }
        };
        let map = &self.maps[idx].1;
        if map.length() < stride * (h as usize - 1) + w as usize * 4 {
            return Err("mapping too small");
        }
        let base = map.ptr() as *const u8;

        // Without an implicit fence on the buffer (seen with virtio-gpu
        // native contexts), the GPU may still be drawing when the commit is
        // applied, so a read can see the previous frame. Copy each damaged
        // rectangle once more on the next frame; the backend's diff drops it
        // if nothing changed.
        let mut damage = std::mem::replace(&mut self.recheck, fresh.clone());
        damage.extend(fresh);

        let _ = dmabuf.sync_plane(0, DmabufSyncFlags::START | DmabufSyncFlags::READ);
        for r in &damage {
            let n = r.w as usize;
            self.row.resize(n, 0);
            for y in r.y..r.y + r.h {
                let src = unsafe { base.add(y as usize * stride + r.x as usize * 4) };
                unsafe { crate::readback::copy_from_device(src, self.row.as_mut_ptr().cast(), n * 4) };
                let d = y as usize * fb_stride + r.x as usize;
                convert(&self.row, &mut fb[d..d + n]);
            }
        }
        let _ = dmabuf.sync_plane(0, DmabufSyncFlags::END | DmabufSyncFlags::READ);
        self.last = Some((surface.clone(), commit));
        Ok(damage)
    }
}

/// Whether `code` (one `converter` supports) carries alpha.
fn has_alpha(code: Fourcc) -> bool {
    !matches!(code, Fourcc::Xrgb8888 | Fourcc::Xbgr8888 | Fourcc::Xrgb2101010 | Fourcc::Xbgr2101010)
}

/// Whether `surface`'s opaque region (wl_surface.set_opaque_region) covers
/// all of it, (0, 0, w, h) in surface coordinates.
fn opaque_region_covers(surface: &WlSurface, w: u32, h: u32) -> bool {
    let region = with_states(surface, |states| states.cached_state.get::<SurfaceAttributes>().current().opaque_region.clone());
    region.is_some_and(|r| region_covers(&r, Rectangle::from_size((w as i32, h as i32).into())))
}

/// Whether `region` (applied in order) covers all of `full`.
fn region_covers(region: &RegionAttributes, full: Rectangle<i32, Logical>) -> bool {
    let mut covered: Vec<Rectangle<i32, Logical>> = Vec::new();
    for &(kind, rect) in &region.rects {
        match kind {
            RectangleKind::Add => covered.push(rect),
            RectangleKind::Subtract => covered = covered.into_iter().flat_map(|c| c.subtract_rect(rect)).collect(),
        }
    }
    full.subtract_rects(covered).is_empty()
}

type Convert = fn(&[u32], &mut [u32]);

/// Row converter from a dmabuf format to XRGB8888, if supported.
fn converter(code: Fourcc) -> Option<Convert> {
    Some(match code {
        Fourcc::Xrgb8888 | Fourcc::Argb8888 => |s, d| d.copy_from_slice(s),
        Fourcc::Xbgr8888 | Fourcc::Abgr8888 => |s, d| {
            for (d, &p) in d.iter_mut().zip(s) {
                *d = (p & 0x00ff00) | ((p & 0xff) << 16) | ((p >> 16) & 0xff);
            }
        },
        Fourcc::Xrgb2101010 | Fourcc::Argb2101010 => |s, d| {
            for (d, &p) in d.iter_mut().zip(s) {
                *d = (((p >> 22) & 0xff) << 16) | (((p >> 12) & 0xff) << 8) | ((p >> 2) & 0xff);
            }
        },
        Fourcc::Xbgr2101010 | Fourcc::Abgr2101010 => |s, d| {
            for (d, &p) in d.iter_mut().zip(s) {
                *d = (((p >> 2) & 0xff) << 16) | (((p >> 12) & 0xff) << 8) | ((p >> 22) & 0xff);
            }
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_formats() {
        let mut out = [0u32; 1];
        converter(Fourcc::Abgr8888).unwrap()(&[0xff112233], &mut out);
        assert_eq!(out[0], 0x332211);
        // 10-bit ARGB: R=0x3ff, G=0x200, B=0x004
        let p = (3 << 30) | (0x3ff << 20) | (0x200 << 10) | 0x004;
        converter(Fourcc::Argb2101010).unwrap()(&[p], &mut out);
        assert_eq!(out[0], 0xff8001);
        converter(Fourcc::Abgr2101010).unwrap()(&[p], &mut out);
        assert_eq!(out[0], 0x0180ff);
        assert!(converter(Fourcc::Nv12).is_none());
    }

    #[test]
    fn alpha_formats() {
        assert!(!has_alpha(Fourcc::Xrgb8888));
        assert!(!has_alpha(Fourcc::Xbgr2101010));
        assert!(has_alpha(Fourcc::Argb8888));
        assert!(has_alpha(Fourcc::Argb2101010));
    }

    #[test]
    fn opaque_region_coverage() {
        let full = Rectangle::from_size((100, 50).into());
        let r = |kind, x, y, w, h| (kind, Rectangle::new((x, y).into(), (w, h).into()));
        let region = |rects| RegionAttributes { rects };
        assert!(!region_covers(&region(vec![]), full));
        assert!(region_covers(&region(vec![r(RectangleKind::Add, 0, 0, 100, 50)]), full));
        assert!(region_covers(&region(vec![r(RectangleKind::Add, -5, -5, 200, 200)]), full));
        assert!(region_covers(
            &region(vec![r(RectangleKind::Add, 0, 0, 100, 20), r(RectangleKind::Add, 0, 20, 100, 30)]),
            full
        ));
        assert!(!region_covers(&region(vec![r(RectangleKind::Add, 0, 0, 100, 49)]), full));
        assert!(!region_covers(
            &region(vec![r(RectangleKind::Add, 0, 0, 100, 50), r(RectangleKind::Subtract, 10, 10, 1, 1)]),
            full
        ));
        assert!(region_covers(
            &region(vec![
                r(RectangleKind::Add, 0, 0, 100, 50),
                r(RectangleKind::Subtract, 10, 10, 1, 1),
                r(RectangleKind::Add, 0, 0, 50, 50)
            ]),
            full
        ));
    }
}
