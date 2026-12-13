//! First delimiter search for simfiles, courses and reports.
#[cfg(target_arch = "x86")]
use std::arch::x86 as simd;
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64 as simd;

// Subtraction can set extra bits *after* the first hit. Only the lowest
// set bit is used, so OR-ing the masks for several delimiters is exact.
#[inline]
fn word_hits<const N: usize>(word: &[u8; 8], keys: [u8; N]) -> u64 {
    const LO: u64 = 0x0101_0101_0101_0101;
    let mut hits = 0;
    for key in keys {
        let x = u64::from_le_bytes(*word) ^ (u64::from(key) * LO);
        hits |= x.wrapping_sub(LO) & !x;
    }
    hits & (LO * 128)
}

#[cfg(target_feature = "sse2")]
#[inline]
fn first16<const N: usize>(block: &[u8; 16], keys: [u8; N]) -> usize {
    use simd::{
        _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128, _mm_set1_epi8,
        _mm_setzero_si128,
    };
    // SAFETY: SSE2 is enabled and block is exactly one unaligned vector.
    unsafe {
        let bytes = _mm_loadu_si128(block.as_ptr().cast());
        let mut hits = _mm_setzero_si128();
        for key in keys {
            hits = _mm_or_si128(hits, _mm_cmpeq_epi8(bytes, _mm_set1_epi8(key as i8)));
        }
        (_mm_movemask_epi8(hits) as u16).trailing_zeros() as usize
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[inline]
fn first16<const N: usize>(block: &[u8; 16], keys: [u8; N]) -> usize {
    use std::arch::aarch64::*;
    const LANES: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    // SAFETY: NEON is enabled and both arrays contain 16 bytes.
    unsafe {
        let bytes = vld1q_u8(block.as_ptr());
        let mut hits = vdupq_n_u8(0);
        for key in keys {
            hits = vorrq_u8(hits, vceqq_u8(bytes, vdupq_n_u8(key)));
        }
        vminvq_u8(vbslq_u8(hits, vld1q_u8(LANES.as_ptr()), vdupq_n_u8(16))) as usize
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline]
fn first16<const N: usize>(block: &[u8; 16], keys: [u8; N]) -> usize {
    use std::arch::wasm32::*;
    // SAFETY: block is exactly one readable SIMD vector.
    let bytes = unsafe { v128_load(block.as_ptr().cast()) };
    let mut hits = u8x16_splat(0);
    for key in keys {
        hits = v128_or(hits, u8x16_eq(bytes, u8x16_splat(key)));
    }
    u8x16_bitmask(hits).trailing_zeros() as usize
}

#[cfg(not(any(
    target_feature = "sse2",
    all(target_arch = "aarch64", target_feature = "neon"),
    all(target_arch = "wasm32", target_feature = "simd128")
)))]
#[inline]
fn first16<const N: usize>(block: &[u8; 16], keys: [u8; N]) -> usize {
    let (words, _) = block.as_chunks::<8>();
    let bits =
        u128::from(word_hits(&words[0], keys)) | (u128::from(word_hits(&words[1], keys)) << 64);
    bits.trailing_zeros() as usize / 8
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
fn bulk<const N: usize>(bytes: &[u8], keys: [u8; N]) -> Option<usize> {
    use simd::{
        _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_or_si256,
        _mm256_set1_epi8, _mm256_setzero_si256,
    };
    let keys = keys.map(|key| _mm256_set1_epi8(key as i8));
    let compare = |block: &[u8; 32]| {
        // SAFETY: AVX2 is enabled and block is one complete vector.
        let v = unsafe { _mm256_loadu_si256(block.as_ptr().cast()) };
        let mut hits = _mm256_setzero_si256();
        for key in keys {
            hits = _mm256_or_si256(hits, _mm256_cmpeq_epi8(v, key));
        }
        hits
    };
    let first = _mm256_movemask_epi8(compare(bytes.first_chunk()?));
    if first != 0 {
        return Some(first.trailing_zeros() as usize);
    }
    // Keep the four loads in each iteration within cache lines.
    let start = 32 - bytes.as_ptr().addr() % 32;
    let (blocks, tail) = bytes[start..].as_chunks::<128>();
    for (i, block) in blocks.iter().enumerate() {
        let [a, b, c, d] = block.as_chunks::<32>().0 else {
            unreachable!()
        };
        let hits = [compare(a), compare(b), compare(c), compare(d)];
        let all = _mm256_or_si256(
            _mm256_or_si256(hits[0], hits[1]),
            _mm256_or_si256(hits[2], hits[3]),
        );
        if _mm256_movemask_epi8(all) != 0 {
            for (j, h) in hits.into_iter().enumerate() {
                let mask = _mm256_movemask_epi8(h);
                if mask != 0 {
                    return Some(start + i * 128 + j * 32 + mask.trailing_zeros() as usize);
                }
            }
        }
    }
    let mut at = bytes.len() - tail.len();
    while at < bytes.len() {
        // Overlap the last complete vector. Earlier bytes are known misses.
        at = at.min(bytes.len() - 32);
        let mask = _mm256_movemask_epi8(compare(bytes[at..].first_chunk()?));
        if mask != 0 {
            return Some(at + mask.trailing_zeros() as usize);
        }
        at += 32;
    }
    None
}

fn find_short<const N: usize>(bytes: &[u8], keys: [u8; N]) -> Option<usize> {
    if let Some(word) = bytes.first_chunk::<8>() {
        let hits = word_hits(word, keys);
        if hits != 0 {
            return Some(hits.trailing_zeros() as usize / 8);
        }
        let hits = word_hits(bytes.last_chunk()?, keys);
        return (hits != 0).then(|| bytes.len() - 8 + hits.trailing_zeros() as usize / 8);
    }
    bytes.iter().position(|v| keys.contains(v))
}

// Keep the common case of nearby metadata delimiters in the caller.
#[must_use]
#[inline(always)]
pub fn find_any<const N: usize>(bytes: &[u8], keys: [u8; N]) -> Option<usize> {
    let Some(first) = bytes.first_chunk::<16>() else {
        return find_short(bytes, keys);
    };
    let index = first16(first, keys);
    if index < 16 {
        return Some(index);
    }
    find_rest(bytes, keys)
}

fn find_rest<const N: usize>(bytes: &[u8], keys: [u8; N]) -> Option<usize> {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if bytes.len() >= 144 && std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 was detected and at least 128 bytes remain.
        return unsafe { bulk(&bytes[16..], keys) }.map(|i| i + 16);
    }
    let mut at = 16;
    while at < bytes.len() {
        at = at.min(bytes.len() - 16);
        let index = first16(bytes[at..].first_chunk()?, keys);
        if index < 16 {
            return Some(at + index);
        }
        at += 16;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delimiter_boundaries() {
        let mut buf = [0x81; 576];
        for start in 0..32 {
            for len in 0..=512 {
                let data = &mut buf[start..start + len];
                assert_eq!(find_any(data, [0, 0x80, 255]), None);
                if len == 0 {
                    continue;
                }
                data[len - 1] = 0x80;
                assert_eq!(find_any(data, [0x80]), Some(len - 1));
                data[len / 2] = 0;
                assert_eq!(find_any(data, [0x80, 0]), Some(len / 2));
                data[len / 3] = 255;
                assert_eq!(find_any(data, [0, 0x80, 255]), Some(len / 3));
                data[len / 4] = b'/';
                assert_eq!(find_any(data, *b"\n,;/"), Some(len / 4));
                data.fill(0x81);
            }
        }
    }
}
