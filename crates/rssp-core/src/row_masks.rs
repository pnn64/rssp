//! Four-lane rows as note masks, sixteen rows to a word with the first row lowest.
#[cfg(target_arch = "x86")]
use std::arch::x86 as simd;
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64 as simd;

/// How many rows a word holds.
pub(crate) const MASK_ROWS: usize = 16;
// The first lane of every row.
const LANE: u64 = 0x1111_1111_1111_1111;

const NOTE_BYTE: [u8; 256] = {
    let mut table = [0u8; 256];
    table[b'1' as usize] = 1;
    table[b'2' as usize] = 1;
    table[b'4' as usize] = 1;
    table
};

#[inline(always)]
fn note_mask(row: &[u8; 4]) -> u8 {
    NOTE_BYTE[row[0] as usize]
        | (NOTE_BYTE[row[1] as usize] << 1)
        | (NOTE_BYTE[row[2] as usize] << 2)
        | (NOTE_BYTE[row[3] as usize] << 3)
}

/// Reads a row as an integer whose bytes are zero in blank cells and one in taps.
#[inline(always)]
const fn cells4(row: [u8; 4]) -> u32 {
    u32::from_le_bytes(row) ^ 0x3030_3030
}

/// The mask of a row with nothing but taps and blank cells.
#[inline(always)]
pub(crate) fn tap_mask4(row: [u8; 4]) -> Option<u8> {
    let cells = cells4(row);
    // Every byte moves to its own bit of the highest one, clear of all others.
    (cells & !0x0101_0101 == 0).then_some((cells.wrapping_mul(0x0102_0408) >> 24) as u8)
}

#[inline(always)]
pub(crate) fn tap_mask8(row: [u8; 8]) -> Option<u8> {
    let cells = u64::from_le_bytes(row) ^ 0x3030_3030_3030_3030;
    (cells & !0x0101_0101_0101_0101 == 0)
        .then_some((cells.wrapping_mul(0x0102_0408_1020_4080) >> 56) as u8)
}

/// The note masks of four rows, and whether they hold nothing but taps.
#[cfg(target_feature = "sse2")]
#[inline(always)]
fn block_masks<const TAPS: bool>(rows: &[[u8; 4]; 4]) -> (u16, bool) {
    use simd::{_mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128, _mm_set1_epi8};
    // SAFETY: SSE2 is enabled and the rows are exactly one unaligned vector.
    unsafe {
        let bytes = _mm_loadu_si128(rows.as_ptr().cast());
        let is = |cell: u8| _mm_cmpeq_epi8(bytes, _mm_set1_epi8(cell as i8));
        if TAPS {
            let taps = is(b'1');
            let known = _mm_movemask_epi8(_mm_or_si128(taps, is(b'0')));
            return (_mm_movemask_epi8(taps) as u16, known == 0xffff);
        }
        let notes = _mm_or_si128(_mm_or_si128(is(b'1'), is(b'2')), is(b'4'));
        (_mm_movemask_epi8(notes) as u16, true)
    }
}

#[cfg(not(target_feature = "sse2"))]
#[inline(always)]
fn block_masks<const TAPS: bool>(rows: &[[u8; 4]; 4]) -> (u16, bool) {
    let masks = rows
        .iter()
        .rev()
        .fold(0, |masks, row| masks << 4 | u16::from(note_mask(row)));
    let cells = rows.iter().fold(0, |cells, row| cells | cells4(*row));
    (masks, !TAPS || cells & !0x0101_0101 == 0)
}

#[cfg(target_feature = "sse2")]
#[inline(always)]
fn full_tap_masks(rows: &[[u8; 4]; MASK_ROWS]) -> (u64, bool) {
    use simd::{
        _mm_andnot_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128,
        _mm_set1_epi8, _mm_setzero_si128, _mm_slli_epi16, _mm_xor_si128,
    };
    // SAFETY: SSE2 is enabled and `rows` is `MASK_ROWS * 4 = 64` contiguous bytes.
    unsafe {
        let ptr = rows.as_ptr().cast::<u8>();
        let v0 = _mm_loadu_si128(ptr.cast());
        let v1 = _mm_loadu_si128(ptr.add(16).cast());
        let v2 = _mm_loadu_si128(ptr.add(32).cast());
        let v3 = _mm_loadu_si128(ptr.add(48).cast());
        let b0 = _mm_set1_epi8(b'0' as i8);
        let one = _mm_set1_epi8(1);
        let zero = _mm_setzero_si128();
        let x0 = _mm_xor_si128(v0, b0);
        let x1 = _mm_xor_si128(v1, b0);
        let x2 = _mm_xor_si128(v2, b0);
        let x3 = _mm_xor_si128(v3, b0);
        let any = _mm_or_si128(_mm_or_si128(x0, x1), _mm_or_si128(x2, x3));
        let non_tap = _mm_andnot_si128(one, any);
        if _mm_movemask_epi8(_mm_cmpeq_epi8(non_tap, zero)) != 0xffff {
            return (0, false);
        }
        // Every byte in `x0..=x3` is 0 or 1, so shifting each 16-bit lane left by 7
        // places every byte's bit 0 into its bit 7 without polluting any other bit 7.
        let m0 = _mm_movemask_epi8(_mm_slli_epi16::<7>(x0)) as u16;
        let m1 = _mm_movemask_epi8(_mm_slli_epi16::<7>(x1)) as u16;
        let m2 = _mm_movemask_epi8(_mm_slli_epi16::<7>(x2)) as u16;
        let m3 = _mm_movemask_epi8(_mm_slli_epi16::<7>(x3)) as u16;
        (
            u64::from(m0) | (u64::from(m1) << 16) | (u64::from(m2) << 32) | (u64::from(m3) << 48),
            true,
        )
    }
}

#[inline(always)]
fn row_masks<const TAPS: bool>(rows: &[[u8; 4]]) -> (u64, bool) {
    #[cfg(target_feature = "sse2")]
    if TAPS && let Some(full) = rows.first_chunk::<MASK_ROWS>() {
        return full_tap_masks(full);
    }
    let (blocks, rest) = rows.as_chunks::<4>();
    let (mut masks, mut is_known) = (0, true);
    let mut shift = 0;
    for block in blocks.iter().take(MASK_ROWS / 4) {
        let (block, is_block_known) = block_masks::<TAPS>(block);
        masks |= u64::from(block) << shift;
        is_known &= is_block_known;
        shift += 16;
    }
    if shift < 64 {
        for row in rest {
            masks |= u64::from(note_mask(row)) << shift;
            is_known &= !TAPS || cells4(*row) & !0x0101_0101 == 0;
            shift += 4;
        }
    }
    (masks, is_known)
}

/// The taps, holds and rolls in up to `MASK_ROWS` rows, with none for rows missing.
#[inline(always)]
pub(crate) fn note_masks(rows: &[[u8; 4]]) -> u64 {
    row_masks::<false>(rows).0
}

/// The taps in up to `MASK_ROWS` rows, if they hold nothing else.
#[inline(always)]
pub(crate) fn tap_masks(rows: &[[u8; 4]]) -> Option<u64> {
    let (masks, is_taps) = row_masks::<true>(rows);
    is_taps.then_some(masks)
}

// How many rows have their first bit set, with all other bits clear.
#[inline(always)]
const fn count_rows(rows: u64) -> u32 {
    let pairs = (rows + (rows >> 4)) & 0x0f0f_0f0f_0f0f_0f0f;
    (pairs.wrapping_mul(0x0101_0101_0101_0101) >> 56) as u32
}

/// How many rows have each lane.
#[inline(always)]
pub(crate) fn rows_by_lane(masks: u64) -> [u32; 4] {
    std::array::from_fn(|lane| count_rows(masks >> lane & LANE))
}

/// What the rows of one word add up to.
pub(crate) struct RowTotals {
    pub(crate) by_lane: [u32; 4],
    // Rows with at least one, two and three notes.
    pub(crate) steps: u32,
    pub(crate) jumps: u32,
    pub(crate) hands: u32,
    pub(crate) last_step: Option<usize>,
}

#[inline(always)]
pub(crate) fn row_totals(masks: u64) -> RowTotals {
    let [a, b, c, d] = [0, 1, 2, 3].map(|lane| masks >> lane & LANE);
    let (low, high) = (a | b, c | d);
    let (both_low, both_high) = (a & b, c & d);
    let steps = low | high;
    RowTotals {
        by_lane: [a, b, c, d].map(count_rows),
        steps: count_rows(steps),
        jumps: count_rows(both_low | both_high | low & high),
        hands: count_rows(both_low & high | both_high & low),
        last_step: steps.checked_ilog2().map(|bit| bit as usize / 4),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_match_cells() {
        for byte in 0u8..=u8::MAX {
            for column in 0..4 {
                let mut row = [b'0'; 4];
                row[column] = byte;
                let bit = 1u8 << column;
                let note = if matches!(byte, b'1' | b'2' | b'4') {
                    bit
                } else {
                    0
                };
                let tap = match byte {
                    b'0' => Some(0),
                    b'1' => Some(bit),
                    _ => None,
                };
                assert_eq!(note_mask(&row), note, "byte={byte} column={column}");
                assert_eq!(tap_mask4(row), tap, "byte={byte} column={column}");
                // Once within four rows read together and once after them.
                let rows = [[b'0'; 4], row, [b'0'; 4], [b'0'; 4], row];
                let spread = |mask: u8| u64::from(mask) << 4 | u64::from(mask) << 16;
                assert_eq!(
                    note_masks(&rows),
                    spread(note),
                    "byte={byte} column={column}"
                );
                assert_eq!(
                    tap_masks(&rows),
                    tap.map(spread),
                    "byte={byte} column={column}"
                );
                assert_eq!(tap_masks(&rows[..4]).is_some(), tap.is_some());

                let mut wide = [b'0'; 8];
                wide[column + 4] = byte;
                assert_eq!(tap_mask8(wide), tap.map(|mask| mask << 4), "byte={byte}");
            }
        }
        for mask in 0..=u8::MAX {
            let cell = |lane| b'0' + (mask >> lane & 1);
            assert_eq!(tap_mask8(std::array::from_fn(cell)), Some(mask));
            assert_eq!(tap_mask4(std::array::from_fn(cell)), Some(mask & 15));
        }
    }

    #[test]
    fn totals_match_rows() {
        for len in 0..=MASK_ROWS {
            for start in 0..16 {
                let row = |index: usize| ((start + index * 7) % 16) as u8;
                let rows: Vec<u8> = (0..len).map(row).collect();
                let masks = rows
                    .iter()
                    .rev()
                    .fold(0, |all, &mask| all << 4 | u64::from(mask));
                let count = |test: &dyn Fn(u8) -> bool| {
                    rows.iter().filter(|&&mask| test(mask)).count() as u32
                };
                let totals = row_totals(masks);
                let by_lane = std::array::from_fn(|lane| count(&|mask| mask >> lane & 1 != 0));
                assert_eq!(totals.by_lane, by_lane);
                assert_eq!(rows_by_lane(masks), by_lane);
                assert_eq!(totals.steps, count(&|mask| mask != 0));
                assert_eq!(totals.jumps, count(&|mask| mask.count_ones() >= 2));
                assert_eq!(totals.hands, count(&|mask| mask.count_ones() >= 3));
                assert_eq!(totals.last_step, rows.iter().rposition(|&mask| mask != 0));
            }
        }
    }
}
