//! Reading pixels out of GPU buffers (dmabufs) with the CPU.
//!
//! A linear dmabuf that a GPU rendered into is usually mapped uncached or
//! write-combined: ordinary loads from it are very slow (each one waits for
//! memory, with no caching or prefetch). SSE4.1 streaming loads (`movntdqa`)
//! read such memory a full 64-byte line at a time, which is many times
//! faster. [`copy_from_device`] uses them when the CPU has SSE4.1 and falls
//! back to a plain copy otherwise.

/// Copy `len` bytes from `src` (device memory) to `dst` (ordinary memory).
/// Returns whether streaming loads were used.
///
/// # Safety
/// `src` must be valid for reads and `dst` for writes of `len` bytes.
pub unsafe fn copy_from_device(src: *const u8, dst: *mut u8, len: usize) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("sse4.1") {
            unsafe { stream_copy(src, dst, len) };
            return true;
        }
    }
    unsafe { std::ptr::copy_nonoverlapping(src, dst, len) };
    false
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn stream_copy(src: *const u8, dst: *mut u8, len: usize) {
    use std::arch::x86_64::{__m128i, _mm_storeu_si128, _mm_stream_load_si128};
    unsafe {
        // Unaligned head with plain loads, up to a 16-byte boundary.
        let head = (src.align_offset(16)).min(len);
        std::ptr::copy_nonoverlapping(src, dst, head);
        let (mut s, mut d, mut left) = (src.add(head), dst.add(head), len - head);
        // Four streaming loads per iteration: one whole cache line.
        while left >= 64 {
            let a = _mm_stream_load_si128(s as *const __m128i);
            let b = _mm_stream_load_si128(s.add(16) as *const __m128i);
            let c = _mm_stream_load_si128(s.add(32) as *const __m128i);
            let e = _mm_stream_load_si128(s.add(48) as *const __m128i);
            _mm_storeu_si128(d as *mut __m128i, a);
            _mm_storeu_si128(d.add(16) as *mut __m128i, b);
            _mm_storeu_si128(d.add(32) as *mut __m128i, c);
            _mm_storeu_si128(d.add(48) as *mut __m128i, e);
            s = s.add(64);
            d = d.add(64);
            left -= 64;
        }
        while left >= 16 {
            _mm_storeu_si128(d as *mut __m128i, _mm_stream_load_si128(s as *const __m128i));
            s = s.add(16);
            d = d.add(16);
            left -= 16;
        }
        std::ptr::copy_nonoverlapping(s, d, left);
    }
}

#[cfg(test)]
mod tests {
    use super::copy_from_device;

    #[test]
    fn copies_every_length_and_alignment() {
        let src: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
        for off in 0..17 {
            for len in [0, 1, 15, 16, 17, 63, 64, 65, 200, 983 - off] {
                let mut dst = vec![0u8; len];
                unsafe { copy_from_device(src.as_ptr().add(off), dst.as_mut_ptr(), len) };
                assert_eq!(&dst[..], &src[off..off + len], "off {off} len {len}");
            }
        }
    }
}
