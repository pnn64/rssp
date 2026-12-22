// Tech of consecutive heel taps by table.
//
// What a tap counts as depends only on its own heel and column, those of the two
// taps before it, and which cutoffs its gap is under. Three taps in a row name
// one table entry, so counting them is a lookup and a tally per row.
//
// The table lives in its layout's process-lifetime cache: 512 bytes for singles
// and 4 KiB for doubles, built once, immutable, and read without locks.
use super::{
    DOUBLESTEP_CUTOFF, FOOT_MASKS, FOOTSWITCH_CUTOFF, JACK_CUTOFF, NUM_FEET, Row, StageLayout,
    TAP_FEET, TechCounts, classify_row_tech, foot_idx, hit_positions, layout_cols, row_new,
};

/// Taps that determine the tech of the last.
const WINDOW: u32 = 3;
/// Kinds of tech that a tap can have, one bit each in its outcome.
const KINDS: usize = 7;
/// The kinds of crossover in an outcome.
const CROSSOVERS: u8 = 0b11;
// Kinds that still count by the number of cutoffs the gap is under. They are
// ordered as in `outcome`, and shorter cutoffs come last.
const COUNTED: [u8; 4] = [0b11, 0b1_1111, 0b11_1111, 0b111_1111];

const fn outcome(tech: &TechCounts) -> u8 {
    (tech.full_crossovers
        | tech.half_crossovers << 1
        | tech.up_footswitches << 2
        | tech.down_footswitches << 3
        | tech.sideswitches << 4
        | tech.doublesteps << 5
        | tech.jacks << 6) as u8
}

// The tallies of all kinds share one word. A field has room for this many rows.
const TALLY_BITS: usize = 9;
const TALLY_ROWS: u32 = (1 << TALLY_BITS) - 1;
const TALLY_ONES: u64 = {
    let (mut ones, mut kind) = (0, 0);
    while kind < KINDS {
        ones |= 1 << (kind * TALLY_BITS);
        kind += 1;
    }
    ones
};

/// Moves the bit of each kind to its tally: the outcome is copied to every byte,
/// so that copy `kind` has bit `kind` where that tally starts.
const fn spread(outcome: u8) -> u64 {
    (outcome as u64).wrapping_mul(0x0001_0101_0101_0101) & TALLY_ONES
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
        let tap = |age: u32| &taps[window >> (age * bits) & (taps.len() - 1)];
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
    (0..1usize << (WINDOW * bits))
        .map(|window| match pairs[window & (pairs.len() - 1)] {
            pair if pair & CROSSOVERS == 0 => pair,
            _ => classify(window, WINDOW as usize - 1),
        })
        .collect()
}

/// Tallies the tech of taps that end a full window.
pub(super) struct TapTally<'a> {
    table: &'a [u8],
    code_bits: u32,
    window: usize,
    // Heel taps since the last other row.
    taps: u32,
    // Rows and their packed tallies since these were last added to the totals.
    rows: u32,
    tallies: u64,
    totals: [u32; KINDS],
}

impl<'a> TapTally<'a> {
    pub(super) fn new(layout: &StageLayout, table: &'a [u8]) -> Self {
        Self {
            table,
            code_bits: code_bits(layout),
            window: 0,
            taps: 0,
            rows: 0,
            tallies: 0,
            totals: [0; KINDS],
        }
    }

    /// Counts a row that comes `elapsed` after the one before it. Returns whether
    /// the table covers it.
    #[inline(always)]
    pub(super) fn count(&mut self, row: &Row, key: u32, elapsed: f32) -> bool {
        let column = row.tech_mask.trailing_zeros();
        let foot = key >> (3 * column % u32::BITS) & 0b111;
        // Heels have odd numbers: one on the left and three on the right.
        let is_heel_tap = row.note_count == 1 && foot % 2 == 1;
        let code = 2 * column + foot / 2;
        self.window = (self.window << self.code_bits | code as usize) & (self.table.len() - 1);
        self.taps = (self.taps + 1) * u32::from(is_heel_tap);
        if self.taps < WINDOW {
            return false;
        }
        let cutoffs = [FOOTSWITCH_CUTOFF, DOUBLESTEP_CUTOFF, JACK_CUTOFF];
        let under = cutoffs.map(|cutoff| usize::from(elapsed < cutoff));
        let counted = COUNTED[(under[0] + under[1] + under[2]) % COUNTED.len()];
        self.tallies += spread(self.table[self.window] & counted);
        self.rows += 1;
        if self.rows == TALLY_ROWS {
            self.unpack();
        }
        true
    }

    fn unpack(&mut self) {
        for (kind, total) in self.totals.iter_mut().enumerate() {
            *total += (self.tallies >> (kind * TALLY_BITS)) as u32 & TALLY_ROWS;
        }
        (self.rows, self.tallies) = (0, 0);
    }

    pub(super) fn total(mut self) -> TechCounts {
        self.unpack();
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
