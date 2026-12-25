// SHA-1 notation conventionally names its state words a-e; retaining it keeps
// the unrolled rounds reviewable.
#![allow(clippy::many_single_char_names)]

use std::mem::MaybeUninit;

const SHA1_INIT: [u32; 5] = [
    0x6745_2301,
    0xefcd_ab89,
    0x98ba_dcfe,
    0x1032_5476,
    0xc3d2_e1f0,
];

const SHA1_K: [u32; 4] = [0x5a82_7999, 0x6ed9_eba1, 0x8f1b_bcdc, 0xca62_c1d6];

const STREAM_BUFFER_LEN: usize = 8 * 1024;

/// Reusable measure-row and byte storage for hashing multiple charts in sequence.
///
/// Includes 8 KiB of inline staging storage, initialized once when scratch is created.
pub struct NoteHashScratch {
    rows: NoteHashRows,
    staging: [MaybeUninit<u8>; STREAM_BUFFER_LEN],
}

impl Default for NoteHashScratch {
    fn default() -> Self {
        Self {
            rows: NoteHashRows::Empty,
            staging: [MaybeUninit::uninit(); STREAM_BUFFER_LEN],
        }
    }
}

#[derive(Default)]
enum NoteHashRows {
    #[default]
    Empty,
    Rows4(Vec<[u8; 4]>),
    Rows5(Vec<[u8; 5]>),
    Rows8(Vec<[u8; 8]>),
    Rows10(Vec<[u8; 10]>),
}

struct Sha1Stream<'a> {
    state: [u32; 5],
    block: [u8; 64],
    block_len: usize,
    total_len: usize,
    staging: &'a mut [MaybeUninit<u8>; STREAM_BUFFER_LEN],
    staging_len: usize,
}

impl<'a> Sha1Stream<'a> {
    fn new(staging: &'a mut [MaybeUninit<u8>; STREAM_BUFFER_LEN]) -> Self {
        // Only staging[..staging_len] is read, so previous chart bytes need no clearing.
        Self {
            state: SHA1_INIT,
            block: [0; 64],
            block_len: 0,
            total_len: 0,
            staging,
            staging_len: 0,
        }
    }

    #[inline(always)]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() > self.staging.len() {
            self.flush();
            sha1_update(&mut self.state, &mut self.block, &mut self.block_len, bytes);
            self.total_len += bytes.len();
            return;
        }
        if bytes.len() > self.staging.len() - self.staging_len {
            self.flush();
        }
        // SAFETY: `bytes.len() <= self.staging.len() - self.staging_len`, and
        // `MaybeUninit<u8>` has the exact layout of `u8`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                self.staging.as_mut_ptr().cast::<u8>().add(self.staging_len),
                bytes.len(),
            );
        }
        self.staging_len += bytes.len();
    }

    #[inline(always)]
    fn write_measure<const LANES: usize>(
        &mut self,
        measure: &[[u8; LANES]],
        separator: bool,
        pending_newline: &mut bool,
    ) {
        let max_bytes = measure.len() * (LANES + 1) + 2;
        if max_bytes > self.staging.len() - self.staging_len {
            self.flush();
        }
        if max_bytes <= self.staging.len() {
            // SAFETY: `self.staging_len + max_bytes <= STREAM_BUFFER_LEN` and at most
            // `max_bytes` bytes are written below.
            unsafe {
                let base = self.staging.as_mut_ptr().cast::<u8>();
                let mut dst = base.add(self.staging_len);
                if !measure.is_empty() {
                    if *pending_newline {
                        *dst = b'\n';
                        dst = dst.add(1);
                    }
                    if LANES == 4 {
                        let (rows4, []) = measure.as_flattened().as_chunks::<4>() else {
                            unreachable!()
                        };
                        let (quads, rem) = rows4.as_chunks::<4>();
                        for quad in quads {
                            crate::stats::write_four_rows_4_nl(dst, quad);
                            dst = dst.add(20);
                        }
                        for row in rem {
                            std::ptr::copy_nonoverlapping(row.as_ptr(), dst, 4);
                            *dst.add(4) = b'\n';
                            dst = dst.add(5);
                        }
                    } else {
                        for row in measure {
                            std::ptr::copy_nonoverlapping(row.as_ptr(), dst, LANES);
                            *dst.add(LANES) = b'\n';
                            dst = dst.add(LANES + 1);
                        }
                    }
                    if separator {
                        *dst = b',';
                        dst = dst.add(1);
                    } else {
                        // Drop trailing newline after the last row.
                        dst = dst.sub(1);
                    }
                    *pending_newline = true;
                } else if separator {
                    if *pending_newline {
                        *dst = b'\n';
                        dst = dst.add(1);
                    }
                    *dst = b',';
                    dst = dst.add(1);
                    *pending_newline = true;
                }
                self.staging_len = dst.offset_from(base) as usize;
            }
            return;
        }
        for row in measure {
            if *pending_newline {
                self.write(b"\n");
            }
            self.write(row);
            *pending_newline = true;
        }
        if separator {
            if *pending_newline {
                self.write(b"\n");
            }
            self.write(b",");
            *pending_newline = true;
        }
    }

    #[inline(always)]
    fn flush(&mut self) {
        if self.staging_len == 0 {
            return;
        }
        // SAFETY: `staging[..self.staging_len]` was initialized before `staging_len` grew.
        let bytes = unsafe {
            std::slice::from_raw_parts(self.staging.as_ptr().cast::<u8>(), self.staging_len)
        };
        sha1_update(&mut self.state, &mut self.block, &mut self.block_len, bytes);
        self.total_len += self.staging_len;
        self.staging_len = 0;
    }

    fn finish(mut self, suffix: &[u8]) -> [u8; 20] {
        self.flush();
        sha1_digest_suffix(
            self.state,
            self.block,
            self.block_len,
            self.total_len,
            suffix,
        )
    }
}

/// Message words in groups of four, first word lowest.
#[cfg(target_feature = "sse2")]
mod words {
    #[cfg(target_arch = "x86")]
    use std::arch::x86 as simd;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64 as simd;

    use simd::{
        __m128i, _mm_add_epi32, _mm_castps_si128, _mm_castsi128_ps, _mm_or_si128, _mm_set_epi32,
        _mm_set1_epi32, _mm_setzero_si128, _mm_shuffle_ps, _mm_slli_epi32, _mm_slli_si128,
        _mm_srli_epi32, _mm_srli_si128, _mm_storeu_si128, _mm_unpacklo_epi64, _mm_xor_si128,
    };

    pub type Words = __m128i;

    #[inline(always)]
    pub fn zero() -> Words {
        // SAFETY: SSE2 is enabled for the whole build.
        unsafe { _mm_setzero_si128() }
    }

    #[inline(always)]
    pub fn load(words: [u32; 4]) -> Words {
        let [a, b, c, d] = words.map(u32::cast_signed);
        // SAFETY: SSE2 is enabled for the whole build.
        unsafe { _mm_set_epi32(d, c, b, a) }
    }

    #[inline(always)]
    pub fn add_key(words: Words, key: u32) -> [u32; 4] {
        let mut out = [0; 4];
        // SAFETY: SSE2 is enabled for the whole build and `out` holds one vector.
        unsafe {
            let keyed = _mm_add_epi32(words, _mm_set1_epi32(key.cast_signed()));
            _mm_storeu_si128(out.as_mut_ptr().cast(), keyed);
        }
        out
    }

    #[inline(always)]
    pub fn near(w: &[Words; 20], i: usize) -> Words {
        // SAFETY: SSE2 is enabled for the whole build.
        unsafe {
            let back14 = _mm_unpacklo_epi64(_mm_srli_si128::<8>(w[i - 4]), w[i - 3]);
            let back3 = _mm_srli_si128::<4>(w[i - 1]);
            let mixed = _mm_xor_si128(
                _mm_xor_si128(w[i - 4], back14),
                _mm_xor_si128(w[i - 2], back3),
            );
            let turned = _mm_or_si128(_mm_add_epi32(mixed, mixed), _mm_srli_epi32::<31>(mixed));
            // The last word also mixes in the first one, which is only known now.
            let first = _mm_slli_si128::<12>(mixed);
            let late = _mm_or_si128(_mm_slli_epi32::<2>(first), _mm_srli_epi32::<30>(first));
            _mm_xor_si128(turned, late)
        }
    }

    #[inline(always)]
    pub fn far(w: &[Words; 20], i: usize) -> Words {
        // SAFETY: SSE2 is enabled for the whole build.
        unsafe {
            let back6 = _mm_castps_si128(_mm_shuffle_ps::<0b01_00_11_10>(
                _mm_castsi128_ps(w[i - 2]),
                _mm_castsi128_ps(w[i - 1]),
            ));
            let mixed = _mm_xor_si128(
                _mm_xor_si128(back6, w[i - 4]),
                _mm_xor_si128(w[i - 7], w[i - 8]),
            );
            _mm_or_si128(_mm_slli_epi32::<2>(mixed), _mm_srli_epi32::<30>(mixed))
        }
    }
}

/// Message words in groups of four, first word lowest.
#[cfg(not(target_feature = "sse2"))]
mod words {
    pub type Words = [u32; 4];

    #[inline(always)]
    pub const fn zero() -> Words {
        [0; 4]
    }

    #[inline(always)]
    pub const fn load(words: [u32; 4]) -> Words {
        words
    }

    #[inline(always)]
    pub fn add_key(words: Words, key: u32) -> [u32; 4] {
        words.map(|word| word.wrapping_add(key))
    }

    #[inline(always)]
    pub fn near(w: &[Words; 20], i: usize) -> Words {
        let mut out = [0; 4];
        for lane in 0..4 {
            let back = |distance: usize| {
                let at = 4 * i + lane - distance;
                w[at / 4][at % 4]
            };
            let back3 = if lane == 3 { out[0] } else { back(3) };
            out[lane] = (back3 ^ back(8) ^ back(14) ^ back(16)).rotate_left(1);
        }
        out
    }

    #[inline(always)]
    pub fn far(w: &[Words; 20], i: usize) -> Words {
        let back6 = [w[i - 2][2], w[i - 2][3], w[i - 1][0], w[i - 1][1]];
        std::array::from_fn(|lane| {
            (back6[lane] ^ w[i - 4][lane] ^ w[i - 7][lane] ^ w[i - 8][lane]).rotate_left(2)
        })
    }
}

#[inline(always)]
const fn choose(b: u32, c: u32, d: u32) -> u32 {
    d ^ (b & (c ^ d))
}

#[inline(always)]
const fn parity(b: u32, c: u32, d: u32) -> u32 {
    b ^ c ^ d
}

#[inline(always)]
const fn majority(b: u32, c: u32, d: u32) -> u32 {
    // The two terms share no bits, so adding them equals or-ing them.
    (b & c).wrapping_add(d & (b ^ c))
}

macro_rules! round {
    ($mix:ident, $wk:expr, $a:ident, $b:ident, $c:ident, $d:ident, $e:ident) => {
        $e = $e
            .wrapping_add($wk)
            .wrapping_add($a.rotate_left(5))
            .wrapping_add($mix($b, $c, $d));
        $b = $b.rotate_left(30);
    };
}

// Four rounds right after computing their words, so both overlap in the CPU.
// Renaming the state between rounds replaces moving it.
macro_rules! rounds4 {
    ($mix:ident, $w:ident, $i:expr, $words:expr, $a:ident, $b:ident, $c:ident, $d:ident, $e:ident) => {
        $w[$i] = $words;
        let wk = words::add_key($w[$i], SHA1_K[$i / 5]);
        round!($mix, wk[0], $a, $b, $c, $d, $e);
        round!($mix, wk[1], $e, $a, $b, $c, $d);
        round!($mix, wk[2], $d, $e, $a, $b, $c);
        round!($mix, wk[3], $c, $d, $e, $a, $b);
    };
}

/// Words 16..32 follow the standard recurrence. Later words use its square,
/// `w[t] = rol2(w[t-6] ^ w[t-16] ^ w[t-28] ^ w[t-32])`, whose four lanes do not
/// depend on each other.
#[inline(always)]
fn sha1_compress_block(state: &mut [u32; 5], block: &[u8; 64]) {
    let bytes = block.as_chunks::<4>().0;
    let load = |i: usize| {
        words::load(std::array::from_fn(|lane| {
            u32::from_be_bytes(bytes[4 * i + lane])
        }))
    };
    let mut w = [words::zero(); 20];
    let [mut a, mut b, mut c, mut d, mut e] = *state;

    rounds4!(choose, w, 0, load(0), a, b, c, d, e);
    rounds4!(choose, w, 1, load(1), b, c, d, e, a);
    rounds4!(choose, w, 2, load(2), c, d, e, a, b);
    rounds4!(choose, w, 3, load(3), d, e, a, b, c);
    rounds4!(choose, w, 4, words::near(&w, 4), e, a, b, c, d);

    rounds4!(parity, w, 5, words::near(&w, 5), a, b, c, d, e);
    rounds4!(parity, w, 6, words::near(&w, 6), b, c, d, e, a);
    rounds4!(parity, w, 7, words::near(&w, 7), c, d, e, a, b);
    rounds4!(parity, w, 8, words::far(&w, 8), d, e, a, b, c);
    rounds4!(parity, w, 9, words::far(&w, 9), e, a, b, c, d);

    rounds4!(majority, w, 10, words::far(&w, 10), a, b, c, d, e);
    rounds4!(majority, w, 11, words::far(&w, 11), b, c, d, e, a);
    rounds4!(majority, w, 12, words::far(&w, 12), c, d, e, a, b);
    rounds4!(majority, w, 13, words::far(&w, 13), d, e, a, b, c);
    rounds4!(majority, w, 14, words::far(&w, 14), e, a, b, c, d);

    rounds4!(parity, w, 15, words::far(&w, 15), a, b, c, d, e);
    rounds4!(parity, w, 16, words::far(&w, 16), b, c, d, e, a);
    rounds4!(parity, w, 17, words::far(&w, 17), c, d, e, a, b);
    rounds4!(parity, w, 18, words::far(&w, 18), d, e, a, b, c);
    rounds4!(parity, w, 19, words::far(&w, 19), e, a, b, c, d);

    for (word, add) in state.iter_mut().zip([a, b, c, d, e]) {
        *word = word.wrapping_add(add);
    }
}

// The same rounds, compiled to instructions that need no register copies.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx,bmi1,bmi2")]
fn sha1_compress_bmi(state: &mut [u32; 5], blocks: &[[u8; 64]]) {
    for block in blocks {
        sha1_compress_block(state, block);
    }
}

/// The rounds on the SHA extensions, which run four of them per instruction.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
mod sha_ni {
    #[cfg(target_arch = "x86")]
    use std::arch::x86 as simd;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64 as simd;

    use simd::{
        __m128i, _mm_add_epi32, _mm_extract_epi32, _mm_loadu_si128, _mm_set_epi8, _mm_set_epi32,
        _mm_sha1msg1_epu32, _mm_sha1msg2_epu32, _mm_sha1nexte_epu32, _mm_sha1rnds4_epu32,
        _mm_shuffle_epi8, _mm_shuffle_epi32, _mm_storeu_si128, _mm_xor_si128,
    };

    pub fn is_available() -> bool {
        is_x86_feature_detected!("sha")
            && is_x86_feature_detected!("ssse3")
            && is_x86_feature_detected!("sse4.1")
    }

    #[target_feature(enable = "sha,ssse3,sse4.1")]
    pub fn compress(state: &mut [u32; 5], blocks: &[[u8; 64]]) {
        // Message words and the state both keep their first word highest.
        let order = _mm_set_epi8(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
        // SAFETY: the state holds one unaligned vector and its last word.
        let words = unsafe { _mm_loadu_si128(state.as_ptr().cast()) };
        let mut abcd = _mm_shuffle_epi32::<0b00_01_10_11>(words);
        let mut e = _mm_set_epi32(state[4].cast_signed(), 0, 0, 0);

        for block in blocks {
            let (abcd_in, e_in) = (abcd, e);
            let mut w: [__m128i; 4] = std::array::from_fn(|i| {
                // SAFETY: the block holds four unaligned vectors.
                let words = unsafe { _mm_loadu_si128(block.as_ptr().add(16 * i).cast()) };
                _mm_shuffle_epi8(words, order)
            });
            // Four rounds take the state before them, whose first word is the
            // next fifth one, and their words.
            let mut before = abcd;
            abcd = _mm_sha1rnds4_epu32::<0>(abcd, _mm_add_epi32(e, w[0]));
            macro_rules! rounds4 {
                ($kind:literal, $words:expr) => {
                    let words = _mm_sha1nexte_epu32(before, $words);
                    before = abcd;
                    abcd = _mm_sha1rnds4_epu32::<$kind>(abcd, words);
                };
            }
            // Replaces the oldest words with those that follow the latest.
            macro_rules! next_words {
                ($i:literal) => {{
                    let mixed = _mm_sha1msg1_epu32(w[$i], w[($i + 1) % 4]);
                    let mixed = _mm_xor_si128(mixed, w[($i + 2) % 4]);
                    w[$i] = _mm_sha1msg2_epu32(mixed, w[($i + 3) % 4]);
                    w[$i]
                }};
            }
            rounds4!(0, w[1]);
            rounds4!(0, w[2]);
            rounds4!(0, w[3]);
            rounds4!(0, next_words!(0));

            rounds4!(1, next_words!(1));
            rounds4!(1, next_words!(2));
            rounds4!(1, next_words!(3));
            rounds4!(1, next_words!(0));
            rounds4!(1, next_words!(1));

            rounds4!(2, next_words!(2));
            rounds4!(2, next_words!(3));
            rounds4!(2, next_words!(0));
            rounds4!(2, next_words!(1));
            rounds4!(2, next_words!(2));

            rounds4!(3, next_words!(3));
            rounds4!(3, next_words!(0));
            rounds4!(3, next_words!(1));
            rounds4!(3, next_words!(2));
            rounds4!(3, next_words!(3));

            abcd = _mm_add_epi32(abcd, abcd_in);
            e = _mm_sha1nexte_epu32(before, e_in);
        }

        let words = _mm_shuffle_epi32::<0b00_01_10_11>(abcd);
        // SAFETY: as above.
        unsafe { _mm_storeu_si128(state.as_mut_ptr().cast(), words) };
        state[4] = _mm_extract_epi32::<3>(e).cast_unsigned();
    }
}

fn sha1_compress(state: &mut [u32; 5], blocks: &[[u8; 64]]) {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if sha_ni::is_available() {
        // SAFETY: the features this function needs were just detected.
        unsafe { sha_ni::compress(state, blocks) };
        return;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if is_x86_feature_detected!("avx")
        && is_x86_feature_detected!("bmi1")
        && is_x86_feature_detected!("bmi2")
    {
        // SAFETY: the features this function needs were just detected.
        unsafe { sha1_compress_bmi(state, blocks) };
        return;
    }
    for block in blocks {
        sha1_compress_block(state, block);
    }
}

#[inline(always)]
fn sha1_update(state: &mut [u32; 5], buf: &mut [u8; 64], buf_len: &mut usize, data: &[u8]) {
    let offset = if *buf_len != 0 {
        let needed = 64 - *buf_len;
        if data.len() < needed {
            buf[*buf_len..*buf_len + data.len()].copy_from_slice(data);
            *buf_len += data.len();
            return;
        }
        buf[*buf_len..].copy_from_slice(&data[..needed]);
        sha1_compress(state, std::slice::from_ref(buf));
        *buf_len = 0;
        needed
    } else {
        0usize
    };

    let (blocks, rest) = data[offset..].as_chunks::<64>();
    sha1_compress(state, blocks);
    if !rest.is_empty() {
        buf[..rest.len()].copy_from_slice(rest);
        *buf_len = rest.len();
    }
}

#[inline(always)]
fn sha1_finish(
    state: &mut [u32; 5],
    buf: &mut [u8; 64],
    buf_len: usize,
    total_len: usize,
) -> [u8; 20] {
    let mut len = buf_len;
    buf[len] = 0x80;
    len += 1;

    if len > 56 {
        buf[len..].fill(0);
        sha1_compress(state, std::slice::from_ref(buf));
        len = 0;
    }

    buf[len..56].fill(0);
    buf[56..64].copy_from_slice(&((total_len as u64) << 3).to_be_bytes());
    sha1_compress(state, std::slice::from_ref(buf));

    let mut out = [0u8; 20];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..][..4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[inline(always)]
fn sha1_digest(first: &[u8], second: &[u8]) -> [u8; 20] {
    let mut state = SHA1_INIT;
    let mut buf = [0u8; 64];
    let mut buf_len = 0usize;
    sha1_update(&mut state, &mut buf, &mut buf_len, first);
    sha1_update(&mut state, &mut buf, &mut buf_len, second);
    sha1_finish(&mut state, &mut buf, buf_len, first.len() + second.len())
}

#[inline(always)]
fn sha1_digest_suffix(
    mut state: [u32; 5],
    mut buf: [u8; 64],
    mut buf_len: usize,
    prefix_len: usize,
    suffix: &[u8],
) -> [u8; 20] {
    sha1_update(&mut state, &mut buf, &mut buf_len, suffix);
    sha1_finish(&mut state, &mut buf, buf_len, prefix_len + suffix.len())
}

const HEX_TABLE: [[u8; 2]; 256] = {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut table = [[0u8; 2]; 256];
    let mut i = 0usize;
    while i < 256 {
        table[i][0] = HEX[i >> 4];
        table[i][1] = HEX[i & 0x0f];
        i += 1;
    }
    table
};

fn short_hex(digest: &[u8; 20]) -> String {
    let mut buf = [0u8; 16];
    for (dst, &byte) in buf.chunks_exact_mut(2).zip(&digest[..8]) {
        let hex = HEX_TABLE[byte as usize];
        dst[0] = hex[0];
        dst[1] = hex[1];
    }
    // SAFETY: `HEX_TABLE` contains only ASCII hex digits.
    unsafe { String::from_utf8_unchecked(buf.to_vec()) }
}

#[must_use]
pub fn compute_chart_hash(chart_data: &[u8], normalized_bpms: &str) -> String {
    short_hex(&sha1_digest(chart_data, normalized_bpms.as_bytes()))
}

#[must_use]
pub fn compute_chart_hash_pair(chart_data: &[u8], normalized_bpms: &str) -> (String, String) {
    let mut state = SHA1_INIT;
    let mut buf = [0u8; 64];
    let mut buf_len = 0usize;
    sha1_update(&mut state, &mut buf, &mut buf_len, chart_data);

    let hash = sha1_digest_suffix(
        state,
        buf,
        buf_len,
        chart_data.len(),
        normalized_bpms.as_bytes(),
    );
    let neutral = sha1_digest_suffix(state, buf, buf_len, chart_data.len(), b"0.000=0.000");
    (short_hex(&hash), short_hex(&neutral))
}

/// Computes a chart hash while streaming minimized note rows into SHA-1.
///
/// This is equivalent to calling [`crate::stats::minimize_chart_for_hash`],
/// trimming its trailing newline, and then calling [`compute_chart_hash`],
/// without materializing the minimized chart.
#[must_use]
pub fn compute_note_data_hash(note_data: &[u8], lanes: usize, normalized_bpms: &str) -> String {
    compute_note_data_hash_with_scratch(
        note_data,
        lanes,
        normalized_bpms,
        &mut NoteHashScratch::default(),
    )
}

/// Computes a minimized note-data hash while retaining measure storage in `scratch`.
#[must_use]
pub fn compute_note_data_hash_with_scratch(
    note_data: &[u8],
    lanes: usize,
    normalized_bpms: &str,
    scratch: &mut NoteHashScratch,
) -> String {
    #[inline(never)]
    fn hash_lanes<const LANES: usize>(
        note_data: &[u8],
        normalized_bpms: &str,
        rows: &mut Vec<[u8; LANES]>,
        staging: &mut [MaybeUninit<u8>; STREAM_BUFFER_LEN],
    ) -> String {
        let mut stream = Sha1Stream::new(staging);
        let mut pending_newline = false;

        crate::stats::for_each_minimized_measure_in::<LANES, _>(
            note_data,
            rows,
            |_, measure, separator| {
                stream.write_measure(measure, separator, &mut pending_newline);
            },
        );

        short_hex(&stream.finish(normalized_bpms.as_bytes()))
    }

    macro_rules! hash_rows {
        ($variant:ident, $lanes:literal) => {{
            if !matches!(scratch.rows, NoteHashRows::$variant(_)) {
                scratch.rows = NoteHashRows::$variant(Vec::new());
            }
            let NoteHashRows::$variant(rows) = &mut scratch.rows else {
                unreachable!()
            };
            hash_lanes::<$lanes>(note_data, normalized_bpms, rows, &mut scratch.staging)
        }};
    }
    match lanes {
        5 => hash_rows!(Rows5, 5),
        8 => hash_rows!(Rows8, 8),
        10 => hash_rows!(Rows10, 10),
        _ => hash_rows!(Rows4, 4),
    }
}

#[cfg(test)]
mod tests {
    use super::{compute_chart_hash, compute_chart_hash_pair};

    // Independent SHA-1 vectors generated with Python hashlib over bytes
    // (i * 37 + 11) % 256. Cover padding, block, and staging boundaries.
    const SHA1_CASES: &[(usize, [u8; 20])] = &[
        (
            0,
            [
                0xda, 0x39, 0xa3, 0xee, 0x5e, 0x6b, 0x4b, 0x0d, 0x32, 0x55, 0xbf, 0xef, 0x95, 0x60,
                0x18, 0x90, 0xaf, 0xd8, 0x07, 0x09,
            ],
        ),
        (
            1,
            [
                0x06, 0x7d, 0x50, 0x96, 0xf2, 0x19, 0xc6, 0x4b, 0x53, 0xbb, 0x1c, 0x7d, 0x5e, 0x37,
                0x54, 0x28, 0x5b, 0x56, 0x5a, 0x47,
            ],
        ),
        (
            55,
            [
                0xc4, 0x62, 0x20, 0x48, 0xcf, 0xef, 0x59, 0xb7, 0x28, 0x75, 0x83, 0x9e, 0xe7, 0xae,
                0x1c, 0xbc, 0xf5, 0x5e, 0x76, 0x58,
            ],
        ),
        (
            56,
            [
                0xdd, 0xc1, 0x29, 0x42, 0x65, 0x64, 0x68, 0x47, 0x59, 0x70, 0xfa, 0x4f, 0xa4, 0x91,
                0x61, 0xf5, 0x2e, 0xd1, 0x38, 0xe4,
            ],
        ),
        (
            63,
            [
                0x7f, 0x8c, 0x3f, 0xa4, 0x9f, 0x12, 0x97, 0xbd, 0x8b, 0x9f, 0xeb, 0x96, 0x4b, 0x6b,
                0x41, 0x99, 0x87, 0xf9, 0xf0, 0xd1,
            ],
        ),
        (
            64,
            [
                0xa3, 0x34, 0xb4, 0x71, 0x80, 0xc6, 0x1f, 0xd5, 0x22, 0xf9, 0x99, 0x05, 0xec, 0x02,
                0xc3, 0x6f, 0x9e, 0x84, 0x82, 0x11,
            ],
        ),
        (
            65,
            [
                0xdd, 0x27, 0xd9, 0xeb, 0x92, 0x3d, 0x39, 0x68, 0x7e, 0x10, 0x87, 0x2c, 0x3e, 0x81,
                0x33, 0xba, 0x2f, 0x0a, 0x68, 0xa1,
            ],
        ),
        (
            119,
            [
                0xbe, 0xa9, 0x49, 0x47, 0x3b, 0x1e, 0xc3, 0x47, 0x47, 0xce, 0x12, 0x1c, 0x32, 0x93,
                0x62, 0x4b, 0x5d, 0x9d, 0x8f, 0x84,
            ],
        ),
        (
            120,
            [
                0xbf, 0x05, 0x26, 0x6a, 0xcd, 0x3e, 0xc2, 0x15, 0x92, 0xb4, 0xd4, 0x2a, 0xae, 0xa9,
                0x7f, 0xa6, 0xf3, 0xe5, 0x19, 0x26,
            ],
        ),
        (
            127,
            [
                0xb2, 0xb4, 0xbf, 0xd7, 0xb2, 0x11, 0x2a, 0x16, 0x7b, 0x77, 0xa6, 0x00, 0xcc, 0xa2,
                0x27, 0x59, 0x35, 0x23, 0xc4, 0x06,
            ],
        ),
        (
            128,
            [
                0x3b, 0x19, 0x53, 0x09, 0x18, 0x99, 0x49, 0x23, 0x77, 0xf6, 0x86, 0xc2, 0x66, 0xb8,
                0x1d, 0x84, 0xb5, 0xd4, 0x0f, 0x70,
            ],
        ),
        (
            129,
            [
                0x4f, 0xd6, 0x55, 0x8b, 0x2a, 0x93, 0x92, 0x5f, 0xb7, 0x12, 0x94, 0x47, 0xe1, 0xd1,
                0xfa, 0xc8, 0xcf, 0xf5, 0x62, 0x87,
            ],
        ),
        (
            1023,
            [
                0xe1, 0xdf, 0x23, 0xf6, 0x81, 0xf0, 0x2f, 0x79, 0xf4, 0x7a, 0x9a, 0x18, 0x3a, 0xc4,
                0x89, 0xeb, 0x17, 0x68, 0xe3, 0x23,
            ],
        ),
        (
            1024,
            [
                0x3d, 0x43, 0x69, 0x5d, 0x5e, 0x94, 0x5c, 0xea, 0x89, 0x7d, 0x48, 0x9c, 0xff, 0x9f,
                0xf4, 0x5b, 0xb0, 0x19, 0x49, 0x8b,
            ],
        ),
        (
            1025,
            [
                0x4c, 0xd9, 0x29, 0x55, 0x2c, 0xd9, 0x81, 0xca, 0x4a, 0xdb, 0x46, 0xa2, 0xed, 0x98,
                0x4f, 0xd5, 0x2d, 0xb4, 0x5f, 0x63,
            ],
        ),
        (
            8191,
            [
                0x9d, 0xc1, 0xee, 0x7f, 0x06, 0x6f, 0x90, 0xaf, 0xe5, 0xb2, 0xc7, 0x4e, 0x97, 0xe4,
                0xa4, 0x5c, 0x3a, 0x4b, 0x0e, 0x3d,
            ],
        ),
        (
            8192,
            [
                0x70, 0x6e, 0x3f, 0xc6, 0xa9, 0x3a, 0x81, 0x6c, 0x4b, 0xb4, 0x35, 0xf1, 0x66, 0xfa,
                0x60, 0xe9, 0x69, 0xa1, 0x8d, 0x35,
            ],
        ),
        (
            8193,
            [
                0x97, 0xa5, 0x88, 0x1d, 0x35, 0x34, 0x31, 0x54, 0x19, 0x1c, 0x8f, 0x5e, 0x69, 0x2c,
                0x0e, 0xeb, 0x56, 0x5e, 0xc8, 0x78,
            ],
        ),
    ];

    #[test]
    fn sha1_known_answers() {
        for &(len, expected) in SHA1_CASES {
            let data: Vec<u8> = (0..len)
                .map(|i| (i as u8).wrapping_mul(37).wrapping_add(11))
                .collect();
            for split in [
                0,
                1.min(len),
                55.min(len),
                56.min(len),
                63.min(len),
                64.min(len),
                len / 2,
                len,
            ] {
                assert_eq!(
                    super::sha1_digest(&data[..split], &data[split..]),
                    expected,
                    "len={len}, split={split}"
                );
            }
            for size in [
                5,
                64,
                super::STREAM_BUFFER_LEN,
                super::STREAM_BUFFER_LEN + 1,
            ] {
                let mut staging = [super::MaybeUninit::uninit(); super::STREAM_BUFFER_LEN];
                let mut stream = super::Sha1Stream::new(&mut staging);
                for chunk in data.chunks(size) {
                    stream.write(chunk);
                }
                assert_eq!(
                    stream.finish(b""),
                    expected,
                    "stream len={len}, chunk={size}"
                );
            }
            let (hash, neutral) = compute_chart_hash_pair(&data, "0.000=150.000");
            assert_eq!(hash, compute_chart_hash(&data, "0.000=150.000"));
            assert_eq!(neutral, compute_chart_hash(&data, "0.000=0.000"));
        }
    }

    #[test]
    fn streamed_hash_matches() {
        let mut scratch = super::NoteHashScratch::default();
        for lanes in [4, 5, 8, 10, 4] {
            for data in [
                &b""[..],
                &b",\n,\n"[..],
                &b"// comment\r\n1000000000\r\n0000000000\r\n,\n0000000000\n"[..],
                &b"2000000000\n0000000000\n3000000000\nMFLK000000\n,\n"[..],
            ] {
                // Repetition crosses the staging boundary for every lane count.
                for repeats in [1, 1024] {
                    let notes = data.repeat(repeats);
                    let mut minimized = crate::stats::minimize_chart_for_hash(&notes, lanes);
                    if minimized.last() == Some(&b'\n') {
                        minimized.pop();
                    }
                    let expected = compute_chart_hash(&minimized, "0.000=150.000");
                    assert_eq!(
                        super::compute_note_data_hash(&notes, lanes, "0.000=150.000"),
                        expected
                    );
                    assert_eq!(
                        super::compute_note_data_hash_with_scratch(
                            &notes,
                            lanes,
                            "0.000=150.000",
                            &mut scratch
                        ),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn chart_hash_pair_matches_individual_hashes() {
        let chart = b"1000\n0100\n0010\n0001\n";
        let bpms = "0.000=140.000,64.000=175.000";
        let (hash, neutral) = compute_chart_hash_pair(chart, bpms);

        assert_eq!(hash, compute_chart_hash(chart, bpms));
        assert_eq!(neutral, compute_chart_hash(chart, "0.000=0.000"));
    }
}
