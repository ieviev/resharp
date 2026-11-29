pub use resharp_algebra::solver::TSet;

mod byte_freq;
pub use byte_freq::BYTE_FREQ;

// when set, has_simd() reports no SIMD so the scalar paths become reachable.
#[cfg(feature = "diag")]
static FORCE_SCALAR: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Scoped scalar override: while the returned guard is alive, has_simd() reports no SIMD.
#[cfg(feature = "diag")]
pub fn force_scalar_scope() -> ForceScalarGuard {
    ForceScalarGuard {
        prev: FORCE_SCALAR.swap(true, core::sync::atomic::Ordering::SeqCst),
    }
}

/// Guard returned by [`force_scalar_scope`]; dropping it restores the previous state.
#[cfg(feature = "diag")]
pub struct ForceScalarGuard {
    prev: bool,
}

#[cfg(feature = "diag")]
impl Drop for ForceScalarGuard {
    fn drop(&mut self) {
        FORCE_SCALAR.store(self.prev, core::sync::atomic::Ordering::SeqCst);
    }
}

#[inline]
pub fn has_simd() -> bool {
    #[cfg(feature = "diag")]
    if FORCE_SCALAR.load(core::sync::atomic::Ordering::SeqCst) {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        true
    }
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        true
    }
}

#[inline]
fn read_partial_u64(bytes: &[u8]) -> u64 {
    debug_assert!(bytes.len() < 8);
    let mut chunk = [0u8; 8];
    chunk[..bytes.len()].copy_from_slice(bytes);
    u64::from_ne_bytes(chunk)
}

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

#[cfg(target_arch = "aarch64")]
mod neon;
#[cfg(target_arch = "aarch64")]
pub use neon::*;

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
mod wasm;
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
pub use wasm::*;

#[cfg(target_arch = "x86_64")]
#[cfg_attr(feature = "serialize", derive(serde::Serialize, serde::Deserialize))]
pub struct RevSearchBytes {
    pub(crate) bytes: Vec<u8>,
}

#[cfg(target_arch = "x86_64")]
impl RevSearchBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        debug_assert!(!bytes.is_empty() && bytes.len() <= 3);
        Self { bytes }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn find_fwd(&self, haystack: &[u8]) -> Option<usize> {
        unsafe { self.search_avx2::<true>(haystack) }
    }

    pub fn find_rev(&self, haystack: &[u8]) -> Option<usize> {
        unsafe { self.search_avx2::<false>(haystack) }
    }

    #[target_feature(enable = "avx2")]
    unsafe fn search_avx2<const FWD: bool>(&self, haystack: &[u8]) -> Option<usize> {
        let len = haystack.len();
        if len == 0 {
            return None;
        }
        let ptr = haystack.as_ptr();
        let v0 = _mm256_set1_epi8(self.bytes[0] as i8);
        let n = self.bytes.len();

        macro_rules! hit_vec {
            ($chunk:expr) => {{
                let chunk = $chunk;
                let mut v = _mm256_cmpeq_epi8(chunk, v0);
                if n >= 2 {
                    let v1 = _mm256_set1_epi8(self.bytes[1] as i8);
                    v = _mm256_or_si256(v, _mm256_cmpeq_epi8(chunk, v1));
                }
                if n >= 3 {
                    let v2 = _mm256_set1_epi8(self.bytes[2] as i8);
                    v = _mm256_or_si256(v, _mm256_cmpeq_epi8(chunk, v2));
                }
                v
            }};
        }
        macro_rules! compute_mask {
            ($chunk:expr) => {{
                _mm256_movemask_epi8(hit_vec!($chunk)) as u32
            }};
        }

        if FWD {
            let mut pos = 0;
            while pos + 128 <= len {
                let h = _mm256_or_si256(
                    _mm256_or_si256(
                        hit_vec!(_mm256_loadu_si256(ptr.add(pos) as *const __m256i)),
                        hit_vec!(_mm256_loadu_si256(ptr.add(pos + 32) as *const __m256i)),
                    ),
                    _mm256_or_si256(
                        hit_vec!(_mm256_loadu_si256(ptr.add(pos + 64) as *const __m256i)),
                        hit_vec!(_mm256_loadu_si256(ptr.add(pos + 96) as *const __m256i)),
                    ),
                );
                if _mm256_testz_si256(h, h) == 0 {
                    break;
                }
                pos += 128;
            }
            while pos + 32 <= len {
                let mask = compute_mask!(_mm256_loadu_si256(ptr.add(pos) as *const __m256i));
                if mask != 0 {
                    return Some(pos + mask.trailing_zeros() as usize);
                }
                pos += 32;
            }
            if pos < len {
                let mut buf = [0u8; 32];
                buf[..len - pos].copy_from_slice(&haystack[pos..]);
                let mut mask = compute_mask!(_mm256_loadu_si256(buf.as_ptr() as *const __m256i));
                mask &= (1u32 << (len - pos)) - 1;
                if mask != 0 {
                    return Some(pos + mask.trailing_zeros() as usize);
                }
            }
        } else {
            if len >= 32 {
                let mut pos = len - 32;
                while pos >= 128 {
                    let h = _mm256_or_si256(
                        _mm256_or_si256(
                            hit_vec!(_mm256_loadu_si256(ptr.add(pos) as *const __m256i)),
                            hit_vec!(_mm256_loadu_si256(ptr.add(pos - 32) as *const __m256i)),
                        ),
                        _mm256_or_si256(
                            hit_vec!(_mm256_loadu_si256(ptr.add(pos - 64) as *const __m256i)),
                            hit_vec!(_mm256_loadu_si256(ptr.add(pos - 96) as *const __m256i)),
                        ),
                    );
                    if _mm256_testz_si256(h, h) == 0 {
                        break;
                    }
                    pos -= 128;
                }
                loop {
                    let mask = compute_mask!(_mm256_loadu_si256(ptr.add(pos) as *const __m256i));
                    if mask != 0 {
                        return Some(pos + 31 - mask.leading_zeros() as usize);
                    }
                    if pos < 32 {
                        break;
                    }
                    pos -= 32;
                }
            }
            let gap = if len >= 32 { len % 32 } else { len };
            if gap > 0 {
                let mut buf = [0u8; 32];
                buf[..gap].copy_from_slice(&haystack[..gap]);
                let mut mask = compute_mask!(_mm256_loadu_si256(buf.as_ptr() as *const __m256i));
                mask &= (1u32 << gap) - 1;
                if mask != 0 {
                    return Some(31 - mask.leading_zeros() as usize);
                }
            }
        }
        None
    }
}

#[cfg(target_arch = "x86_64")]
#[cfg_attr(debug_assertions, derive(Debug))]
#[cfg_attr(
    feature = "serialize",
    derive(serde::Serialize, serde::Deserialize, Clone)
)]
pub struct FwdLiteralSearch {
    pub(crate) needle: Vec<u8>,
    pub(crate) chunks: Vec<u64>,
    pub(crate) rare_idx: usize,
    pub(crate) rare_byte: u8,
    pub(crate) confirm: (usize, u8),
}

#[cfg(target_arch = "x86_64")]
impl FwdLiteralSearch {
    pub fn len(&self) -> usize {
        self.needle.len()
    }

    #[cfg(feature = "diag")]
    pub fn needle(&self) -> &[u8] {
        &self.needle
    }

    pub fn rare_byte(&self) -> u8 {
        self.rare_byte
    }

    pub fn new(needle: &[u8]) -> Self {
        debug_assert!(!needle.is_empty());
        let mut rare_idx = 0;
        let mut rare_freq = BYTE_FREQ[needle[0] as usize];
        for (i, &b) in needle.iter().enumerate().skip(1) {
            let f = BYTE_FREQ[b as usize];
            if f < rare_freq {
                rare_freq = f;
                rare_idx = i;
            }
        }
        let confirm_idx = if needle.len() > 1 {
            let mut ci = if rare_idx == 0 { 1 } else { 0 };
            let mut cf = BYTE_FREQ[needle[ci] as usize];
            for (i, &b) in needle.iter().enumerate() {
                if i == rare_idx {
                    continue;
                }
                let f = BYTE_FREQ[b as usize];
                if f < cf {
                    cf = f;
                    ci = i;
                }
            }
            ci
        } else {
            0
        };
        let mut chunks = Vec::with_capacity((needle.len() + 7) / 8);
        let mut i = 0;
        while i + 8 <= needle.len() {
            let mut v = [0u8; 8];
            v.copy_from_slice(&needle[i..i + 8]);
            chunks.push(u64::from_ne_bytes(v));
            i += 8;
        }
        if i < needle.len() {
            let mut v = [0u8; 8];
            v[..needle.len() - i].copy_from_slice(&needle[i..]);
            chunks.push(u64::from_ne_bytes(v));
        }
        Self {
            rare_idx,
            rare_byte: needle[rare_idx],
            confirm: (confirm_idx, needle[confirm_idx]),
            needle: needle.to_vec(),
            chunks,
        }
    }

    #[inline]
    fn verify(&self, haystack: &[u8], start: usize) -> bool {
        let n = self.needle.len();
        unsafe {
            let hp = haystack.as_ptr().add(start);
            let mut ci = 0;
            let mut off = 0;
            while off + 8 <= n {
                let h = (hp.add(off) as *const u64).read_unaligned();
                if h != self.chunks[ci] {
                    return false;
                }
                ci += 1;
                off += 8;
            }
            if off < n {
                let h = read_partial_u64(&haystack[start + off..start + n]);
                if h != self.chunks[ci] {
                    return false;
                }
            }
        }
        true
    }

    pub fn find_fwd(&self, haystack: &[u8]) -> Option<usize> {
        let mut sink: Vec<(usize, usize)> = Vec::new();
        unsafe {
            match self.scan_mode() {
                0 => self.scan_avx2::<false, 0>(haystack, &mut sink),
                1 => self.scan_avx2::<false, 1>(haystack, &mut sink),
                _ => self.scan_avx2::<false, 2>(haystack, &mut sink),
            }
        }
    }

    fn scan_mode(&self) -> u8 {
        if self.needle.len() == 1 {
            0
        } else if BYTE_FREQ[self.rare_byte as usize] >= 1000 {
            2
        } else {
            1
        }
    }

    pub fn find_all_fixed(&self, haystack: &[u8], matches: &mut Vec<(usize, usize)>) {
        unsafe {
            match self.scan_mode() {
                0 => self.scan_avx2::<true, 0>(haystack, matches),
                1 => self.scan_avx2::<true, 1>(haystack, matches),
                _ => self.scan_avx2::<true, 2>(haystack, matches),
            };
        }
    }

    // COLLECT_ALL=false: stop at first match, return its start.
    // COLLECT_ALL=true:  push every non-overlapping match into `matches`, return None.
    #[inline(never)]
    #[target_feature(enable = "avx2")]
    unsafe fn first_rare_block(
        ptr: *const u8,
        mut pos: usize,
        lim: usize,
        vrare: __m256i,
    ) -> usize {
        while pos + 128 <= lim {
            let m0 = _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(pos) as *const __m256i), vrare);
            let m1 = _mm256_cmpeq_epi8(
                _mm256_loadu_si256(ptr.add(pos + 32) as *const __m256i),
                vrare,
            );
            let m2 = _mm256_cmpeq_epi8(
                _mm256_loadu_si256(ptr.add(pos + 64) as *const __m256i),
                vrare,
            );
            let m3 = _mm256_cmpeq_epi8(
                _mm256_loadu_si256(ptr.add(pos + 96) as *const __m256i),
                vrare,
            );
            let any = _mm256_or_si256(_mm256_or_si256(m0, m1), _mm256_or_si256(m2, m3));
            if _mm256_testz_si256(any, any) == 0 {
                break;
            }
            pos += 128;
        }
        pos
    }

    #[target_feature(enable = "avx2")]
    unsafe fn scan_avx2<const COLLECT_ALL: bool, const MODE: u8>(
        &self,
        haystack: &[u8],
        matches: &mut Vec<(usize, usize)>,
    ) -> Option<usize> {
        let nlen = self.needle.len();
        if haystack.len() < nlen {
            return None;
        }
        let ptr = haystack.as_ptr();
        let rare_idx = self.rare_idx;
        let rare_byte = self.rare_byte;
        let confirm_idx = self.confirm.0;
        let confirm_byte = self.confirm.1;
        let end = haystack.len() - nlen + rare_idx;
        let vrare = _mm256_set1_epi8(rare_byte as i8);
        let vconf = _mm256_set1_epi8(confirm_byte as i8);
        let confirm_off = confirm_idx as isize - rare_idx as isize;
        let mut last_end: usize = 0;

        let mut handle = |this: &Self, start: usize| -> Option<usize> {
            if COLLECT_ALL && start < last_end {
                return None;
            }
            if MODE != 0 && !this.verify(haystack, start) {
                return None;
            }
            if COLLECT_ALL {
                let m_end = start + nlen;
                matches.push((start, m_end));
                last_end = m_end;
                None
            } else {
                Some(start)
            }
        };

        let mut pos = rare_idx;
        if MODE == 2 {
            let pair = |p: usize| {
                _mm256_and_si256(
                    _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(p) as *const __m256i), vrare),
                    _mm256_cmpeq_epi8(
                        _mm256_loadu_si256(ptr.offset(p as isize + confirm_off) as *const __m256i),
                        vconf,
                    ),
                )
            };
            while pos + 128 <= end + 1 {
                let m0 = pair(pos);
                let m1 = pair(pos + 32);
                let m2 = pair(pos + 64);
                let m3 = pair(pos + 96);
                let any = _mm256_or_si256(_mm256_or_si256(m0, m1), _mm256_or_si256(m2, m3));
                if _mm256_testz_si256(any, any) == 0 {
                    for (k, m) in [m0, m1, m2, m3].into_iter().enumerate() {
                        let mut mask = _mm256_movemask_epi8(m) as u32;
                        while mask != 0 {
                            let bit = mask.trailing_zeros() as usize;
                            if let Some(s) = handle(self, pos + 32 * k + bit - rare_idx) {
                                return Some(s);
                            }
                            mask &= mask - 1;
                        }
                    }
                }
                pos += 128;
            }
        } else if MODE == 0 {
            loop {
                pos = Self::first_rare_block(ptr, pos, end + 1, vrare);
                if pos + 128 > end + 1 {
                    break;
                }
                let m0 =
                    _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(pos) as *const __m256i), vrare);
                let m1 = _mm256_cmpeq_epi8(
                    _mm256_loadu_si256(ptr.add(pos + 32) as *const __m256i),
                    vrare,
                );
                let m2 = _mm256_cmpeq_epi8(
                    _mm256_loadu_si256(ptr.add(pos + 64) as *const __m256i),
                    vrare,
                );
                let m3 = _mm256_cmpeq_epi8(
                    _mm256_loadu_si256(ptr.add(pos + 96) as *const __m256i),
                    vrare,
                );
                let any = _mm256_or_si256(_mm256_or_si256(m0, m1), _mm256_or_si256(m2, m3));
                if _mm256_testz_si256(any, any) == 0 {
                    for (k, m) in [m0, m1, m2, m3].into_iter().enumerate() {
                        let mut mask = _mm256_movemask_epi8(m) as u32;
                        while mask != 0 {
                            let bit = mask.trailing_zeros() as usize;
                            if let Some(s) = handle(self, pos + 32 * k + bit - rare_idx) {
                                return Some(s);
                            }
                            mask &= mask - 1;
                        }
                    }
                }
                pos += 128;
            }
        }
        'outer: while pos + 32 <= end + 1 {
            let mut mask;
            loop {
                let chunk = _mm256_loadu_si256(ptr.add(pos) as *const __m256i);
                let cchunk =
                    _mm256_loadu_si256(ptr.offset(pos as isize + confirm_off) as *const __m256i);
                mask = _mm256_movemask_epi8(_mm256_and_si256(
                    _mm256_cmpeq_epi8(chunk, vrare),
                    _mm256_cmpeq_epi8(cchunk, vconf),
                )) as u32;
                if mask != 0 {
                    break;
                }
                pos += 32;
                if pos + 32 > end + 1 {
                    break 'outer;
                }
            }
            while mask != 0 {
                let bit = mask.trailing_zeros() as usize;
                let start = pos + bit - rare_idx;
                if let Some(s) = handle(self, start) {
                    return Some(s);
                }
                mask &= mask - 1;
            }
            pos += 32;
        }
        let vrare128 = _mm_set1_epi8(rare_byte as i8);
        let vconf128 = _mm_set1_epi8(confirm_byte as i8);
        let sse_mask = |p: usize| -> u32 {
            let c = _mm_loadu_si128(ptr.add(p) as *const __m128i);
            let mut m = _mm_movemask_epi8(_mm_cmpeq_epi8(c, vrare128)) as u32;
            if MODE != 0 && m != 0 {
                let cc = _mm_loadu_si128(ptr.offset(p as isize + confirm_off) as *const __m128i);
                m &= _mm_movemask_epi8(_mm_cmpeq_epi8(cc, vconf128)) as u32;
            }
            m
        };
        if pos <= end && end + 1 - rare_idx >= 32 {
            let p = end + 1 - 32;
            let chunk = _mm256_loadu_si256(ptr.add(p) as *const __m256i);
            let mut mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, vrare)) as u32;
            if MODE != 0 && mask != 0 {
                let cchunk =
                    _mm256_loadu_si256(ptr.offset(p as isize + confirm_off) as *const __m256i);
                mask &= _mm256_movemask_epi8(_mm256_cmpeq_epi8(cchunk, vconf)) as u32;
            }
            mask &= u32::MAX << (pos - p);
            while mask != 0 {
                let bit = mask.trailing_zeros() as usize;
                if let Some(s) = handle(self, p + bit - rare_idx) {
                    return Some(s);
                }
                mask &= mask - 1;
            }
            return None;
        }
        while pos + 16 <= end + 1 {
            let mut mask = sse_mask(pos);
            while mask != 0 {
                let bit = mask.trailing_zeros() as usize;
                if let Some(s) = handle(self, pos + bit - rare_idx) {
                    return Some(s);
                }
                mask &= mask - 1;
            }
            pos += 16;
        }
        if pos <= end && end + 1 - rare_idx >= 16 {
            let p = end + 1 - 16;
            let mut mask = sse_mask(p) & (u32::MAX << (pos - p));
            while mask != 0 {
                let bit = mask.trailing_zeros() as usize;
                if let Some(s) = handle(self, p + bit - rare_idx) {
                    return Some(s);
                }
                mask &= mask - 1;
            }
            return None;
        }
        while pos <= end {
            if *ptr.add(pos) == rare_byte {
                let start = pos - rare_idx;
                if let Some(s) = handle(self, start) {
                    return Some(s);
                }
            }
            pos += 1;
        }
        None
    }
}

#[cfg_attr(feature = "serialize", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct RevLiteralInner {
    pub(crate) needle: Vec<u8>,
    chunks: Vec<u64>,
    rare_idx: usize,
    rare_byte: u8,
    confirm: (usize, u8),
    pub(crate) tail_offset: usize,
}

impl RevLiteralInner {
    pub(crate) fn new(needle: Vec<u8>, tail_offset: usize) -> Self {
        debug_assert!(!needle.is_empty());
        let mut rare_idx = 0;
        let mut rare_freq = BYTE_FREQ[needle[0] as usize];
        for (i, &b) in needle.iter().enumerate().skip(1) {
            let f = BYTE_FREQ[b as usize];
            if f < rare_freq {
                rare_freq = f;
                rare_idx = i;
            }
        }
        let confirm_idx = if needle.len() > 1 {
            let mut ci = if rare_idx == 0 { 1 } else { 0 };
            let mut cf = BYTE_FREQ[needle[ci] as usize];
            for (i, &b) in needle.iter().enumerate() {
                if i == rare_idx {
                    continue;
                }
                let f = BYTE_FREQ[b as usize];
                if f < cf {
                    cf = f;
                    ci = i;
                }
            }
            ci
        } else {
            0
        };
        let mut chunks = Vec::with_capacity((needle.len() + 7) / 8);
        let mut i = 0;
        while i + 8 <= needle.len() {
            let mut v = [0u8; 8];
            v.copy_from_slice(&needle[i..i + 8]);
            chunks.push(u64::from_ne_bytes(v));
            i += 8;
        }
        if i < needle.len() {
            let mut v = [0u8; 8];
            v[..needle.len() - i].copy_from_slice(&needle[i..]);
            chunks.push(u64::from_ne_bytes(v));
        }
        Self {
            rare_idx,
            rare_byte: needle[rare_idx],
            confirm: (confirm_idx, needle[confirm_idx]),
            needle,
            chunks,
            tail_offset,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn len(&self) -> usize {
        self.needle.len()
    }

    #[inline]
    fn verify(&self, haystack: &[u8], start: usize) -> bool {
        let n = self.needle.len();
        unsafe {
            let hp = haystack.as_ptr().add(start);
            let mut ci = 0;
            let mut off = 0;
            while off + 8 <= n {
                let h = (hp.add(off) as *const u64).read_unaligned();
                if h != self.chunks[ci] {
                    return false;
                }
                ci += 1;
                off += 8;
            }
            if off < n {
                let h = read_partial_u64(&haystack[start + off..start + n]);
                if h != self.chunks[ci] {
                    return false;
                }
            }
        }
        true
    }
}

#[cfg(target_arch = "x86_64")]
impl RevLiteralInner {
    fn find_rev(&self, haystack: &[u8], end: usize) -> Option<usize> {
        unsafe { self.find_rev_avx2(haystack, end) }
    }

    #[target_feature(enable = "avx2")]
    unsafe fn find_rev_avx2(&self, haystack: &[u8], end: usize) -> Option<usize> {
        let nlen = self.needle.len();
        if end + 1 < nlen {
            return None;
        }
        let ptr = haystack.as_ptr();
        let rare_idx = self.rare_idx;
        let rare_byte = self.rare_byte;
        let confirm_idx = self.confirm.0;
        let confirm_byte = self.confirm.1;
        let vrare = _mm256_set1_epi8(rare_byte as i8);
        let vconf = _mm256_set1_epi8(confirm_byte as i8);
        let confirm_off = confirm_idx as isize - rare_idx as isize;
        let dual = nlen > 1;
        let min_rare_pos = rare_idx;
        let mut pos = end - (nlen - 1) + rare_idx;
        macro_rules! rare_vec {
            ($base:expr) => {{
                let base: usize = $base;
                let r =
                    _mm256_cmpeq_epi8(_mm256_loadu_si256(ptr.add(base) as *const __m256i), vrare);
                if dual {
                    let c = _mm256_cmpeq_epi8(
                        _mm256_loadu_si256(
                            ptr.offset(base as isize + confirm_off) as *const __m256i
                        ),
                        vconf,
                    );
                    _mm256_and_si256(r, c)
                } else {
                    r
                }
            }};
        }
        macro_rules! rare_mask {
            ($base:expr) => {{
                let base: usize = $base;
                _mm256_movemask_epi8(rare_vec!(base)) as u32
            }};
        }
        while pos >= min_rare_pos + 128 {
            let h = _mm256_or_si256(
                _mm256_or_si256(rare_vec!(pos - 31), rare_vec!(pos - 63)),
                _mm256_or_si256(rare_vec!(pos - 95), rare_vec!(pos - 127)),
            );
            if _mm256_testz_si256(h, h) == 0 {
                break;
            }
            pos -= 128;
        }
        while pos >= min_rare_pos + 32 {
            let base = pos - 31;
            let mut mask = rare_mask!(base);
            while mask != 0 {
                let bit = 31 - (mask.leading_zeros() as usize);
                let start = base + bit - rare_idx;
                if self.verify(haystack, start) {
                    return Some(start + nlen - 1);
                }
                mask &= !(1u32 << bit);
            }
            pos -= 32;
        }
        let need = rare_idx.max(confirm_idx) + 32;
        let mut padded = [0u8; 96];
        let tail_ptr = if haystack.len() >= need {
            Some(ptr)
        } else if haystack.len() <= 64 {
            padded[..haystack.len()].copy_from_slice(haystack);
            Some(padded.as_ptr())
        } else {
            None
        };
        if let Some(tp) = tail_ptr {
            let span = pos - min_rare_pos;
            let chunk = _mm256_loadu_si256(tp.add(min_rare_pos) as *const __m256i);
            let mut mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, vrare)) as u32;
            if dual && mask != 0 {
                let cchunk = _mm256_loadu_si256(tp.add(confirm_idx) as *const __m256i);
                mask &= _mm256_movemask_epi8(_mm256_cmpeq_epi8(cchunk, vconf)) as u32;
            }
            if span < 31 {
                mask &= (1u32 << (span + 1)) - 1;
            }
            while mask != 0 {
                let bit = 31 - (mask.leading_zeros() as usize);
                if self.verify(haystack, bit) {
                    return Some(bit + nlen - 1);
                }
                mask &= !(1u32 << bit);
            }
            return None;
        }
        loop {
            if *ptr.add(pos) == rare_byte {
                let start = pos - rare_idx;
                if *ptr.add(start + confirm_idx) == confirm_byte && self.verify(haystack, start) {
                    return Some(start + nlen - 1);
                }
            }
            if pos == min_rare_pos {
                break;
            }
            pos -= 1;
        }
        None
    }
}

#[cfg(target_arch = "aarch64")]
impl RevLiteralInner {
    fn find_rev(&self, haystack: &[u8], end: usize) -> Option<usize> {
        unsafe { self.find_rev_neon(haystack, end) }
    }

    #[target_feature(enable = "neon")]
    unsafe fn find_rev_neon(&self, haystack: &[u8], end: usize) -> Option<usize> {
        use std::arch::aarch64::*;
        let nlen = self.needle.len();
        if end + 1 < nlen {
            return None;
        }
        let ptr = haystack.as_ptr();
        let rare_idx = self.rare_idx;
        let rare_byte = self.rare_byte;
        let confirm_idx = self.confirm.0;
        let confirm_byte = self.confirm.1;
        let vrare = vdupq_n_u8(rare_byte);
        let vconf = vdupq_n_u8(confirm_byte);
        let confirm_off = confirm_idx as isize - rare_idx as isize;
        let dual = nlen > 1;
        let min_rare_pos = rare_idx;
        let mut pos = end - (nlen - 1) + rare_idx;
        while pos >= min_rare_pos + 16 {
            let base = pos - 15;
            let rare_hit = vceqq_u8(vld1q_u8(ptr.add(base)), vrare);
            if vmaxvq_u8(rare_hit) != 0 {
                let hit = if dual {
                    let cchunk = vld1q_u8(ptr.offset(base as isize + confirm_off));
                    vandq_u8(rare_hit, vceqq_u8(cchunk, vconf))
                } else {
                    rare_hit
                };
                let mut mask = neon::neon_movemask(hit);
                while mask != 0 {
                    let bit = 15 - (mask.leading_zeros() as usize);
                    let start = base + bit - rare_idx;
                    if self.verify(haystack, start) {
                        return Some(start + nlen - 1);
                    }
                    mask &= !(1u16 << bit);
                }
            }
            pos -= 16;
        }
        loop {
            if *ptr.add(pos) == rare_byte {
                let start = pos - rare_idx;
                if *ptr.add(start + confirm_idx) == confirm_byte && self.verify(haystack, start) {
                    return Some(start + nlen - 1);
                }
            }
            if pos == min_rare_pos {
                break;
            }
            pos -= 1;
        }
        None
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
impl RevLiteralInner {
    fn find_rev(&self, haystack: &[u8], end: usize) -> Option<usize> {
        self.find_rev_wasm(haystack, end)
    }

    fn find_rev_wasm(&self, haystack: &[u8], end: usize) -> Option<usize> {
        use core::arch::wasm32::*;
        let nlen = self.needle.len();
        if end + 1 < nlen {
            return None;
        }
        let ptr = haystack.as_ptr();
        let rare_idx = self.rare_idx;
        let rare_byte = self.rare_byte;
        let confirm_idx = self.confirm.0;
        let confirm_byte = self.confirm.1;
        let vrare = u8x16_splat(rare_byte);
        let vconf = u8x16_splat(confirm_byte);
        let confirm_off = confirm_idx as isize - rare_idx as isize;
        let dual = nlen > 1;
        let min_rare_pos = rare_idx;
        let mut pos = end - (nlen - 1) + rare_idx;
        while pos >= min_rare_pos + 16 {
            let base = pos - 15;
            let chunk = unsafe { v128_load(ptr.add(base) as *const v128) };
            let mut mask = i8x16_bitmask(u8x16_eq(chunk, vrare)) as u16;
            if dual && mask != 0 {
                let cchunk =
                    unsafe { v128_load(ptr.offset(base as isize + confirm_off) as *const v128) };
                mask &= i8x16_bitmask(u8x16_eq(cchunk, vconf)) as u16;
            }
            while mask != 0 {
                let bit = 15 - (mask.leading_zeros() as usize);
                let start = base + bit - rare_idx;
                if self.verify(haystack, start) {
                    return Some(start + nlen - 1);
                }
                mask &= !(1u16 << bit);
            }
            pos -= 16;
        }
        unsafe {
            loop {
                if *ptr.add(pos) == rare_byte {
                    let start = pos - rare_idx;
                    if *ptr.add(start + confirm_idx) == confirm_byte && self.verify(haystack, start)
                    {
                        return Some(start + nlen - 1);
                    }
                }
                if pos == min_rare_pos {
                    break;
                }
                pos -= 1;
            }
        }
        None
    }
}

#[cfg(target_arch = "x86_64")]
#[cfg_attr(feature = "serialize", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct RevTeddyInner {
    pub(crate) len: usize,
    pub(crate) num_simd: usize,
    pub(crate) masks: TeddyMasks,
    pub(crate) sets: Vec<TSet>,
    pub(crate) tail_offset: usize,
}

#[cfg(target_arch = "x86_64")]
#[cfg_attr(feature = "serialize", derive(serde::Serialize, serde::Deserialize))]
pub(crate) enum RevSearchInner {
    Teddy(RevTeddyInner),
    Literal(RevLiteralInner),
}

#[cfg(target_arch = "x86_64")]
#[cfg_attr(feature = "serialize", derive(serde::Serialize, serde::Deserialize))]
pub struct RevTeddySearch {
    pub(crate) inner: RevSearchInner,
}

#[cfg(target_arch = "x86_64")]
impl RevTeddySearch {
    pub fn new(
        len: usize,
        byte_sets_raw: &[Vec<u8>],
        all_sets: Vec<TSet>,
        tail_offset: usize,
    ) -> Self {
        debug_assert_eq!(all_sets.len(), len);
        debug_assert_eq!(byte_sets_raw.len(), len);

        let is_literal = byte_sets_raw.iter().all(|bs| bs.len() == 1);
        if is_literal {
            let needle: Vec<u8> = byte_sets_raw.iter().rev().map(|bs| bs[0]).collect();

            Self {
                inner: RevSearchInner::Literal(RevLiteralInner::new(needle, tail_offset)),
            }
        } else {
            let num_simd = len.min(3);
            let masks = TeddyMasks::build(byte_sets_raw, num_simd);
            Self {
                inner: RevSearchInner::Teddy(RevTeddyInner {
                    len,
                    num_simd,
                    masks,
                    sets: all_sets,
                    tail_offset,
                }),
            }
        }
    }

    pub fn find_rev(&self, haystack: &[u8], end: usize) -> Option<usize> {
        match &self.inner {
            RevSearchInner::Teddy(t) => {
                let end = end.min(haystack.len().saturating_sub(1));
                let end = end.checked_sub(t.tail_offset)?;
                let r = unsafe { Self::find_rev_avx2_teddy(t, haystack, end) };
                r.map(|p| p + t.tail_offset)
            }
            RevSearchInner::Literal(l) => {
                let end = end.min(haystack.len().saturating_sub(1));
                let end = end.checked_sub(l.tail_offset)?;
                let r = l.find_rev(haystack, end);
                r.map(|p| p + l.tail_offset)
            }
        }
    }

    #[target_feature(enable = "avx2")]
    unsafe fn find_rev_avx2_teddy(t: &RevTeddyInner, haystack: &[u8], end: usize) -> Option<usize> {
        match t.num_simd {
            1 => Self::teddy_rev::<1>(t, haystack, end),
            2 => Self::teddy_rev::<2>(t, haystack, end),
            _ => Self::teddy_rev::<3>(t, haystack, end),
        }
    }

    #[target_feature(enable = "avx2")]
    unsafe fn teddy_rev<const N: usize>(
        t: &RevTeddyInner,
        haystack: &[u8],
        end: usize,
    ) -> Option<usize> {
        let ptr = haystack.as_ptr();
        let nib = _mm256_set1_epi8(0x0F);
        let sets_ptr = t.sets.as_ptr();
        let len = t.len;
        let min_pos = len - 1;

        if end < 31 + min_pos {
            return Self::verify_tail_teddy(t, haystack, end);
        }

        let mut chunk_pos = end - 31;

        if N == 3 {
            while chunk_pos >= 64 + min_pos {
                let mask_a = teddy_filter_rev::<N>(ptr, chunk_pos, &t.masks, nib);
                let mask_b = teddy_filter_rev::<N>(ptr, chunk_pos - 32, &t.masks, nib);
                if mask_a != 0 {
                    if let Some(m) = Self::verify_rev_inline(ptr, chunk_pos, mask_a, sets_ptr, len)
                    {
                        return Some(m);
                    }
                }
                if mask_b != 0 {
                    if let Some(m) =
                        Self::verify_rev_inline(ptr, chunk_pos - 32, mask_b, sets_ptr, len)
                    {
                        return Some(m);
                    }
                }
                chunk_pos -= 64;
            }
        }

        loop {
            let mask = teddy_filter_rev::<N>(ptr, chunk_pos, &t.masks, nib);
            if mask != 0 {
                if let Some(m) = Self::verify_rev_inline(ptr, chunk_pos, mask, sets_ptr, len) {
                    return Some(m);
                }
            }
            if chunk_pos < 32 + min_pos {
                break;
            }
            chunk_pos -= 32;
        }
        Self::verify_tail_teddy(t, haystack, chunk_pos.saturating_sub(1).min(end))
    }

    fn verify_tail_teddy(t: &RevTeddyInner, haystack: &[u8], end: usize) -> Option<usize> {
        let min_pos = t.len - 1;
        let mut pos = end;
        'outer: loop {
            if pos < min_pos {
                return None;
            }
            for i in 0..t.len {
                if !t.sets[i].contains_byte(haystack[pos - i]) {
                    if pos == min_pos {
                        return None;
                    }
                    pos -= 1;
                    continue 'outer;
                }
            }
            return Some(pos);
        }
    }

    #[inline(always)]
    unsafe fn verify_rev_inline(
        ptr: *const u8,
        chunk_pos: usize,
        mut bits: u32,
        sets_ptr: *const TSet,
        len: usize,
    ) -> Option<usize> {
        while bits != 0 {
            let bit = 31 - bits.leading_zeros() as usize;
            let candidate = chunk_pos + bit;
            if candidate + 1 < len {
                bits &= !(1u32 << bit);
                continue;
            }
            let mut ok = true;
            let mut j = 0;
            while j < len {
                if !(*sets_ptr.add(j)).contains_byte(*ptr.add(candidate - j)) {
                    ok = false;
                    break;
                }
                j += 1;
            }
            if ok {
                return Some(candidate);
            }
            bits &= !(1u32 << bit);
        }
        None
    }
}

#[cfg(target_arch = "x86_64")]
#[cfg_attr(debug_assertions, derive(Debug))]
#[cfg_attr(
    feature = "serialize",
    derive(serde::Serialize, serde::Deserialize, Clone)
)]
pub struct FwdPrefixSearch {
    pub(crate) len: usize,
    pub(crate) num_simd: usize,
    pub(crate) simd_offsets: [usize; 3],
    pub(crate) masks: TeddyMasks,
    pub(crate) sets: Vec<TSet>,
    pub(crate) verify_order: [u8; 16],
    pub(crate) ascii: bool,
}

#[repr(align(32))]
#[cfg_attr(debug_assertions, derive(Debug))]
#[cfg_attr(
    feature = "serialize",
    derive(serde::Serialize, serde::Deserialize, Clone)
)]
pub(crate) struct TeddyMasks {
    pub(crate) lo: [[u8; 32]; 3],
    pub(crate) hi: [[u8; 32]; 3],
}

#[cfg(target_arch = "x86_64")]
impl TeddyMasks {
    pub(crate) fn build(byte_sets_raw: &[Vec<u8>], num_simd: usize) -> Self {
        let mut masks = TeddyMasks {
            lo: [[0u8; 32]; 3],
            hi: [[0u8; 32]; 3],
        };
        for i in 0..num_simd {
            let mut lo = [0u8; 16];
            let mut hi = [0u8; 16];
            for &b in &byte_sets_raw[i] {
                lo[(b & 0xF) as usize] |= 0x80;
                hi[(b >> 4) as usize] |= 0x80;
            }
            masks.lo[i][..16].copy_from_slice(&lo);
            masks.lo[i][16..].copy_from_slice(&lo);
            masks.hi[i][..16].copy_from_slice(&hi);
            masks.hi[i][16..].copy_from_slice(&hi);
        }
        masks
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn teddy_filter_fwd<const N: usize, const ASCII: bool>(
    ptr: *const u8,
    pos: usize,
    offsets: &[usize; 3],
    masks: &TeddyMasks,
    nib: __m256i,
) -> u32 {
    let mut acc = _mm256_set1_epi8(-1);
    for i in 0..N {
        let vlo = _mm256_load_si256(masks.lo[i].as_ptr() as *const __m256i);
        let vhi = _mm256_load_si256(masks.hi[i].as_ptr() as *const __m256i);
        let c = _mm256_loadu_si256(ptr.add(pos + offsets[i]) as *const __m256i);
        let lo_idx = if ASCII { c } else { _mm256_and_si256(c, nib) };
        let t = _mm256_and_si256(
            _mm256_shuffle_epi8(vlo, lo_idx),
            _mm256_shuffle_epi8(vhi, _mm256_and_si256(_mm256_srli_epi16(c, 4), nib)),
        );
        acc = _mm256_and_si256(acc, t);
    }
    _mm256_movemask_epi8(acc) as u32
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn teddy_filter_rev<const N: usize>(
    ptr: *const u8,
    pos: usize,
    masks: &TeddyMasks,
    nib: __m256i,
) -> u32 {
    let vlo0 = _mm256_load_si256(masks.lo[0].as_ptr() as *const __m256i);
    let vhi0 = _mm256_load_si256(masks.hi[0].as_ptr() as *const __m256i);
    let c0 = _mm256_loadu_si256(ptr.add(pos) as *const __m256i);
    let mut r = _mm256_and_si256(
        _mm256_shuffle_epi8(vlo0, _mm256_and_si256(c0, nib)),
        _mm256_shuffle_epi8(vhi0, _mm256_and_si256(_mm256_srli_epi16(c0, 4), nib)),
    );
    if N >= 2 {
        let vlo1 = _mm256_load_si256(masks.lo[1].as_ptr() as *const __m256i);
        let vhi1 = _mm256_load_si256(masks.hi[1].as_ptr() as *const __m256i);
        let c1 = _mm256_loadu_si256(ptr.add(pos - 1) as *const __m256i);
        let r1 = _mm256_and_si256(
            _mm256_shuffle_epi8(vlo1, _mm256_and_si256(c1, nib)),
            _mm256_shuffle_epi8(vhi1, _mm256_and_si256(_mm256_srli_epi16(c1, 4), nib)),
        );
        r = _mm256_and_si256(r, r1);
    }
    if N >= 3 {
        let vlo2 = _mm256_load_si256(masks.lo[2].as_ptr() as *const __m256i);
        let vhi2 = _mm256_load_si256(masks.hi[2].as_ptr() as *const __m256i);
        let c2 = _mm256_loadu_si256(ptr.add(pos - 2) as *const __m256i);
        let r2 = _mm256_and_si256(
            _mm256_shuffle_epi8(vlo2, _mm256_and_si256(c2, nib)),
            _mm256_shuffle_epi8(vhi2, _mm256_and_si256(_mm256_srli_epi16(c2, 4), nib)),
        );
        r = _mm256_and_si256(r, r2);
    }
    _mm256_movemask_epi8(r) as u32
}

#[cfg(target_arch = "x86_64")]
impl FwdPrefixSearch {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn new(
        len: usize,
        freq_order: &[usize],
        byte_sets_raw: &[Vec<u8>],
        all_sets: Vec<TSet>,
    ) -> Self {
        debug_assert_eq!(all_sets.len(), len);
        debug_assert_eq!(byte_sets_raw.len(), len);

        let num_simd = len.min(3);
        let mut simd_offsets = [0usize; 3];
        let mut masks = TeddyMasks {
            lo: [[0u8; 32]; 3],
            hi: [[0u8; 32]; 3],
        };
        for i in 0..num_simd {
            let pos = freq_order[i];
            simd_offsets[i] = pos;
            let mut lo = [0u8; 16];
            let mut hi = [0u8; 16];
            for &b in &byte_sets_raw[pos] {
                lo[(b & 0xF) as usize] |= 0x80;
                hi[(b >> 4) as usize] |= 0x80;
            }
            masks.lo[i][..16].copy_from_slice(&lo);
            masks.lo[i][16..].copy_from_slice(&lo);
            masks.hi[i][..16].copy_from_slice(&hi);
            masks.hi[i][16..].copy_from_slice(&hi);
        }

        // build verify order: non-SIMD positions first (rarest first),
        // then SIMD positions last (already pre-filtered by SIMD)
        let is_simd = |pos: usize| simd_offsets[..num_simd].contains(&pos);
        let mut verify_order = [0u8; 16];
        let mut vi = 0;
        for &pos in freq_order {
            if pos < len && !is_simd(pos) {
                verify_order[vi] = pos as u8;
                vi += 1;
            }
        }
        for &pos in freq_order {
            if pos < len && is_simd(pos) {
                verify_order[vi] = pos as u8;
                vi += 1;
            }
        }

        let ascii = (0..num_simd).all(|i| byte_sets_raw[simd_offsets[i]].iter().all(|&b| b < 0x80));

        Self {
            len,
            num_simd,
            simd_offsets,
            masks,
            sets: all_sets,
            verify_order,
            ascii,
        }
    }

    pub fn find_fwd(&self, haystack: &[u8], start: usize) -> Option<usize> {
        unsafe { self.find_fwd_avx2(haystack, start) }
    }

    /// brute-force check for remaining positions (handles < 32 byte tails)
    fn verify_tail_fwd(&self, haystack: &[u8], start: usize) -> Option<usize> {
        if haystack.len() < self.len {
            return None;
        }
        let end = haystack.len() - self.len;
        let mut pos = start;
        'outer: while pos <= end {
            for i in 0..self.len {
                if !self.sets[i].contains_byte(haystack[pos + i]) {
                    pos += 1;
                    continue 'outer;
                }
            }
            return Some(pos);
        }
        None
    }

    #[target_feature(enable = "avx2")]
    unsafe fn find_fwd_avx2(&self, haystack: &[u8], start: usize) -> Option<usize> {
        match (self.num_simd, self.ascii) {
            (1, true) => self.teddy::<1, true>(haystack, start),
            (1, false) => self.teddy::<1, false>(haystack, start),
            (2, true) => self.teddy::<2, true>(haystack, start),
            (2, false) => self.teddy::<2, false>(haystack, start),
            (_, true) => self.teddy::<3, true>(haystack, start),
            (_, false) => self.teddy::<3, false>(haystack, start),
        }
    }

    #[target_feature(enable = "avx2")]
    unsafe fn teddy<const N: usize, const ASCII: bool>(
        &self,
        haystack: &[u8],
        start: usize,
    ) -> Option<usize> {
        let ptr = haystack.as_ptr();
        let nib = _mm256_set1_epi8(0x0F);
        let sets_ptr = self.sets.as_ptr();
        let len = self.len;
        let vo = self.verify_order.as_ptr();

        let simd_end = haystack.len().saturating_sub(31 + self.len - 1);
        let mut pos = start;

        if N == 3 {
            while pos + 32 < simd_end {
                let mask_a =
                    teddy_filter_fwd::<N, ASCII>(ptr, pos, &self.simd_offsets, &self.masks, nib);
                let mask_b = teddy_filter_fwd::<N, ASCII>(
                    ptr,
                    pos + 32,
                    &self.simd_offsets,
                    &self.masks,
                    nib,
                );
                if mask_a != 0 {
                    if let Some(m) = Self::verify_inline(ptr, pos, mask_a, sets_ptr, len, vo) {
                        return Some(m);
                    }
                }
                if mask_b != 0 {
                    if let Some(m) = Self::verify_inline(ptr, pos + 32, mask_b, sets_ptr, len, vo) {
                        return Some(m);
                    }
                }
                pos += 64;
            }
        }

        while pos < simd_end {
            let mask = teddy_filter_fwd::<N, ASCII>(ptr, pos, &self.simd_offsets, &self.masks, nib);
            if mask != 0 {
                if let Some(m) = Self::verify_inline(ptr, pos, mask, sets_ptr, len, vo) {
                    return Some(m);
                }
            }
            pos += 32;
        }
        if simd_end > 0 && pos - (simd_end - 1) < 32 {
            let p = simd_end - 1;
            let mask = teddy_filter_fwd::<N, ASCII>(ptr, p, &self.simd_offsets, &self.masks, nib)
                & (u32::MAX << (pos - p));
            if mask != 0 {
                return Self::verify_inline(ptr, p, mask, sets_ptr, len, vo);
            }
            return None;
        }
        if simd_end == 0
            && haystack.len() <= 32
            && haystack.len() >= len
            && pos <= haystack.len() - len
        {
            let mut buf = [0u8; 64];
            buf[..haystack.len()].copy_from_slice(haystack);
            let bp = buf.as_ptr();
            let last = haystack.len() - len;
            let valid = if last >= 31 {
                u32::MAX
            } else {
                (1u32 << (last + 1)) - 1
            };
            let mask = teddy_filter_fwd::<N, ASCII>(bp, 0, &self.simd_offsets, &self.masks, nib)
                & valid
                & (u32::MAX << pos);
            if mask != 0 {
                return Self::verify_inline(bp, 0, mask, sets_ptr, len, vo);
            }
            return None;
        }
        self.verify_tail_fwd(haystack, pos)
    }

    #[inline(always)]
    unsafe fn verify_inline(
        ptr: *const u8,
        pos: usize,
        mut bits: u32,
        sets_ptr: *const TSet,
        len: usize,
        verify_order: *const u8,
    ) -> Option<usize> {
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            let candidate = pos + bit;
            let base = ptr.add(candidate);
            let mut ok = true;
            let mut j = 0;
            while j < len {
                let idx = *verify_order.add(j) as usize;
                if !(*sets_ptr.add(idx)).contains_byte(*base.add(idx)) {
                    ok = false;
                    break;
                }
                j += 1;
            }
            if ok {
                return Some(candidate);
            }
            bits &= bits - 1;
        }
        None
    }
}

#[cfg(target_arch = "x86_64")]
#[cfg_attr(debug_assertions, derive(Debug))]
#[cfg_attr(
    feature = "serialize",
    derive(serde::Serialize, serde::Deserialize, Clone)
)]
pub struct FwdRangeSearch {
    pub(crate) len: usize,
    pub(crate) anchor_pos: usize,
    pub(crate) ranges: Vec<(u8, u8)>,
    pub(crate) sets: Vec<TSet>,
}

#[cfg(target_arch = "x86_64")]
impl FwdRangeSearch {
    pub fn new(len: usize, anchor_pos: usize, ranges: Vec<(u8, u8)>, sets: Vec<TSet>) -> Self {
        debug_assert!(!ranges.is_empty() && ranges.len() <= 3);
        debug_assert!(anchor_pos < len);
        Self {
            len,
            anchor_pos,
            ranges,
            sets,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn find_fwd(&self, haystack: &[u8], start: usize) -> Option<usize> {
        unsafe { self.find_fwd_avx2(haystack, start) }
    }

    fn verify_tail_fwd(&self, haystack: &[u8], start: usize) -> Option<usize> {
        if haystack.len() < self.len {
            return None;
        }
        let end = haystack.len() - self.len;
        let mut pos = start;
        'outer: while pos <= end {
            for i in 0..self.len {
                if !self.sets[i].contains_byte(haystack[pos + i]) {
                    pos += 1;
                    continue 'outer;
                }
            }
            return Some(pos);
        }
        None
    }

    #[target_feature(enable = "avx2")]
    unsafe fn find_fwd_avx2(&self, haystack: &[u8], start: usize) -> Option<usize> {
        let ptr = haystack.as_ptr();
        let n = self.ranges.len();
        let anchor = self.anchor_pos;
        let lo0 = _mm256_set1_epi8(self.ranges[0].0 as i8);
        let hi0 = _mm256_set1_epi8(self.ranges[0].1 as i8);

        let simd_end = haystack.len().saturating_sub(31 + self.len - 1);
        let mut pos = start;

        while pos < simd_end {
            let chunk = _mm256_loadu_si256(ptr.add(pos + anchor) as *const __m256i);
            let ge0 = _mm256_cmpeq_epi8(_mm256_max_epu8(chunk, lo0), chunk);
            let le0 = _mm256_cmpeq_epi8(_mm256_min_epu8(chunk, hi0), chunk);
            let mut mask = _mm256_movemask_epi8(_mm256_and_si256(ge0, le0)) as u32;
            if n >= 2 {
                let lo1 = _mm256_set1_epi8(self.ranges[1].0 as i8);
                let hi1 = _mm256_set1_epi8(self.ranges[1].1 as i8);
                let ge1 = _mm256_cmpeq_epi8(_mm256_max_epu8(chunk, lo1), chunk);
                let le1 = _mm256_cmpeq_epi8(_mm256_min_epu8(chunk, hi1), chunk);
                mask |= _mm256_movemask_epi8(_mm256_and_si256(ge1, le1)) as u32;
            }
            if n >= 3 {
                let lo2 = _mm256_set1_epi8(self.ranges[2].0 as i8);
                let hi2 = _mm256_set1_epi8(self.ranges[2].1 as i8);
                let ge2 = _mm256_cmpeq_epi8(_mm256_max_epu8(chunk, lo2), chunk);
                let le2 = _mm256_cmpeq_epi8(_mm256_min_epu8(chunk, hi2), chunk);
                mask |= _mm256_movemask_epi8(_mm256_and_si256(ge2, le2)) as u32;
            }
            while mask != 0 {
                let bit = mask.trailing_zeros() as usize;
                let candidate = pos + bit;
                let mut ok = true;
                for (i, set) in self.sets.iter().enumerate().take(self.len) {
                    if !set.contains_byte(*ptr.add(candidate + i)) {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    return Some(candidate);
                }
                mask &= mask - 1;
            }
            pos += 32;
        }
        self.verify_tail_fwd(haystack, pos)
    }
}

#[cfg(target_arch = "aarch64")]
#[cfg_attr(debug_assertions, derive(Debug))]
#[cfg_attr(
    feature = "serialize",
    derive(serde::Serialize, serde::Deserialize, Clone)
)]
pub struct FwdRangeSearch {
    pub(crate) len: usize,
    pub(crate) anchor_pos: usize,
    pub(crate) ranges: Vec<(u8, u8)>,
    pub(crate) sets: Vec<TSet>,
}

#[cfg(target_arch = "aarch64")]
impl FwdRangeSearch {
    pub fn new(len: usize, anchor_pos: usize, ranges: Vec<(u8, u8)>, sets: Vec<TSet>) -> Self {
        debug_assert!(!ranges.is_empty() && ranges.len() <= 3);
        debug_assert!(anchor_pos < len);
        Self {
            len,
            anchor_pos,
            ranges,
            sets,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn find_fwd(&self, haystack: &[u8], start: usize) -> Option<usize> {
        unsafe { self.find_fwd_neon(haystack, start) }
    }

    fn verify_tail_fwd(&self, haystack: &[u8], start: usize) -> Option<usize> {
        if haystack.len() < self.len {
            return None;
        }
        let end = haystack.len() - self.len;
        let mut pos = start;
        'outer: while pos <= end {
            for i in 0..self.len {
                if !self.sets[i].contains_byte(haystack[pos + i]) {
                    pos += 1;
                    continue 'outer;
                }
            }
            return Some(pos);
        }
        None
    }

    unsafe fn find_fwd_neon(&self, haystack: &[u8], start: usize) -> Option<usize> {
        use neon::neon_movemask;
        use std::arch::aarch64::*;

        let ptr = haystack.as_ptr();
        let n = self.ranges.len();
        let anchor = self.anchor_pos;
        let lo0 = vdupq_n_u8(self.ranges[0].0);
        let hi0 = vdupq_n_u8(self.ranges[0].1);

        let simd_end = haystack.len().saturating_sub(15 + self.len - 1);
        let mut pos = start;

        while pos < simd_end {
            let chunk = vld1q_u8(ptr.add(pos + anchor));
            let in0 = vandq_u8(vcgeq_u8(chunk, lo0), vcleq_u8(chunk, hi0));
            let combined = if n >= 3 {
                let lo1 = vdupq_n_u8(self.ranges[1].0);
                let hi1 = vdupq_n_u8(self.ranges[1].1);
                let lo2 = vdupq_n_u8(self.ranges[2].0);
                let hi2 = vdupq_n_u8(self.ranges[2].1);
                let in1 = vandq_u8(vcgeq_u8(chunk, lo1), vcleq_u8(chunk, hi1));
                let in2 = vandq_u8(vcgeq_u8(chunk, lo2), vcleq_u8(chunk, hi2));
                vorrq_u8(in0, vorrq_u8(in1, in2))
            } else if n >= 2 {
                let lo1 = vdupq_n_u8(self.ranges[1].0);
                let hi1 = vdupq_n_u8(self.ranges[1].1);
                let in1 = vandq_u8(vcgeq_u8(chunk, lo1), vcleq_u8(chunk, hi1));
                vorrq_u8(in0, in1)
            } else {
                in0
            };
            let mut mask = neon_movemask(combined) as u32;
            while mask != 0 {
                let bit = mask.trailing_zeros() as usize;
                let candidate = pos + bit;
                let mut ok = true;
                for (i, set) in self.sets.iter().enumerate().take(self.len) {
                    if !set.contains_byte(*ptr.add(candidate + i)) {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    return Some(candidate);
                }
                mask &= mask - 1;
            }
            pos += 16;
        }
        self.verify_tail_fwd(haystack, pos)
    }
}

#[cfg(target_arch = "x86_64")]
#[cfg_attr(feature = "serialize", derive(serde::Serialize, serde::Deserialize))]
pub struct RevSearchRanges {
    pub(crate) ranges: Vec<(u8, u8)>,
}

#[cfg(target_arch = "x86_64")]
impl RevSearchRanges {
    pub fn new(ranges: Vec<(u8, u8)>) -> Self {
        debug_assert!(!ranges.is_empty() && ranges.len() <= 4);
        Self { ranges }
    }

    pub fn ranges(&self) -> &[(u8, u8)] {
        &self.ranges
    }

    pub fn find_rev(&self, haystack: &[u8]) -> Option<usize> {
        unsafe { self.search_avx2::<false>(haystack) }
    }

    pub fn find_fwd(&self, haystack: &[u8]) -> Option<usize> {
        unsafe { self.search_avx2::<true>(haystack) }
    }

    #[target_feature(enable = "avx2")]
    unsafe fn search_avx2<const FWD: bool>(&self, haystack: &[u8]) -> Option<usize> {
        let len = haystack.len();
        if len == 0 {
            return None;
        }
        let ptr = haystack.as_ptr();
        let n = self.ranges.len();
        let lo0 = _mm256_set1_epi8(self.ranges[0].0 as i8);
        let hi0 = _mm256_set1_epi8(self.ranges[0].1 as i8);

        macro_rules! compute_mask {
            ($chunk:expr) => {{
                let chunk = $chunk;
                let ge0 = _mm256_cmpeq_epi8(_mm256_max_epu8(chunk, lo0), chunk);
                let le0 = _mm256_cmpeq_epi8(_mm256_min_epu8(chunk, hi0), chunk);
                let mut mask = _mm256_movemask_epi8(_mm256_and_si256(ge0, le0)) as u32;
                if n >= 2 {
                    let lo1 = _mm256_set1_epi8(self.ranges[1].0 as i8);
                    let hi1 = _mm256_set1_epi8(self.ranges[1].1 as i8);
                    let ge1 = _mm256_cmpeq_epi8(_mm256_max_epu8(chunk, lo1), chunk);
                    let le1 = _mm256_cmpeq_epi8(_mm256_min_epu8(chunk, hi1), chunk);
                    mask |= _mm256_movemask_epi8(_mm256_and_si256(ge1, le1)) as u32;
                }
                if n >= 3 {
                    let lo2 = _mm256_set1_epi8(self.ranges[2].0 as i8);
                    let hi2 = _mm256_set1_epi8(self.ranges[2].1 as i8);
                    let ge2 = _mm256_cmpeq_epi8(_mm256_max_epu8(chunk, lo2), chunk);
                    let le2 = _mm256_cmpeq_epi8(_mm256_min_epu8(chunk, hi2), chunk);
                    mask |= _mm256_movemask_epi8(_mm256_and_si256(ge2, le2)) as u32;
                }
                if n >= 4 {
                    let lo3 = _mm256_set1_epi8(self.ranges[3].0 as i8);
                    let hi3 = _mm256_set1_epi8(self.ranges[3].1 as i8);
                    let ge3 = _mm256_cmpeq_epi8(_mm256_max_epu8(chunk, lo3), chunk);
                    let le3 = _mm256_cmpeq_epi8(_mm256_min_epu8(chunk, hi3), chunk);
                    mask |= _mm256_movemask_epi8(_mm256_and_si256(ge3, le3)) as u32;
                }
                mask
            }};
        }

        if FWD {
            let mut pos = 0;
            while pos + 32 <= len {
                let mask = compute_mask!(_mm256_loadu_si256(ptr.add(pos) as *const __m256i));
                if mask != 0 {
                    return Some(pos + mask.trailing_zeros() as usize);
                }
                pos += 32;
            }
            if pos < len {
                let mut buf = [0u8; 32];
                buf[..len - pos].copy_from_slice(&haystack[pos..]);
                let mut mask = compute_mask!(_mm256_loadu_si256(buf.as_ptr() as *const __m256i));
                mask &= (1u32 << (len - pos)) - 1;
                if mask != 0 {
                    return Some(pos + mask.trailing_zeros() as usize);
                }
            }
        } else {
            if len >= 32 {
                let mut pos = len - 32;
                loop {
                    let mask = compute_mask!(_mm256_loadu_si256(ptr.add(pos) as *const __m256i));
                    if mask != 0 {
                        return Some(pos + 31 - mask.leading_zeros() as usize);
                    }
                    if pos < 32 {
                        break;
                    }
                    pos -= 32;
                }
            }
            let gap = if len >= 32 { len % 32 } else { len };
            if gap > 0 {
                let mut buf = [0u8; 32];
                buf[..gap].copy_from_slice(&haystack[..gap]);
                let mut mask = compute_mask!(_mm256_loadu_si256(buf.as_ptr() as *const __m256i));
                mask &= (1u32 << gap) - 1;
                if mask != 0 {
                    return Some(31 - mask.leading_zeros() as usize);
                }
            }
        }
        None
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::{FwdLiteralSearch, RevLiteralInner, RevSearchBytes};

    fn lcg_bytes(seed: &mut u64, len: usize, alphabet: &[u8]) -> Vec<u8> {
        (0..len)
            .map(|_| {
                *seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                alphabet[(*seed >> 33) as usize % alphabet.len()]
            })
            .collect()
    }

    fn naive_fwd(hay: &[u8], set: &[u8]) -> Option<usize> {
        hay.iter().position(|b| set.contains(b))
    }

    fn naive_rev(hay: &[u8], set: &[u8]) -> Option<usize> {
        hay.iter().rposition(|b| set.contains(b))
    }

    fn naive_literal_rev(hay: &[u8], needle: &[u8], end: usize) -> Option<usize> {
        if end + 1 < needle.len() {
            return None;
        }
        (0..=end + 1 - needle.len())
            .rev()
            .find(|&s| hay[s..].starts_with(needle))
            .map(|s| s + needle.len() - 1)
    }

    #[test]
    fn rev_search_bytes_matches_naive_across_lengths() {
        let mut seed = 0x9e3779b97f4a7c15u64;
        let sets: [&[u8]; 3] = [b"=", b"=q", b"=qz"];
        for len in 0..=600 {
            for alphabet in [&b"ab"[..], &b"abcdefgh=qz"[..]] {
                let hay = lcg_bytes(&mut seed, len, alphabet);
                for set in sets {
                    let s = RevSearchBytes::new(set.to_vec());
                    assert_eq!(
                        s.find_fwd(&hay),
                        naive_fwd(&hay, set),
                        "fwd len={len} set={set:?}"
                    );
                    assert_eq!(
                        s.find_rev(&hay),
                        naive_rev(&hay, set),
                        "rev len={len} set={set:?}"
                    );
                }
                for pos in (0..len).step_by(37) {
                    let mut planted = hay.clone();
                    planted[pos] = b'=';
                    let s = RevSearchBytes::new(vec![b'=']);
                    assert_eq!(s.find_fwd(&planted), naive_fwd(&planted, b"="));
                    assert_eq!(s.find_rev(&planted), naive_rev(&planted, b"="));
                }
            }
        }
    }

    fn plant(base: &[u8], needle: &[u8], step: usize) -> Vec<u8> {
        let mut hay = base.to_vec();
        for pos in (0..hay.len().saturating_sub(needle.len())).step_by(step) {
            hay[pos..pos + needle.len()].copy_from_slice(needle);
        }
        hay
    }

    #[test]
    fn fwd_literal_matches_naive_across_lengths() {
        let mut seed = 0x243f6a8885a308d3u64;
        let lit = FwdLiteralSearch::new(b"=");
        for len in 0..=400 {
            let dense = lcg_bytes(&mut seed, len, b"ab=c");
            let sparse = lcg_bytes(&mut seed, len, b"abc");
            let mut hays = vec![dense, sparse.clone()];
            hays.extend([97, 173, 251, 300, 419].map(|step| plant(&sparse, b"=", step)));
            for hay in hays {
                assert_eq!(
                    lit.find_fwd(&hay),
                    hay.iter().position(|&b| b == b'='),
                    "find_fwd len={len}"
                );
                let mut all = Vec::new();
                lit.find_all_fixed(&hay, &mut all);
                let expect: Vec<(usize, usize)> = hay
                    .iter()
                    .enumerate()
                    .filter(|(_, &b)| b == b'=')
                    .map(|(i, _)| (i, i + 1))
                    .collect();
                assert_eq!(all, expect, "find_all len={len}");
            }
        }
    }

    #[test]
    fn rev_literal_matches_naive_across_lengths() {
        let mut seed = 0xd1b54a32d192ed03u64;
        let needles: [&[u8]; 3] = [b"=", b"ab", b"a=b"];
        for len in 0..=400 {
            let dense = lcg_bytes(&mut seed, len, b"ab=c");
            let sparse = lcg_bytes(&mut seed, len, b"abc");
            for needle in needles {
                let lit = RevLiteralInner::new(needle.to_vec(), 0);
                let mut hays = vec![dense.clone()];
                hays.extend([97, 173, 251, 300, 419].map(|step| plant(&sparse, needle, step)));
                for hay in hays {
                    for end in 0..len {
                        assert_eq!(
                            lit.find_rev(&hay, end),
                            naive_literal_rev(&hay, needle, end),
                            "len={len} end={end} needle={needle:?}"
                        );
                    }
                }
            }
        }
    }
}
