// Tech of consecutive heel taps by table.
//
// What a tap counts as depends only on its own heel and column, those of the two
// taps before it, and which cutoffs its gap is under. Three taps in a row name
// one table entry. No row waits for another, so they are counted in blocks.
//
// The table lives in its layout's process-lifetime cache: 512 bytes for singles
// and 4 KiB for doubles, built once, immutable, and read without locks.
use super::{
    DOUBLESTEP_CUTOFF, FOOT_MASKS, FOOTSWITCH_CUTOFF, JACK_CUTOFF, MAX_COLUMNS, NUM_FEET, Row,
    StageLayout, TAP_FEET, TAP_WORD, TechCounts, classify_row_tech, foot_idx, hit_positions,
    layout_cols, row_new, tap_columns,
};

/// Taps that determine the tech of the last.
const WINDOW: usize = 3;
/// Rows that are counted together in the scalar fallback.
const TALLY_ROWS: usize = 32;
/// Rows before the first that a block needs to see.
const LEAD_ROWS: usize = WINDOW - 1;
const BLOCK_ROWS: usize = LEAD_ROWS + TALLY_ROWS;
/// Kinds of tech that a tap can have, one bit each in its outcome.
const KINDS: usize = 7;
// The kinds in an outcome that go by the same cutoff. Crossovers have none.
const CROSSOVERS: u8 = 0b11;
const SWITCHES: u8 = 0b111 << 2;
const DOUBLESTEPS: u8 = 1 << 5;
const JACKS: u8 = 1 << 6;
// Set in the outcome of a row that ends a full window, after all kinds.
const COVERED: u8 = 1 << KINDS;

const fn outcome(tech: &TechCounts) -> u8 {
    (tech.full_crossovers
        | tech.half_crossovers << 1
        | tech.up_footswitches << 2
        | tech.down_footswitches << 3
        | tech.sideswitches << 4
        | tech.doublesteps << 5
        | tech.jacks << 6) as u8
}

// Heel taps are numbered by column, then foot.
const fn code_bits(layout: &StageLayout) -> u32 {
    (2 * layout_cols(layout)).trailing_zeros()
}

/// The outcome of every window of taps under all cutoffs, latest tap in the
/// lowest bits.
pub(super) fn tap_tech(layout: &StageLayout) -> Box<[u8]> {
    let bits = code_bits(layout);
    let taps: Vec<(Row, u32, [i8; NUM_FEET])> = (0..1usize << bits)
        .map(|code| {
            let (column, foot) = (code / 2, foot_idx(TAP_FEET[code % 2]));
            let mut row = row_new();
            row.note_count = 1;
            row.tech_mask = 1 << column;
            let key = (foot as u32) << (3 * column) | u32::from(FOOT_MASKS[foot]) << 24;
            (row, key, hit_positions(key, &row))
        })
        .collect();
    let classify = |window: usize, row_index: usize| {
        let tap = |age: usize| &taps[window >> (age * bits as usize) & (taps.len() - 1)];
        let [
            (row, key, pos),
            (prev, prev_key, prev_pos),
            (_, _, first_pos),
        ] = [tap(0), tap(1), tap(2)];
        let mut tech = TechCounts::default();
        classify_row_tech(
            layout, row, prev, *key, *prev_key, pos, prev_pos, first_pos, row_index, &mut tech,
        );
        outcome(&tech)
    };
    // The first tap only settles what kind of crossover the other two make. As
    // the first two rows of a chart they need none, so most windows are settled.
    let pairs: Vec<u8> = (0..1usize << (2 * bits))
        .map(|pair| classify(pair, 1))
        .collect();
    let table_len = 1usize << (WINDOW * bits as usize);
    // Three trailing zero bytes allow 32-bit AVX2 gathers at the final entry.
    let mut table = Vec::with_capacity(table_len + 3);
    table.extend((0..table_len).map(|window| match pairs[window & (pairs.len() - 1)] {
        pair if pair & CROSSOVERS == 0 => pair,
        _ => classify(window, WINDOW - 1),
    }));
    table.extend_from_slice(&[0; 3]);
    table.into_boxed_slice()
}

#[cfg(target_arch = "x86")]
use std::arch::x86 as avx_simd;
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64 as avx_simd;

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn load_chunk_avx2(
    rows_ptr: *const Row,
    keys_ptr: *const u32,
    perm: avx_simd::__m256i,
) -> (avx_simd::__m256i, avx_simd::__m256i, avx_simd::__m256) {
    // SAFETY: caller ensures `rows_ptr..+8` and `keys_ptr..+8` are in bounds
    // and `Row` is 16 bytes `#[repr(C)]`.
    let (r0, r1, r2, r3, keys_v) = unsafe {
        (
            avx_simd::_mm256_loadu_ps(rows_ptr.cast()),
            avx_simd::_mm256_loadu_ps(rows_ptr.add(2).cast()),
            avx_simd::_mm256_loadu_ps(rows_ptr.add(4).cast()),
            avx_simd::_mm256_loadu_ps(rows_ptr.add(6).cast()),
            avx_simd::_mm256_loadu_si256(keys_ptr.cast()),
        )
    };
    let p01 = avx_simd::_mm256_shuffle_ps::<0b10_00_10_00>(r0, r1);
    let p23 = avx_simd::_mm256_shuffle_ps::<0b10_00_10_00>(r2, r3);
    let sec_p = avx_simd::_mm256_shuffle_ps::<0b10_00_10_00>(p01, p23);
    let met_p = avx_simd::_mm256_shuffle_ps::<0b11_01_11_01>(p01, p23);
    let seconds = avx_simd::_mm256_permutevar8x32_ps(sec_p, perm);
    let metas =
        avx_simd::_mm256_permutevar8x32_epi32(avx_simd::_mm256_castps_si256(met_p), perm);

    let ones = avx_simd::_mm256_set1_epi32(1);
    let sevens = avx_simd::_mm256_set1_epi32(7);
    let tech_mask = avx_simd::_mm256_srli_epi32::<24>(metas);
    let exp = avx_simd::_mm256_srli_epi32::<23>(avx_simd::_mm256_castps_si256(
        avx_simd::_mm256_cvtepi32_ps(tech_mask),
    ));
    let col = avx_simd::_mm256_and_si256(avx_simd::_mm256_add_epi32(exp, ones), sevens);
    let shift = avx_simd::_mm256_add_epi32(col, avx_simd::_mm256_slli_epi32::<1>(col));
    let foot = avx_simd::_mm256_and_si256(avx_simd::_mm256_srlv_epi32(keys_v, shift), sevens);
    let note_count = avx_simd::_mm256_and_si256(metas, avx_simd::_mm256_set1_epi32(0xff));
    let is_one = avx_simd::_mm256_cmpeq_epi32(note_count, ones);
    let heels = avx_simd::_mm256_and_si256(foot, is_one);
    let codes = avx_simd::_mm256_add_epi32(
        avx_simd::_mm256_slli_epi32::<1>(col),
        avx_simd::_mm256_srli_epi32::<1>(foot),
    );
    (codes, heels, seconds)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn step_chunk_avx2<const BITS: i32, const TABLE_LEN: usize>(
    table_ptr: *const i32,
    c0: avx_simd::__m256i,
    h0: avx_simd::__m256i,
    s0: avx_simd::__m256,
    c_next: avx_simd::__m256i,
    h_next: avx_simd::__m256i,
    s_next: avx_simd::__m256,
) -> (avx_simd::__m256i, u32) {
    let mask = (TABLE_LEN - 1) as i32;
    let cross_c = avx_simd::_mm256_permute2x128_si256::<0x21>(c0, c_next);
    let c1 = avx_simd::_mm256_alignr_epi8::<4>(cross_c, c0);
    let c2 = avx_simd::_mm256_alignr_epi8::<8>(cross_c, c0);

    let cross_h = avx_simd::_mm256_permute2x128_si256::<0x21>(h0, h_next);
    let h1 = avx_simd::_mm256_alignr_epi8::<4>(cross_h, h0);
    let h2 = avx_simd::_mm256_alignr_epi8::<8>(cross_h, h0);

    let s0_i = avx_simd::_mm256_castps_si256(s0);
    let cross_s = avx_simd::_mm256_permute2x128_si256::<0x21>(
        s0_i,
        avx_simd::_mm256_castps_si256(s_next),
    );
    let s1 = avx_simd::_mm256_castsi256_ps(avx_simd::_mm256_alignr_epi8::<4>(cross_s, s0_i));
    let s2 = avx_simd::_mm256_castsi256_ps(avx_simd::_mm256_alignr_epi8::<8>(cross_s, s0_i));

    let win01 = avx_simd::_mm256_or_si256(avx_simd::_mm256_slli_epi32::<BITS>(c0), c1);
    let win = avx_simd::_mm256_or_si256(avx_simd::_mm256_slli_epi32::<BITS>(win01), c2);
    let win_masked = avx_simd::_mm256_and_si256(win, avx_simd::_mm256_set1_epi32(mask));
    // SAFETY: caller guarantees `table_ptr` points to `TABLE_LEN + 3` readable bytes
    // and `win_masked` lanes are in `0..TABLE_LEN`.
    let gathered = unsafe { avx_simd::_mm256_i32gather_epi32::<1>(table_ptr, win_masked) };

    let elapsed = avx_simd::_mm256_sub_ps(s2, s1);
    let m_sw = avx_simd::_mm256_castps_si256(avx_simd::_mm256_cmp_ps::<{ avx_simd::_CMP_LT_OQ }>(
        elapsed,
        avx_simd::_mm256_set1_ps(FOOTSWITCH_CUTOFF),
    ));
    let m_ds = avx_simd::_mm256_castps_si256(avx_simd::_mm256_cmp_ps::<{ avx_simd::_CMP_LT_OQ }>(
        elapsed,
        avx_simd::_mm256_set1_ps(DOUBLESTEP_CUTOFF),
    ));
    let m_jk = avx_simd::_mm256_castps_si256(avx_simd::_mm256_cmp_ps::<{ avx_simd::_CMP_LT_OQ }>(
        elapsed,
        avx_simd::_mm256_set1_ps(JACK_CUTOFF),
    ));
    let kinds = avx_simd::_mm256_or_si256(
        avx_simd::_mm256_or_si256(
            avx_simd::_mm256_set1_epi32(i32::from(CROSSOVERS)),
            avx_simd::_mm256_and_si256(m_sw, avx_simd::_mm256_set1_epi32(i32::from(SWITCHES))),
        ),
        avx_simd::_mm256_or_si256(
            avx_simd::_mm256_and_si256(m_ds, avx_simd::_mm256_set1_epi32(i32::from(DOUBLESTEPS))),
            avx_simd::_mm256_and_si256(m_jk, avx_simd::_mm256_set1_epi32(i32::from(JACKS))),
        ),
    );
    let cov_sign = avx_simd::_mm256_slli_epi32::<31>(avx_simd::_mm256_and_si256(
        avx_simd::_mm256_and_si256(h0, h1),
        h2,
    ));
    let cov_mask_bits =
        avx_simd::_mm256_movemask_ps(avx_simd::_mm256_castsi256_ps(cov_sign)).cast_unsigned();
    let cov_mask = avx_simd::_mm256_srai_epi32::<31>(cov_sign);
    let counted = avx_simd::_mm256_and_si256(kinds, cov_mask);
    // Low 7 bits of each lane hold the tech outcome; upper 25 bits are zeroed by `counted`.
    (avx_simd::_mm256_and_si256(gathered, counted), cov_mask_bits)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,popcnt")]
#[inline]
fn flush_acc_avx2(totals: &mut [u32; KINDS], acc: avx_simd::__m256i) {
    if avx_simd::_mm256_testz_si256(acc, acc) == 0 {
        let mut shifted = acc;
        for kind in (0..KINDS).rev() {
            shifted = avx_simd::_mm256_add_epi8(shifted, shifted);
            totals[kind] += avx_simd::_mm256_movemask_epi8(shifted)
                .cast_unsigned()
                .count_ones();
        }
    }
}

/// Tallies the tech of taps that end a full window.
pub(super) struct TapTally<'a> {
    table: &'a [u8],
    code_bits: u32,
    totals: [u32; KINDS],
}

impl<'a> TapTally<'a> {
    pub(super) const fn new(layout: &StageLayout, table: &'a [u8]) -> Self {
        Self {
            table,
            code_bits: code_bits(layout),
            totals: [0; KINDS],
        }
    }

    /// Counts all rows from `LEAD_ROWS` on, calling `on_other` for each row not
    /// covered by the table.
    pub(super) fn count_all(
        &mut self,
        rows: &[Row],
        keys: &[u32],
        mut on_other: impl FnMut(usize),
    ) {
        if rows.len() <= LEAD_ROWS {
            return;
        }
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("popcnt") {
            if self.code_bits == 3 && self.table.len() >= 512 + 3 {
                // SAFETY: AVX2+POPCNT were just detected and `self.table.len() >= 515`
                // covers any 4-byte gather at indices `0..512`.
                unsafe { self.count_all_avx2::<3, 512>(rows, keys, &mut on_other) };
                return;
            }
            if self.code_bits == 4 && self.table.len() >= 4096 + 3 {
                // SAFETY: AVX2+POPCNT were just detected and `self.table.len() >= 4099`
                // covers any 4-byte gather at indices `0..4096`.
                unsafe { self.count_all_avx2::<4, 4096>(rows, keys, &mut on_other) };
                return;
            }
        }
        self.count_all_scalar(rows, keys, &mut on_other);
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    #[target_feature(enable = "avx2,popcnt")]
    unsafe fn count_all_avx2<const BITS: i32, const TABLE_LEN: usize>(
        &mut self,
        rows: &[Row],
        keys: &[u32],
        on_other: &mut impl FnMut(usize),
    ) {
        #[cfg(target_arch = "x86")]
        use std::arch::x86 as simd;
        #[cfg(target_arch = "x86_64")]
        use std::arch::x86_64 as simd;

        const _: () = assert!(size_of::<Row>() == 16);
        const _: () = assert!(std::mem::offset_of!(Row, second) == 0);
        const _: () = assert!(std::mem::offset_of!(Row, note_count) == 8);
        const _: () = assert!(std::mem::offset_of!(Row, tech_mask) == 11);
        const { assert!(TABLE_LEN.is_power_of_two()) };

        let n = rows.len().min(keys.len());
        let rows_ptr = rows.as_ptr();
        let keys_ptr = keys.as_ptr();
        // `vpgatherdd` with scale 1 performs unaligned byte-offset 32-bit loads.
        #[allow(clippy::cast_ptr_alignment)]
        let table_ptr = self.table.as_ptr().cast::<i32>();
        let perm = simd::_mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);

        let mut base = 0usize;
        let mut uncovered = [std::mem::MaybeUninit::<u32>::uninit(); 256];
        let mut unc_len = 0usize;

        // Two-level loop keeps the hot 8-row AVX2 streaming loop completely free of
        // function calls (avoiding Windows x64 YMM upper-half spills on every chunk).
        while base + 16 <= n {
            // SAFETY: `base + 16 <= n <= rows.len(), keys.len()`.
            let (mut c0, mut h0, mut s0) =
                unsafe { load_chunk_avx2(rows_ptr.add(base), keys_ptr.add(base), perm) };
            let mut acc = simd::_mm256_setzero_si256();
            let mut chunks = 0u32;

            while base + 16 <= n {
                // SAFETY: `base + 16 <= n` guarantees `base + 8..base + 16` is in bounds.
                let (c1, h1, s1) = unsafe {
                    load_chunk_avx2(rows_ptr.add(base + 8), keys_ptr.add(base + 8), perm)
                };
                // SAFETY: caller guarantees `table_ptr` has `TABLE_LEN + 3` readable bytes.
                let (tech_bits, cov_mask) = unsafe {
                    step_chunk_avx2::<BITS, TABLE_LEN>(table_ptr, c0, h0, s0, c1, h1, s1)
                };
                let mut others = (!cov_mask) & 0xff;
                if others != 0 {
                    while others != 0 {
                        debug_assert!(unc_len < uncovered.len());
                        // SAFETY: loop breaks when `unc_len >= 248` and each 8-row chunk
                        // appends at most 8 indices (`247 + 8 = 255 < 256`).
                        unsafe {
                            uncovered
                                .get_unchecked_mut(unc_len)
                                .write((base + LEAD_ROWS + others.trailing_zeros() as usize) as u32);
                        }
                        unc_len += 1;
                        others &= others - 1;
                    }
                }
                acc = simd::_mm256_or_si256(simd::_mm256_slli_epi32::<8>(acc), tech_bits);
                chunks += 1;
                if chunks == 4 {
                    flush_acc_avx2(&mut self.totals, acc);
                    acc = simd::_mm256_setzero_si256();
                    chunks = 0;
                }
                (c0, h0, s0) = (c1, h1, s1);
                base += 8;
                if unc_len >= 248 {
                    break;
                }
            }

            if chunks != 0 {
                flush_acc_avx2(&mut self.totals, acc);
            }
            if unc_len != 0 {
                for slot in &uncovered[..unc_len] {
                    // SAFETY: the inner loop initialized `uncovered[..unc_len]`.
                    on_other(unsafe { slot.assume_init() } as usize);
                }
                unc_len = 0;
            }
        }

        self.count_tail_scalar(rows, keys, base + LEAD_ROWS, on_other);
    }

    fn count_all_scalar(
        &mut self,
        rows: &[Row],
        keys: &[u32],
        on_other: &mut impl FnMut(usize),
    ) {
        let mut start = LEAD_ROWS;
        while start + TALLY_ROWS <= rows.len() {
            let block_rows = <&[Row; BLOCK_ROWS]>::try_from(
                &rows[start - LEAD_ROWS..start + TALLY_ROWS],
            )
            .expect("full block slice matches BLOCK_ROWS");
            let block_keys = <&[u32; BLOCK_ROWS]>::try_from(
                &keys[start - LEAD_ROWS..start + TALLY_ROWS],
            )
            .expect("full block slice matches BLOCK_ROWS");
            let mut others = self.count_block_in(block_rows, block_keys);
            while others != 0 {
                on_other(start + others.trailing_zeros() as usize);
                others &= others - 1;
            }
            start += TALLY_ROWS;
        }
        self.count_tail_scalar(rows, keys, start, on_other);
    }

    fn count_tail_scalar(
        &mut self,
        rows: &[Row],
        keys: &[u32],
        start: usize,
        on_other: &mut impl FnMut(usize),
    ) {
        if start >= rows.len() {
            return;
        }
        let decode = |row: &Row, key: u32| -> (u32, u32) {
            let exponent = f32::from(row.tech_mask).to_bits() >> (f32::MANTISSA_DIGITS - 1);
            let column = (exponent + 1) % MAX_COLUMNS as u32;
            let foot = key >> (3 * column) & 0b111;
            let heel = foot & u32::from(row.note_count == 1);
            let code = 2 * column + foot / 2;
            (code, heel)
        };
        let (mut c0, mut h0) = decode(&rows[start - 2], keys[start - 2]);
        let (mut c1, mut h1) = decode(&rows[start - 1], keys[start - 1]);
        let mask = (1usize << (WINDOW * self.code_bits as usize)) - 1;
        let table = self.table;
        for i in start..rows.len() {
            let (c2, h2) = decode(&rows[i], keys[i]);
            if (h0 & h1 & h2 & 1) == 0 {
                on_other(i);
            } else {
                let window = (((c0 << self.code_bits) | c1) << self.code_bits) | c2;
                let entry = table[window as usize & mask];
                if entry != 0 {
                    let elapsed = rows[i].second - rows[i - 1].second;
                    let allowed = CROSSOVERS
                        | if elapsed < FOOTSWITCH_CUTOFF {
                            SWITCHES
                        } else {
                            0
                        }
                        | if elapsed < DOUBLESTEP_CUTOFF {
                            DOUBLESTEPS
                        } else {
                            0
                        }
                        | if elapsed < JACK_CUTOFF { JACKS } else { 0 };
                    let bits = entry & allowed;
                    if bits != 0 {
                        for (kind, total) in self.totals.iter_mut().enumerate() {
                            *total += u32::from((bits >> kind) & 1);
                        }
                    }
                }
            }
            (c0, h0) = (c1, h1);
            (c1, h1) = (c2, h2);
        }
    }

    // Scalar/baseline fallback for targets without AVX2.
    #[inline(always)]
    fn count_block_in(&mut self, rows: &[Row; BLOCK_ROWS], keys: &[u32; BLOCK_ROWS]) -> u32 {
        let mut codes = [0; BLOCK_ROWS];
        let mut heels = [0; BLOCK_ROWS];
        for (index, (row, &key)) in rows.iter().zip(keys).enumerate() {
            // The mask of one column is a power of two, so its exponent as a float names
            // the column. Exponents are stored plus 127, one below a multiple of eight.
            let exponent = f32::from(row.tech_mask).to_bits() >> (f32::MANTISSA_DIGITS - 1);
            let column = (exponent + 1) % MAX_COLUMNS as u32;
            let foot = key >> (3 * column) & 0b111;
            // Heels have odd numbers: one on the left and three on the right.
            heels[index] = foot & u32::from(row.note_count == 1);
            codes[index] = 2 * column + foot / 2;
        }

        let mask = (1usize << (WINDOW * self.code_bits as usize)) - 1;
        let table = self.table;
        let mut outcomes = [0u8; TALLY_ROWS];
        for (index, outcome) in outcomes.iter_mut().enumerate() {
            let [first, prev, last] = [index, index + 1, index + 2];
            let window = ((codes[first] << self.code_bits) | codes[prev]) << self.code_bits
                | codes[last];
            let elapsed = rows[last].second - rows[prev].second;
            let under = |cutoff: f32, kinds: u8| if elapsed < cutoff { kinds.into() } else { 0 };
            let kinds = u32::from(CROSSOVERS | COVERED)
                | under(FOOTSWITCH_CUTOFF, SWITCHES)
                | under(DOUBLESTEP_CUTOFF, DOUBLESTEPS)
                | under(JACK_CUTOFF, JACKS);
            let covered = heels[first] & heels[prev] & heels[last] & 1;
            let counted = kinds & covered.wrapping_neg();
            let entry = table[window as usize & mask] | COVERED;
            *outcome = entry & counted as u8;
        }
        // Eight rows to a word, whose bytes add up side by side and then together.
        let (outcomes, _) = outcomes.as_chunks::<MAX_COLUMNS>();
        let of_kind = |outcomes: &[u8; MAX_COLUMNS], kind: usize| {
            u64::from_le_bytes(*outcomes) >> kind & TAP_WORD
        };
        let mut any_tech = 0u64;
        for chunk in outcomes {
            any_tech |= u64::from_le_bytes(*chunk) & 0x7f7f_7f7f_7f7f_7f7f;
        }
        if any_tech != 0 {
            for (kind, total) in self.totals.iter_mut().enumerate() {
                let rows = outcomes.iter().map(|outcomes| of_kind(outcomes, kind));
                *total += (rows.sum::<u64>().wrapping_mul(TAP_WORD) >> 56) as u32;
            }
        }
        !outcomes.iter().rev().fold(0, |covered, outcomes| {
            covered << MAX_COLUMNS | u32::from(tap_columns(of_kind(outcomes, KINDS)))
        })
    }

    pub(super) const fn total(&self) -> TechCounts {
        let [full, half, up, down, side, double, jacks] = self.totals;
        TechCounts {
            crossovers: full + half,
            half_crossovers: half,
            full_crossovers: full,
            footswitches: up + down,
            up_footswitches: up,
            down_footswitches: down,
            sideswitches: side,
            jacks,
            brackets: 0,
            doublesteps: double,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        LayoutCache, calculate_tech_counts, collect_annotations_in, dance_double_cache,
        dance_single_cache,
    };
    use super::*;

    // Taps of either heel on any column, with a jump every so often.
    fn assert_counts_match_annotations(cache: &LayoutCache) {
        let columns = layout_cols(&cache.layout);
        let (mut rows, mut keys) = (Vec::new(), Vec::new());
        let (mut second, mut seed) = (0.0, 1u32);
        for index in 0..20_000 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let mixed = (seed >> 16) as usize;
            let (column, foot) = (mixed % columns, mixed / columns % 2);
            let mut row = row_new();
            let mut key = (foot_idx(TAP_FEET[foot]) as u32) << (3 * column);
            row.tech_mask = 1 << column;
            if index % 23 == 0 {
                let other = (column + 1) % columns;
                key |= (foot_idx(TAP_FEET[1 - foot]) as u32) << (3 * other);
                row.tech_mask |= 1 << other;
            }
            row.note_count = row.tech_mask.count_ones() as u8;
            second += [0.125, 0.1875, 0.25, 0.375][mixed / 16 % 4];
            row.second = second;
            rows.push(row);
            keys.push(key);
        }
        let counts = calculate_tech_counts(&rows, &keys, &cache.layout, &cache.tap_tech);
        let annotated = collect_annotations_in(&rows, &keys, &cache.layout, &mut Vec::new());
        assert_eq!(counts, annotated);
        let kinds = [
            counts.half_crossovers,
            counts.full_crossovers,
            counts.up_footswitches,
            counts.down_footswitches,
            counts.sideswitches,
            counts.jacks,
            counts.doublesteps,
        ];
        assert!(kinds.iter().all(|&count| count > 100), "{counts:?}");
    }

    #[test]
    fn tabulated_tech_matches_annotations() {
        assert_counts_match_annotations(dance_single_cache());
        assert_counts_match_annotations(dance_double_cache());
    }
}
