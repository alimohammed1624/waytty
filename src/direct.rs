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
//! unsupported format) goes through Pixman as before.

use smithay::{
    backend::allocator::{
        Buffer as _, Fourcc, Modifier,
        dmabuf::{DmabufMapping, DmabufMappingMode, DmabufSyncFlags, WeakDmabuf},
    },
    backend::renderer::utils::{CommitCounter, with_renderer_surface_state},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::Transform,
    wayland::dmabuf::get_dmabuf,
};

use crate::kitty::Rect;

#[derive(Default)]
pub struct DirectReadback {
    /// The surface read last time, and the commit it was read at.
    last: Option<(WlSurface, CommitCounter)>,
    maps: Vec<(WeakDmabuf, DmabufMapping)>,
    row: Vec<u32>,
}

impl DirectReadback {
    /// The next readback must copy everything (the framebuffer was drawn
    /// by something else in between).
    pub fn invalidate(&mut self) {
        self.last = None;
    }

    pub fn is_active(&self) -> bool {
        self.last.is_some()
    }

    /// Copy what changed in `surface`'s dmabuf into `fb` (XRGB8888, stride in
    /// pixels). Returns the damage, or None if the surface doesn't qualify
    /// (then nothing was touched).
    pub fn read(&mut self, surface: &WlSurface, size: (u32, u32), fb: &mut [u32], fb_stride: usize) -> Option<Vec<Rect>> {
        let (w, h) = size;
        let since = self.last.as_ref().filter(|(s, _)| s == surface).map(|(_, c)| *c);
        let (dmabuf, commit, damage) = with_renderer_surface_state(surface, |s| {
            if s.buffer_scale() != 1 || s.buffer_transform() != Transform::Normal {
                return None;
            }
            let view = s.view()?;
            if view.dst.w != w as i32 || view.dst.h != h as i32 || view.src.loc.x != 0.0 || view.src.loc.y != 0.0 {
                return None;
            }
            if view.src.size.w != w as f64 || view.src.size.h != h as f64 {
                return None;
            }
            let dmabuf = get_dmabuf(s.buffer()?).ok()?.clone();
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
            Some((dmabuf, s.current_commit(), damage))
        })??;
        let damage = if since.is_none() { vec![Rect::new(0, 0, w, h)] } else { damage };

        let fmt = dmabuf.format();
        let convert = converter(fmt.code)?;
        let bsize = dmabuf.size();
        if dmabuf.num_planes() != 1 || fmt.modifier != Modifier::Linear || (bsize.w, bsize.h) != (w as i32, h as i32) {
            return None;
        }
        let stride = dmabuf.strides().next()? as usize;
        if stride < w as usize * 4 || fb.len() < fb_stride * (h as usize - 1) + w as usize {
            return None;
        }

        self.maps.retain(|(d, _)| !d.is_gone());
        let idx = match self.maps.iter().position(|(d, _)| d.upgrade().as_ref() == Some(&dmabuf)) {
            Some(i) => i,
            None => {
                let map = dmabuf.map_plane(0, DmabufMappingMode::READ).ok()?;
                self.maps.push((dmabuf.weak(), map));
                self.maps.len() - 1
            }
        };
        let map = &self.maps[idx].1;
        if map.length() < stride * (h as usize - 1) + w as usize * 4 {
            return None;
        }
        let base = map.ptr() as *const u8;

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
        Some(damage)
    }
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
}
