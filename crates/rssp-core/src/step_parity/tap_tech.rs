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
/// Rows that are counted together.
pub(super) const TALLY_ROWS: usize = 32;
/// Rows before the first that a block needs to see.
pub(super) const LEAD_ROWS: usize = WINDOW - 1;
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
    (0..1usize << (WINDOW * bits as usize))
        .map(|window| match pairs[window & (pairs.len() - 1)] {
            pair if pair & CROSSOVERS == 0 => pair,
            _ => classify(window, WINDOW - 1),
        })
        .collect()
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

    /// Counts the block of rows from `start` on, which has `LEAD_ROWS` before it.
    /// Returns a bit for each row that the table does not cover.
    pub(super) fn count(&mut self, rows: &[Row], keys: &[u32], start: usize) -> u32 {
        let (rows, keys) = (&rows[start - LEAD_ROWS..], &keys[start - LEAD_ROWS..]);
        if let (Some(rows), Some(keys)) = (rows.first_chunk(), keys.first_chunk()) {
            return self.count_block(rows, keys);
        }
        let mut block = ([row_new(); BLOCK_ROWS], [0; BLOCK_ROWS]);
        block.0[..rows.len()].copy_from_slice(rows);
        block.1[..keys.len()].copy_from_slice(keys);
        self.count_block(&block.0, &block.1) & ((1 << (rows.len() - LEAD_ROWS)) - 1)
    }

    fn count_block(&mut self, rows: &[Row; BLOCK_ROWS], keys: &[u32; BLOCK_ROWS]) -> u32 {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 was just detected.
            return unsafe { self.count_block_wide(rows, keys) };
        }
        self.count_block_in(rows, keys)
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    #[target_feature(enable = "avx2")]
    fn count_block_wide(&mut self, rows: &[Row; BLOCK_ROWS], keys: &[u32; BLOCK_ROWS]) -> u32 {
        self.count_block_in(rows, keys)
    }

    // Each loop is one that compilers turn into vectors, but for the lookups.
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

        let mut windows = [0; TALLY_ROWS];
        let mut counted = [0; TALLY_ROWS];
        for index in 0..TALLY_ROWS {
            let [first, prev, last] = [index, index + 1, index + 2];
            let codes = [codes[first], codes[prev], codes[last]];
            windows[index] = (codes[0] << self.code_bits | codes[1]) << self.code_bits | codes[2];
            let elapsed = rows[last].second - rows[prev].second;
            let under = |cutoff: f32, kinds: u8| if elapsed < cutoff { kinds.into() } else { 0 };
            let kinds = u32::from(CROSSOVERS | COVERED)
                | under(FOOTSWITCH_CUTOFF, SWITCHES)
                | under(DOUBLESTEP_CUTOFF, DOUBLESTEPS)
                | under(JACK_CUTOFF, JACKS);
            let covered = heels[first] & heels[prev] & heels[last] & 1;
            counted[index] = kinds & covered.wrapping_neg();
        }

        let mut outcomes = [0; TALLY_ROWS];
        for ((outcome, window), counted) in outcomes.iter_mut().zip(windows).zip(counted) {
            let kinds = self.table[window as usize & (self.table.len() - 1)] | COVERED;
            *outcome = kinds & counted as u8;
        }
        // Eight rows to a word, whose bytes add up side by side and then together.
        let (outcomes, _) = outcomes.as_chunks::<MAX_COLUMNS>();
        let of_kind = |outcomes: &[u8; MAX_COLUMNS], kind: usize| {
            u64::from_le_bytes(*outcomes) >> kind & TAP_WORD
        };
        for (kind, total) in self.totals.iter_mut().enumerate() {
            let rows = outcomes.iter().map(|outcomes| of_kind(outcomes, kind));
            *total += (rows.sum::<u64>().wrapping_mul(TAP_WORD) >> 56) as u32;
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
