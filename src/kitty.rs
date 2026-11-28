//! Kitty graphics protocol encoder.
//!
//! The screen is one image, transmitted and placed once (`a=T`). Afterwards
//! only damaged rectangles are sent, patched into the image's root frame with
//! frame editing (`a=f,r=1`). Pixel data is raw RGB (`f=24`), zlib compressed
//! (`o=z`), base64 encoded and split into chunks of at most 4096 bytes.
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
        let written = B64.encode_slice(raw, &mut seg[start..]).expect("sized buffer");
        seg.truncate(start + written);
        seg.extend_from_slice(b"\x1b\\");
        out.push(seg);
    }
}

/// Transmit a full RGB frame as image `id` and place it at the cursor
/// without moving the cursor.
pub fn transmit_and_place(id: u32, w: u32, h: u32, rgb_z: &[u8], out: &mut Vec<Vec<u8>>) {
    let control = format!("a=T,i={id},p=1,f=24,s={w},v={h},o=z,q=2,C=1");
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
pub fn encode_patches(
    id: u32,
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
    xrgb_to_rgb(pixels, stride_px, r, scratch);
    let z = zlib(scratch, level);
    if z.len() <= RAW_PER_CHUNK || r.area() == 1 {
        patch(id, r, &z, out);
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
            n += encode_patches(id, pixels, stride_px, Rect::new(r.x, y, r.w, h), level, scratch, out);
            y += h;
        }
    } else {
        let part = (r.w / pieces.max(2)).max(1);
        let mut x = r.x;
        while x < r.x + r.w {
            let w = part.min(r.x + r.w - x);
            n += encode_patches(id, pixels, stride_px, Rect::new(x, r.y, w, 1), level, scratch, out);
            x += w;
        }
    }
    n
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
        let n = encode_patches(7, &pixels, w as usize, r, 1, &mut scratch, &mut out);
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
        let n = encode_patches(1, &pixels, 400, Rect::new(0, 0, 400, 300), 1, &mut Vec::new(), &mut out);
        assert_eq!(n, 1);
        decode_patch(&out[0]);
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
