//! Kitty graphics protocol encoder.
//!
//! The screen is a grid of tile images (one image when the output is scaled),
//! transmitted and placed once (`a=T`). Afterwards only damaged rectangles
//! are sent, patched into a tile's root frame with frame editing
//! (`a=f,r=1`), or the whole tile is sent again when most of it changed.
//! Pixel data is raw RGB (`f=24`), zlib compressed (`o=z`), base64 encoded
//! and split into chunks of at most 4096 bytes.
//!
//! Tiles because kitty's cost for a frame edit grows with the size of the
//! image edited, not of the patch: it recomposes and re-uploads the whole
//! frame. Measured with kitty 0.51 on a 2560x1424 image: 4-7 ms per 64x32
//! patch, against 0.2-0.3 ms on a 320x304 tile.
//!
//! Frame edits are always sent as a single chunk: kitty 0.48 mishandles
//! chunked (`m=1`) frame edits and replaces the whole image with the patch,
//! which then gets stretched over the placement. Rectangles whose compressed
//! data doesn't fit one chunk are split into bands until each band does.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use flate2::{Compression, write::ZlibEncoder};
use std::io::Write as _;

/// Maximum base64 payload bytes per escape sequence, as required by the spec.
pub const CHUNK: usize = 4096;
/// Raw bytes that encode to exactly one full base64 chunk.
const RAW_PER_CHUNK: usize = CHUNK / 4 * 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Rect { x, y, w, h }
    }
    pub fn area(&self) -> u64 {
        self.w as u64 * self.h as u64
    }
    pub fn intersect(&self, o: &Rect) -> Option<Rect> {
        let (x0, y0) = (self.x.max(o.x), self.y.max(o.y));
        let (x1, y1) = ((self.x + self.w).min(o.x + o.w), (self.y + self.h).min(o.y + o.h));
        (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
    }
    pub fn union(&self, o: &Rect) -> Rect {
        let x0 = self.x.min(o.x);
        let y0 = self.y.min(o.y);
        let x1 = (self.x + self.w).max(o.x + o.w);
        let y1 = (self.y + self.h).max(o.y + o.h);
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }
}

/// Convert a rectangle of an XRGB8888 (native-endian u32) buffer to packed RGB.
pub fn xrgb_to_rgb(src: &[u32], stride_px: usize, r: Rect, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(r.area() as usize * 3);
    for row in r.y..r.y + r.h {
        let start = row as usize * stride_px + r.x as usize;
        for &p in &src[start..start + r.w as usize] {
            out.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8]);
        }
    }
}

pub fn zlib(raw: &[u8], level: u32) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::with_capacity(raw.len() / 4 + 64), Compression::new(level));
    enc.write_all(raw).expect("in-memory write");
    enc.finish().expect("in-memory write")
}

/// Emit one graphics command with `payload` (binary, will be base64 encoded),
/// chunked. Each escape sequence becomes its own segment in `out` so that a
/// writer can stop cleanly at an escape-sequence boundary.
pub fn apc_chunked(control: &str, payload: &[u8], out: &mut Vec<Vec<u8>>) {
    let chunks: Vec<&[u8]> = if payload.is_empty() {
        vec![&[][..]]
    } else {
        payload.chunks(RAW_PER_CHUNK).collect()
    };
    let n = chunks.len();
    for (i, raw) in chunks.into_iter().enumerate() {
        let more = if i + 1 < n { 1 } else { 0 };
        let mut seg = Vec::with_capacity(CHUNK + control.len() + 16);
        seg.extend_from_slice(b"\x1b_G");
        if i == 0 {
            seg.extend_from_slice(control.as_bytes());
            if n > 1 {
                seg.extend_from_slice(format!(",m={more}").as_bytes());
            }
        } else {
            seg.extend_from_slice(format!("m={more}").as_bytes());
        }
        seg.push(b';');
        let start = seg.len();
        seg.resize(start + raw.len().div_ceil(3) * 4, 0);
        let written =
            crate::profile::time(crate::profile::B64, || B64.encode_slice(raw, &mut seg[start..]).expect("sized buffer"));
        seg.truncate(start + written);
        seg.extend_from_slice(b"\x1b\\");
        out.push(seg);
    }
}

/// Transmit a full RGB frame as image `id` and place it at the cursor
/// without moving the cursor.
/// With `cells` (columns, rows), the placement is stretched over that many
/// cells instead of showing the image at its own pixel size.
pub fn transmit_and_place(id: u32, w: u32, h: u32, cells: Option<(u32, u32)>, rgb_z: &[u8], out: &mut Vec<Vec<u8>>) {
    let mut control = format!("a=T,i={id},p=1,f=24,s={w},v={h},o=z,q=2,C=1");
    if let Some((c, r)) = cells {
        control.push_str(&format!(",c={c},r={r}"));
    }
    apc_chunked(&control, rgb_z, out);
}

/// Overwrite rectangle `r` of image `id`'s root frame with RGB pixel data.
pub fn patch(id: u32, r: Rect, rgb_z: &[u8], out: &mut Vec<Vec<u8>>) {
    let control = format!(
        "a=f,i={id},r=1,x={},y={},s={},v={},f=24,o=z,X=1,q=2",
        r.x, r.y, r.w, r.h
    );
    apc_chunked(&control, rgb_z, out);
}

/// Encode rectangle `r` of an XRGB8888 buffer as one or more single-chunk
/// frame edits of image `id`. Returns the number of edits emitted.
///
/// `origin` is where image `id` starts in the buffer: `r` is in buffer
/// coordinates, the edits in the image's own.
#[allow(clippy::too_many_arguments)]
pub fn encode_patches(
    id: u32,
    origin: (u32, u32),
    pixels: &[u32],
    stride_px: usize,
    r: Rect,
    level: u32,
    scratch: &mut Vec<u8>,
    out: &mut Vec<Vec<u8>>,
) -> usize {
    if r.w == 0 || r.h == 0 {
        return 0;
    }
    crate::profile::time(crate::profile::CONVERT, || xrgb_to_rgb(pixels, stride_px, r, scratch));
    let z = crate::profile::time(crate::profile::ZLIB, || zlib(scratch, level));
    if z.len() <= RAW_PER_CHUNK || r.area() == 1 {
        patch(id, Rect::new(r.x - origin.0, r.y - origin.1, r.w, r.h), &z, out);
        return 1;
    }
    // Split into pieces that should fit, with some headroom for variance.
    let pieces = (z.len() as f64 / (RAW_PER_CHUNK as f64 * 0.85)).ceil() as u32;
    let mut n = 0;
    if r.h > 1 {
        let band = (r.h / pieces.max(2)).max(1);
        let mut y = r.y;
        while y < r.y + r.h {
            let h = band.min(r.y + r.h - y);
            n += encode_patches(id, origin, pixels, stride_px, Rect::new(r.x, y, r.w, h), level, scratch, out);
            y += h;
        }
    } else {
        let part = (r.w / pieces.max(2)).max(1);
        let mut x = r.x;
        while x < r.x + r.w {
            let w = part.min(r.x + r.w - x);
            n += encode_patches(id, origin, pixels, stride_px, Rect::new(x, r.y, w, 1), level, scratch, out);
            x += w;
        }
    }
    n
}

/// Tile size for diffing frames.
pub const TILE: u32 = 32;

/// Copy the parts of `area` that differ between `src` and `dst`, tile by
/// tile, and add them to `out` (adjacent changed tiles in a row of tiles
/// become one rectangle).
pub fn diff_tiles(dst: &mut [u32], dst_stride: usize, src: &[u32], src_stride: usize, area: Rect, out: &mut Vec<Rect>) {
    let (x_end, y_end) = (area.x + area.w, area.y + area.h);
    let mut ty = area.y;
    while ty < y_end {
        let th = TILE.min(y_end - ty);
        let mut run: Option<(u32, u32)> = None;
        let mut tx = area.x;
        while tx < x_end {
            let tw = TILE.min(x_end - tx);
            let (x0, x1) = (tx as usize, (tx + tw) as usize);
            let row = |y: u32, stride: usize| y as usize * stride;
            let changed = (ty..ty + th)
                .any(|y| src[row(y, src_stride) + x0..row(y, src_stride) + x1] != dst[row(y, dst_stride) + x0..row(y, dst_stride) + x1]);
            if changed {
                for y in ty..ty + th {
                    let (s, d) = (row(y, src_stride), row(y, dst_stride));
                    dst[d + x0..d + x1].copy_from_slice(&src[s + x0..s + x1]);
                }
                run = match run {
                    Some((a, b)) if b == tx => Some((a, tx + tw)),
                    Some((a, b)) => {
                        out.push(Rect::new(a, ty, b - a, th));
                        Some((tx, tx + tw))
                    }
                    None => Some((tx, tx + tw)),
                };
            }
            tx += tw;
        }
        if let Some((a, b)) = run {
            out.push(Rect::new(a, ty, b - a, th));
        }
        ty += th;
    }
}

/// Join rectangles that sit exactly on top of each other with the same
/// horizontal extent (as rows of changed tiles often do). Cheap, and it
/// never adds pixels.
pub fn merge_columns(mut rects: Vec<Rect>) -> Vec<Rect> {
    rects.sort_by_key(|r| (r.x, r.w, r.y));
    let mut out: Vec<Rect> = Vec::with_capacity(rects.len());
    for r in rects {
        match out.last_mut() {
            Some(l) if l.x == r.x && l.w == r.w && l.y + l.h == r.y => l.h += r.h,
            _ => out.push(r),
        }
    }
    out
}

/// One piece of an update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    /// Frame edits of image `id`, which starts at `origin` in the buffer,
    /// for buffer rectangle `r`.
    Patch { id: u32, origin: (u32, u32), r: Rect },
    /// Transmit buffer rectangle `r` as image `id` (replacing any image
    /// with that id) and place it at cell `cell` (column, row).
    Image { id: u32, r: Rect, cell: (u32, u32) },
}

/// Encode rectangles of an XRGB8888 buffer as frame edits of image `id`
/// (see [`encode_patches`]).
#[cfg(test)]
pub fn encode_rects(id: u32, pixels: &[u32], stride_px: usize, rects: &[Rect], level: u32, out: &mut Vec<Vec<u8>>) {
    let jobs: Vec<Job> = rects.iter().map(|&r| Job::Patch { id, origin: (0, 0), r }).collect();
    encode_jobs(pixels, stride_px, &jobs, level, out);
}

fn encode_job(job: Job, pixels: &[u32], stride_px: usize, level: u32, scratch: &mut Vec<u8>, out: &mut Vec<Vec<u8>>) {
    match job {
        Job::Patch { id, origin, r } => {
            encode_patches(id, origin, pixels, stride_px, r, level, scratch, out);
        }
        Job::Image { id, r, cell } => {
            crate::profile::time(crate::profile::CONVERT, || xrgb_to_rgb(pixels, stride_px, r, scratch));
            let z = crate::profile::time(crate::profile::ZLIB, || zlib(scratch, level));
            out.push(format!("\x1b[{};{}H", cell.1 + 1, cell.0 + 1).into_bytes());
            transmit_and_place(id, r.w, r.h, None, &z, out);
        }
    }
}

/// Encode an update, using several threads when there is a lot to do. The
/// output is the same as encoding the jobs in order on one thread.
pub fn encode_jobs(pixels: &[u32], stride_px: usize, jobs: &[Job], level: u32, out: &mut Vec<Vec<u8>>) {
    /// Below this many pixels a single thread is faster.
    const PARALLEL_MIN_PX: u64 = 128 * 1024;
    /// Stripe height when splitting frame edits between threads.
    const STRIPE_PX: u64 = 64 * 1024;
    let area = |j: &Job| match j {
        Job::Patch { r, .. } | Job::Image { r, .. } => r.area(),
    };
    let total: u64 = jobs.iter().map(area).sum();
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8);
    if total < PARALLEL_MIN_PX || threads < 2 {
        let mut scratch = Vec::new();
        for &j in jobs {
            encode_job(j, pixels, stride_px, level, &mut scratch, out);
        }
        return;
    }
    // Cut frame edits into horizontal stripes of about STRIPE_PX pixels:
    // independent jobs whose outputs are concatenated in order.
    let mut split: Vec<Job> = Vec::new();
    for &j in jobs {
        match j {
            Job::Patch { id, origin, r } => {
                let rows = (STRIPE_PX / r.w.max(1) as u64).max(1) as u32;
                let mut y = r.y;
                while y < r.y + r.h {
                    let h = rows.min(r.y + r.h - y);
                    split.push(Job::Patch { id, origin, r: Rect::new(r.x, y, r.w, h) });
                    y += h;
                }
            }
            Job::Image { .. } => split.push(j),
        }
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let profiling = crate::profile::on();
    let slots: Vec<std::sync::Mutex<Option<Vec<Vec<u8>>>>> = (0..split.len()).map(|_| std::sync::Mutex::new(None)).collect();
    let sums = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads.min(split.len()))
            .map(|_| {
                s.spawn(|| {
                    let mut scratch = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(&j) = split.get(i) else { break };
                        let mut segs = Vec::new();
                        encode_job(j, pixels, stride_px, level, &mut scratch, &mut segs);
                        *slots[i].lock().unwrap() = Some(segs);
                    }
                    if profiling { crate::profile::take_encoder() } else { [0; 4] }
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join().expect("encoder thread")).collect::<Vec<_>>()
    });
    for slot in slots {
        out.extend(slot.into_inner().unwrap().unwrap_or_default());
    }
    if profiling {
        // Report CPU time summed over threads, scaled to wall time per thread.
        let n = sums.len().max(1) as u64;
        for slot in 0..4 {
            let total: u64 = sums.iter().map(|v| v[slot]).sum();
            crate::profile::add(slot, std::time::Duration::from_nanos(total / n));
        }
    }
}

/// Image ids of the screen's tiles: `tile_ids(image_id).start + n` for
/// tile n. Derived from the main image id (which carries the pid).
pub fn tile_ids(image_id: u32) -> std::ops::Range<u32> {
    let base = 0x5800_0000 | ((image_id & 0xfff) << 12);
    base..base + 0x1000
}

/// Delete the images with ids in `ids` and free their data.
pub fn delete_range(ids: std::ops::Range<u32>) -> Vec<u8> {
    format!("\x1b_Ga=d,d=R,x={},y={},q=2\x1b\\", ids.start, ids.end - 1).into_bytes()
}

/// Delete image `id` and free its data.
pub fn delete(id: u32) -> Vec<u8> {
    format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\").into_bytes()
}

/// A 1x1 query used to probe for graphics support. The terminal answers with
/// `ESC _ G i=<id>;OK ESC \` if it understands the protocol.
pub fn query(id: u32) -> Vec<u8> {
    format!("\x1b_Gi={id},s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\").into_bytes()
}

/// Merge damage rectangles: overlapping or nearly-adjacent rectangles are
/// combined when that doesn't send many extra pixels, and the count is capped
/// so per-command overhead stays bounded.
pub fn merge_rects(mut rects: Vec<Rect>, max: usize) -> Vec<Rect> {
    rects.retain(|r| r.w > 0 && r.h > 0);
    if rects.len() > 64 {
        let bbox = rects.iter().skip(1).fold(rects[0], |a, r| a.union(r));
        return vec![bbox];
    }
    // Fixed cost (in pixels) we are willing to pay to save a command.
    const OVERHEAD: u64 = 32 * 32;
    loop {
        let mut best: Option<(usize, usize, i64)> = None;
        for i in 0..rects.len() {
            for j in i + 1..rects.len() {
                let u = rects[i].union(&rects[j]);
                let waste = u.area() as i64 - (rects[i].area() + rects[j].area()) as i64;
                if best.is_none_or(|(_, _, w)| waste < w) {
                    best = Some((i, j, waste));
                }
            }
        }
        match best {
            Some((i, j, waste)) if waste <= OVERHEAD as i64 || rects.len() > max => {
                let u = rects[i].union(&rects[j]);
                rects.swap_remove(j);
                rects[i] = u;
            }
            _ => break,
        }
    }
    rects
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::ZlibDecoder;
    use std::io::Read;

    fn parse_segments(segs: &[Vec<u8>]) -> Vec<(String, String)> {
        segs.iter()
            .map(|s| {
                let s = std::str::from_utf8(s).unwrap();
                let body = s.strip_prefix("\x1b_G").unwrap().strip_suffix("\x1b\\").unwrap();
                let (c, p) = body.split_once(';').unwrap();
                (c.to_string(), p.to_string())
            })
            .collect()
    }

    #[test]
    fn single_chunk_has_no_m_key() {
        let mut out = Vec::new();
        apc_chunked("a=f,i=1", b"hello", &mut out);
        let segs = parse_segments(&out);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].0, "a=f,i=1");
        assert_eq!(B64.decode(&segs[0].1).unwrap(), b"hello");
    }

    #[test]
    fn exact_chunk_boundary() {
        let data = vec![7u8; RAW_PER_CHUNK];
        let mut out = Vec::new();
        apc_chunked("a=T", &data, &mut out);
        let segs = parse_segments(&out);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].1.len(), CHUNK);
    }

    #[test]
    fn multi_chunk_flags_and_sizes() {
        let data: Vec<u8> = (0..RAW_PER_CHUNK * 2 + 1).map(|i| (i * 31 % 251) as u8).collect();
        let mut out = Vec::new();
        apc_chunked("a=T,i=5,q=2", &data, &mut out);
        let segs = parse_segments(&out);
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].0, "a=T,i=5,q=2,m=1");
        assert_eq!(segs[1].0, "m=1");
        assert_eq!(segs[2].0, "m=0");
        for (_, p) in &segs {
            assert!(p.len() <= CHUNK);
            assert_eq!(p.len() % 4, 0);
        }
        let joined: Vec<u8> = segs.iter().flat_map(|(_, p)| B64.decode(p).unwrap()).collect();
        assert_eq!(joined, data);
    }

    #[test]
    fn empty_payload() {
        let mut out = Vec::new();
        apc_chunked("a=d", b"", &mut out);
        assert_eq!(out, vec![b"\x1b_Ga=d;\x1b\\".to_vec()]);
    }

    #[test]
    fn rgb_conversion_and_zlib_roundtrip() {
        // 4x2 buffer, stride 5
        let mut src = vec![0u32; 10];
        src[1] = 0x00112233;
        src[2] = 0xff445566;
        src[6] = 0x00778899;
        src[7] = 0x00aabbcc;
        let mut rgb = Vec::new();
        xrgb_to_rgb(&src, 5, Rect::new(1, 0, 2, 2), &mut rgb);
        assert_eq!(rgb, [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc]);
        let z = zlib(&rgb, 1);
        let mut back = Vec::new();
        ZlibDecoder::new(&z[..]).read_to_end(&mut back).unwrap();
        assert_eq!(back, rgb);
    }

    #[test]
    fn patch_control_keys() {
        let mut out = Vec::new();
        patch(9, Rect::new(10, 20, 30, 40), b"x", &mut out);
        let segs = parse_segments(&out);
        assert_eq!(segs[0].0, "a=f,i=9,r=1,x=10,y=20,s=30,v=40,f=24,o=z,X=1,q=2");
    }

    fn decode_patch(seg: &[u8]) -> (Rect, Vec<u8>) {
        let s = std::str::from_utf8(seg).unwrap();
        let body = s.strip_prefix("\x1b_G").unwrap().strip_suffix("\x1b\\").unwrap();
        let (c, p) = body.split_once(';').unwrap();
        assert!(!c.contains("m="), "frame edits must be single-chunk: {c}");
        assert!(p.len() <= CHUNK);
        let mut kv = std::collections::HashMap::new();
        for pair in c.split(',') {
            let (k, v) = pair.split_once('=').unwrap();
            kv.insert(k.to_string(), v.to_string());
        }
        assert_eq!(kv["a"], "f");
        let num = |k: &str| kv[k].parse::<u32>().unwrap();
        let mut raw = Vec::new();
        ZlibDecoder::new(&B64.decode(p).unwrap()[..]).read_to_end(&mut raw).unwrap();
        (Rect::new(num("x"), num("y"), num("s"), num("v")), raw)
    }

    #[test]
    fn large_patches_are_split_into_single_chunks() {
        // Incompressible noise: forces many splits.
        let (w, h) = (300u32, 200u32);
        let mut seed = 0x12345678u32;
        let pixels: Vec<u32> = (0..w * h)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed & 0xffffff
            })
            .collect();
        let r = Rect::new(10, 20, 250, 150);
        let mut out = Vec::new();
        let mut scratch = Vec::new();
        let n = encode_patches(7, (0, 0), &pixels, w as usize, r, 1, &mut scratch, &mut out);
        assert!(n > 10);
        assert_eq!(n, out.len());
        // Reassemble and compare against the source.
        let mut covered = vec![false; (w * h) as usize];
        for seg in &out {
            let (pr, raw) = decode_patch(seg);
            assert_eq!(raw.len() as u64, pr.area() * 3);
            for yy in 0..pr.h {
                for xx in 0..pr.w {
                    let (px, py) = (pr.x + xx, pr.y + yy);
                    let i = (py * w + px) as usize;
                    assert!(!covered[i], "overlap at {px},{py}");
                    covered[i] = true;
                    let o = ((yy * pr.w + xx) * 3) as usize;
                    let p = pixels[i];
                    assert_eq!(&raw[o..o + 3], &[(p >> 16) as u8, (p >> 8) as u8, p as u8]);
                }
            }
        }
        let count = covered.iter().filter(|c| **c).count() as u64;
        assert_eq!(count, r.area());
    }

    #[test]
    fn compressible_patch_is_one_command() {
        let pixels = vec![0x00336699u32; 400 * 300];
        let mut out = Vec::new();
        let n = encode_patches(1, (0, 0), &pixels, 400, Rect::new(0, 0, 400, 300), 1, &mut Vec::new(), &mut out);
        assert_eq!(n, 1);
        decode_patch(&out[0]);
    }

    #[test]
    fn diff_tiles_finds_changed_tiles() {
        let (w, h) = (100u32, 70u32);
        let mut dst = vec![0u32; (w * h) as usize];
        let mut src = dst.clone();
        // Change one pixel in tile (1,0) and one in tile (2,0): one run.
        src[40] = 1;
        src[70] = 2;
        // And one in the last, partial row of tiles.
        src[(69 * w + 99) as usize] = 3;
        let mut out = Vec::new();
        diff_tiles(&mut dst, w as usize, &src, w as usize, Rect::new(0, 0, w, h), &mut out);
        assert_eq!(dst, src);
        assert_eq!(out, vec![Rect::new(32, 0, 64, 32), Rect::new(96, 64, 4, 6)]);
        // Nothing changes the second time.
        out.clear();
        diff_tiles(&mut dst, w as usize, &src, w as usize, Rect::new(0, 0, w, h), &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn diff_tiles_respects_area_and_stride() {
        let mut dst = vec![0u32; 50 * 50];
        let src_stride = 64;
        let mut src = vec![0u32; src_stride * 50];
        src[10 * src_stride + 10] = 7; // inside the area
        src[45 * src_stride + 45] = 9; // outside it
        let mut out = Vec::new();
        diff_tiles(&mut dst, 50, &src, src_stride, Rect::new(5, 5, 20, 20), &mut out);
        assert_eq!(out, vec![Rect::new(5, 5, 20, 20)]);
        assert_eq!(dst[10 * 50 + 10], 7);
        assert_eq!(dst[45 * 50 + 45], 0);
    }

    #[test]
    fn columns_merge_without_extra_pixels() {
        let r = merge_columns(vec![Rect::new(0, 32, 64, 32), Rect::new(0, 0, 64, 32), Rect::new(64, 0, 32, 32), Rect::new(0, 96, 64, 32)]);
        assert_eq!(r, vec![Rect::new(0, 0, 64, 64), Rect::new(0, 96, 64, 32), Rect::new(64, 0, 32, 32)]);
    }

    #[test]
    fn parallel_encoding_matches_serial() {
        let (w, h) = (700u32, 500u32);
        let mut seed = 0x9e3779b9u32;
        let pixels: Vec<u32> = (0..w * h)
            .map(|i| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                if i % 7 == 0 { seed & 0xffffff } else { 0x203040 }
            })
            .collect();
        let rects = [Rect::new(0, 0, 700, 300), Rect::new(10, 320, 600, 170)];
        let mut serial = Vec::new();
        let mut scratch = Vec::new();
        for &r in &rects {
            let rows = (64 * 1024 / r.w as u64).max(1) as u32;
            let mut y = r.y;
            while y < r.y + r.h {
                let hh = rows.min(r.y + r.h - y);
                encode_patches(3, (0, 0), &pixels, w as usize, Rect::new(r.x, y, r.w, hh), 1, &mut scratch, &mut serial);
                y += hh;
            }
        }
        let mut par = Vec::new();
        encode_rects(3, &pixels, w as usize, &rects, 1, &mut par);
        assert_eq!(par, serial);
    }

    #[test]
    fn merging() {
        // overlapping rects merge
        let r = merge_rects(vec![Rect::new(0, 0, 10, 10), Rect::new(5, 5, 10, 10)], 8);
        assert_eq!(r, vec![Rect::new(0, 0, 15, 15)]);
        // far apart large rects stay separate
        let r = merge_rects(vec![Rect::new(0, 0, 100, 100), Rect::new(500, 500, 100, 100)], 8);
        assert_eq!(r.len(), 2);
        // cap is respected
        let many: Vec<Rect> = (0..20).map(|i| Rect::new(i * 200, i * 200, 100, 100)).collect();
        assert_eq!(merge_rects(many, 8).len(), 8);
        // degenerate rects dropped
        assert!(merge_rects(vec![Rect::new(1, 1, 0, 5)], 8).is_empty());
    }
}
