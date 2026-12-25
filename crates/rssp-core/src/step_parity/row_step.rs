// One dynamic-programming step for rows outside a precomputed tap run.
//
// Everything a foot placement determines on its own is tabulated once per
// layout, everything a row adds to it once per row, and everything an initial
// state determines once per state. Which of an edge's costs apply is close to
// random, so each edge adds table entries and masked weights without branching.
// Costs are added in ITGmania's order, and a cost that does not apply adds zero,
// so rounding and path ties stay identical.
use super::{
    BRACKETJACK_WEIGHT, BRACKETTAP_WEIGHT, DOUBLESTEP_WEIGHT, FOOT_MASKS, Foot, FootPlacement,
    HOLDSWITCH_WEIGHT, INVALID_COLUMN, LEFT_FOOT_MASK, LayerLink, MAX_COLUMNS, MINE_WEIGHT,
    MISSED_FOOTSWITCH_WEIGHT, NUM_FEET, OTHER_FOOT_IDXS, PERM_TOTALS, RIGHT_FOOT_MASK, Row,
    RowCostCtx, RowMapProbe, SIDESWITCH_WEIGHT, SINGLE_STATE_COUNT, SLOW_BRACKET_THRESHOLD,
    SLOW_BRACKET_WEIGHT, SPIN_WEIGHT, START_BASE4, STATE_BASE4, StageLayout, StepParityGenerator,
    TAP_FEET, calc_twisted_foot_cost, facing_and_spin8, feet_from_key8, foot_idx, layout_cols,
    layout_hold_switch_cost, occupied_mask_from_key8, parity_add_node, parity_set_pred,
    parity_state_key, permute_row, row_map_insert_at, row_map_probe, spin_class_feet,
    state_from_key, tap_footswitch_cost, tap_jack_cost,
};
#[cfg(not(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    target_feature = "sse2"
)))]
use super::layout_movement_cost;
use std::mem::MaybeUninit;

// Four feet over at least four columns allow at most 4! placements.
const MAX_PLACEMENTS: usize = 24;
pub(super) const MAX_PLACED: usize = NUM_FEET - 1;
// Column fields of a packed state key, and the lowest bit of each.
const COLUMN_BITS: u32 = 0x00ff_ffff;
const FIELD_ONES: u32 = 0o1111_1111;

// Spots hold one bit per foot and column: a byte per foot, in foot order. Asking
// whether feet stand on given columns then takes one mask.

pub(super) const fn spot(foot: usize, column: usize) -> u32 {
    1 << (8 * (foot - 1) + column)
}

/// The same columns under every foot of the mask.
pub(super) const fn spots(feet: u8, columns: u8) -> u32 {
    let feet = feet as u32;
    let bytes = feet & 1 | (feet & 2) << 7 | (feet & 4) << 14 | (feet & 8) << 21;
    bytes * columns as u32
}

/// The feet with any spot set.
#[inline(always)]
const fn spot_feet(spots: u32) -> u8 {
    let any = (((spots & 0x7f7f_7f7f) + 0x7f7f_7f7f) | spots) & 0x8080_8080;
    ((any >> 7).wrapping_mul(0x0102_0408) >> 24) as u8 & 0x0f
}

/// The row-independent facts of one foot placement.
#[derive(Clone, Copy)]
pub(super) struct Placement {
    // Placed feet in their key columns, and the key bits of those columns.
    pub(super) key: u32,
    pub(super) fields: u32,
    pub(super) spots: u32,
    // Column of each foot, as in `State::where_the_feet_are`.
    pub(super) hit: [i8; NUM_FEET],
    // Placed feet in order. Placements of one mask place equally many.
    pub(super) placed: [u8; MAX_PLACED],
    pub(super) feet: u8,
    pub(super) left_cols: u8,
    pub(super) right_cols: u8,
    pub(super) twisted: f32,
}

pub(super) struct PlacementTable {
    values: Box<[Placement]>,
    // Start and end in `values` by active mask, then the empty placement.
    ranges: [(u16, u16); 256],
}

fn placement_new(layout: &StageLayout, feet: &FootPlacement) -> Placement {
    let mut out = Placement {
        key: 0,
        fields: 0,
        spots: 0,
        hit: [INVALID_COLUMN; NUM_FEET],
        placed: [0; MAX_PLACED],
        feet: 0,
        left_cols: 0,
        right_cols: 0,
        twisted: 0.0,
    };
    for (column, &foot) in feet.iter().enumerate() {
        if foot == Foot::None {
            continue;
        }
        let mask = FOOT_MASKS[foot_idx(foot)];
        out.key |= (foot as u32) << (3 * column);
        out.fields |= 0b111 << (3 * column);
        out.spots |= spot(foot_idx(foot), column);
        out.hit[foot_idx(foot)] = column as i8;
        out.feet |= mask;
        if mask & LEFT_FOOT_MASK != 0 {
            out.left_cols |= 1 << column;
        } else {
            out.right_cols |= 1 << column;
        }
    }
    let placed = (1..NUM_FEET).filter(|&foot| out.hit[foot] != INVALID_COLUMN);
    for (slot, foot) in out.placed.iter_mut().zip(placed) {
        *slot = foot as u8;
    }
    out.twisted = calc_twisted_foot_cost(layout, out.hit);
    out
}

pub(super) fn placement_table(layout: &StageLayout) -> PlacementTable {
    let cols = layout_cols(layout);
    let mut values = Vec::with_capacity(PERM_TOTALS[cols] + 1);
    let mut ranges = [(0, 0); 256];
    for (mask, range) in ranges.iter_mut().enumerate().take(1 << cols) {
        if mask.count_ones() as usize >= NUM_FEET {
            continue;
        }
        let start = values.len();
        let mut feet = [Foot::None; MAX_COLUMNS];
        permute_row(layout, mask as u8, &mut feet, 0, cols, 0, &mut |feet| {
            values.push(placement_new(layout, &feet));
        });
        assert!(values.len() - start <= MAX_PLACEMENTS);
        *range = (start as u16, values.len() as u16);
    }
    assert_eq!(values.len(), PERM_TOTALS[cols]);
    values.push(placement_new(layout, &[Foot::None; MAX_COLUMNS]));
    PlacementTable {
        values: values.into_boxed_slice(),
        ranges,
    }
}

impl PlacementTable {
    pub(super) fn get(&self, mask: u8) -> &[Placement] {
        let (start, end) = self.ranges[usize::from(mask)];
        &self.values[usize::from(start)..usize::from(end)]
    }

    /// Placements covering notes and holds, else notes alone, else none.
    pub(super) fn for_row(&self, row: &Row) -> &[Placement] {
        [row.note_mask | row.hold_mask, row.note_mask]
            .into_iter()
            .map(|mask| self.get(mask))
            .find(|placements| !placements.is_empty())
            .unwrap_or(&self.values[self.values.len() - 1..])
    }
}

// Costs by source have an entry per column a foot can come from, and the last
// entry for a foot that was not placed.
const SOURCES: usize = 16;
type BySource = [f32; SOURCES];

/// What one row makes of a placement. Costs are zero wherever `ITGmania` charges
/// nothing, so edges add them unconditionally.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
pub(super) struct RowStep {
    // Result key before the columns that stay, and the columns taken.
    key: u32,
    fields: u32,
    // Where a foot already stands if it jacks, stays on its hold, or was on the
    // other side of a footswitch or sideswitch.
    jack_spots: u32,
    hold_spots: u32,
    switch_spots: u32,
    side_spots: u32,
    // Costs of an edge that neither doublesteps nor jacks, that doublesteps, and
    // that jacks. Plain rows include every other cost added before facing.
    entry: [f32; 3],
    twisted: f32,
    // Bit offsets of the placed feet in `Initial::sources`.
    source_at: [u8; MAX_PLACED],
    feet: u8,
    // Placed feet if they can doublestep: all on one side and none on a hold.
    stepping: u8,
    one_side: bool,
    held: u8,
    // Cost of bracketing holds with taps, by `Initial::moved_sides`.
    bracket: [f32; 4],
    // Movement of each placed foot.
    reach: [BySource; MAX_PLACED],
    // Holdswitch onto each held column, charged unless a foot of the same side
    // already stands there.
    switch: [BySource; MAX_PLACED],
    same_side: [u32; MAX_PLACED],
    holder_at: [u8; MAX_PLACED],
}

/// Steps reused by every row of a chart, and rewritten for each row's placements.
/// Initialized in place via cold helpers to avoid large stack temporaries.
pub(super) struct RowSteps {
    taps: MaybeUninit<[RowStep; TAP_FEET.len()]>,
    any: MaybeUninit<[RowStep; MAX_PLACEMENTS]>,
    taps_ready: bool,
    any_ready: bool,
}

impl Default for RowSteps {
    #[inline(always)]
    fn default() -> Self {
        Self {
            taps: MaybeUninit::uninit(),
            any: MaybeUninit::uninit(),
            taps_ready: false,
            any_ready: false,
        }
    }
}

impl RowSteps {
    #[inline(always)]
    fn for_placements(&mut self, count: usize) -> &mut [RowStep] {
        if count <= TAP_FEET.len() {
            if !self.taps_ready {
                self.init_taps();
            }
            // SAFETY: `init_taps` zero-initialized `self.taps` (`ROW_STEP` is all zeros).
            unsafe { &mut self.taps.assume_init_mut()[..count] }
        } else {
            if !self.any_ready {
                self.init_any();
            }
            // SAFETY: `init_any` zero-initialized `self.any` (`ROW_STEP` is all zeros).
            unsafe { &mut self.any.assume_init_mut()[..count] }
        }
    }

    #[cold]
    #[inline(never)]
    fn init_taps(&mut self) {
        // SAFETY: `RowStep` consists of plain numeric/bool fields where all-zero is `ROW_STEP`.
        unsafe { std::ptr::write_bytes(self.taps.as_mut_ptr(), 0, 1) };
        self.taps_ready = true;
    }

    #[cold]
    #[inline(never)]
    fn init_any(&mut self) {
        // SAFETY: `RowStep` consists of plain numeric/bool fields where all-zero is `ROW_STEP`.
        unsafe { std::ptr::write_bytes(self.any.as_mut_ptr(), 0, 1) };
        self.any_ready = true;
    }
}

pub(super) const fn on_one_side(feet: u8) -> bool {
    (feet & LEFT_FOOT_MASK != 0) != (feet & RIGHT_FOOT_MASK != 0)
}

const fn source_shift(foot: usize) -> u8 {
    8 * (foot as u8 - 1)
}

#[inline(always)]
fn step_reach<const COLS: usize>(
    out: &mut RowStep,
    placement: &Placement,
    movement: &[[f32; COLS]; COLS],
    held: u8,
    feet: usize,
) {
    for (slot, &foot) in placement.placed[..feet].iter().enumerate() {
        let foot = usize::from(foot) % NUM_FEET;
        let costs = &mut out.reach[slot];
        let to = placement.hit[foot] as usize % COLS;
        let other = placement.hit[OTHER_FOOT_IDXS[foot]];
        if other == INVALID_COLUMN {
            costs[..COLS].copy_from_slice(&movement[to]);
        } else {
            for (cost, moved) in costs.iter_mut().zip(movement[to]) {
                *cost = moved * 0.2;
            }
            costs[other as usize % COLS] = 0.0;
        }
        // A foot that keeps holding its column does not move.
        if held & FOOT_MASKS[foot] != 0 {
            costs[to] = 0.0;
        }
        out.source_at[slot] = source_shift(foot);
    }
}

// Tabulates the held columns and returns the feet on them.
fn step_holds<const COLS: usize>(
    out: &mut RowStep,
    layout: &StageLayout,
    placement: &Placement,
    held_cols: u8,
    bracket_taps: [f32; 2],
) -> u8 {
    let mut held = 0;
    let mut mask = held_cols;
    let mut slot = 0;
    while mask != 0 && slot < MAX_PLACED {
        let column = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        let foot = (placement.key >> (3 * column)) as usize & 0b111;
        let side = if FOOT_MASKS[foot] & LEFT_FOOT_MASK != 0 {
            LEFT_FOOT_MASK
        } else {
            RIGHT_FOOT_MASK
        };
        held |= FOOT_MASKS[foot];
        for (from, cost) in out.switch[slot].iter_mut().enumerate().take(COLS) {
            *cost = layout_hold_switch_cost(layout, column, from);
        }
        out.switch[slot][SOURCES - 1] = HOLDSWITCH_WEIGHT;
        out.same_side[slot] = spots(side, 1 << column);
        out.holder_at[slot] = source_shift(foot);
        slot += 1;
    }
    let taps = |pair: u8, cost: f32| {
        let tapped = placement.feet & pair == pair && (held & pair).is_power_of_two();
        weigh(tapped, cost)
    };
    let [still, moved] = bracket_taps;
    for (sides, cost) in out.bracket.iter_mut().enumerate() {
        *cost = taps(LEFT_FOOT_MASK, [still, moved][sides % 2])
            + taps(RIGHT_FOOT_MASK, [still, moved][sides / 2 % 2]);
    }
    held
}

// Facts shared by every edge leaving one initial state.
struct Initial {
    columns: u32,
    // Spots of the placed feet, with none placed in the synthetic start.
    spots: u32,
    // Column of each foot as an index by source, one byte per foot.
    sources: u32,
    // See `repeatable_feet`.
    repeatable: u8,
    // Bit zero if either left foot moved, bit one if either right foot did.
    moved_sides: u8,
    // Key bits given up when the heel, toe, or both feet of a side move.
    left_clear: [u32; 4],
    right_clear: [u32; 4],
    // Spin cost by the class of the result.
    spin: &'static [f32; 4],
}

// Two states facing backward in opposite turns, classes one and two, spin.
static SPIN_COSTS: [[f32; 4]; 4] = [
    [0.0; 4],
    [0.0, 0.0, SPIN_WEIGHT, 0.0],
    [0.0, SPIN_WEIGHT, 0.0, 0.0],
    [0.0; 4],
];

// Feet are numbered from one: left heel, left toe, right heel, right toe.
pub(super) const fn key_clears(columns: u32) -> ([u32; 4], [u32; 4]) {
    let (ones, twos, fours) = (
        columns & FIELD_ONES,
        columns >> 1 & FIELD_ONES,
        columns >> 2 & FIELD_ONES,
    );
    let left = (ones ^ twos) * 0b111;
    let left_toe = (twos & !ones) * 0b111;
    let right_toe = fours * 0b111;
    let right = right_toe | ((ones & twos) * 0b111);
    ([0, left, left_toe, left], [0, right, right_toe, right])
}

/// The feet of the only side that moved without holding, which can jack or
/// doublestep. A jump has none.
#[inline(always)]
pub(super) const fn repeatable_feet(key: u32) -> u8 {
    let free = (key >> 24 & !(key >> 28)) as u8 & 0x0f;
    match (free & LEFT_FOOT_MASK != 0, free & RIGHT_FOOT_MASK != 0) {
        (true, false) => LEFT_FOOT_MASK,
        (false, true) => RIGHT_FOOT_MASK,
        _ => 0,
    }
}

#[inline(always)]
fn initial_new<const COLS: usize>(
    g: &StepParityGenerator,
    key: u32,
    is_start: bool,
    spin_class4: &[u8],
) -> Initial {
    let columns = key & if COLS == 4 { 0x0fff } else { COLUMN_BITS };
    let (feet, spots, class) = if COLS == 4 {
        let base = if is_start {
            &START_BASE4
        } else {
            &STATE_BASE4[columns as usize]
        };
        let class = spin_class4[columns as usize] & 0b11;
        (base.where_the_feet_are, base.spots, class)
    } else {
        let feet = if is_start {
            [0; NUM_FEET]
        } else {
            feet_from_key8(key)
        };
        let spots = STATE_BASE4[columns as usize & (SINGLE_STATE_COUNT - 1)].spots
            | STATE_BASE4[columns as usize >> 12].spots << 4;
        let class = spin_class_feet(g.layout, &feet, false);
        (feet, spots, class)
    };
    let moved = (key >> 24 & 0x0f) as u8;
    let (left_clear, right_clear) = key_clears(columns);
    let [_, sources @ ..] = feet.map(|column| column as u8 % SOURCES as u8);
    Initial {
        columns,
        spots,
        sources: u32::from_le_bytes(sources),
        repeatable: repeatable_feet(key),
        moved_sides: u8::from(moved & LEFT_FOOT_MASK != 0)
            | u8::from(moved & RIGHT_FOOT_MASK != 0) << 1,
        left_clear,
        right_clear,
        spin: &SPIN_COSTS[usize::from(class) % 4],
    }
}

// The weight, or zero, without a branch.
#[inline(always)]
pub(super) const fn weigh(applies: bool, weight: f32) -> f32 {
    f32::from_bits(weight.to_bits() & (applies as u32).wrapping_neg())
}

#[inline(always)]
fn by_source(costs: &BySource, sources: u32, at: u8) -> f32 {
    costs[(sources >> (at % 32)) as usize % SOURCES]
}

/// Relaxes every edge from the previous layer into `next_links`. `PLAIN` rows,
/// without holds or mines, compile without those terms. Finding an edge's result
/// comes before costing it, in separate loops over the few placements, so each
/// loop's values fit in registers.
#[allow(clippy::too_many_lines)]
pub(super) fn solve_row<const COLS: usize, const PLAIN: bool>(
    g: &mut StepParityGenerator,
    steps: &mut RowSteps,
    placements: &[Placement],
    prev_start: usize,
    start_id: usize,
    next_start: usize,
    row: &Row,
    ctx: RowCostCtx,
    elapsed: f32,
    prev_row_has_live_hold: bool,
) {
    let layout = g.layout;
    let mine_mask = if PLAIN { 0 } else { ctx.mine_mask };
    let facing_cost4 = g.facing_cost4.map_or(&[][..], |costs| &costs[..]);
    let spin_class4 = g.spin_class4.map_or(&[][..], |classes| &classes[..]);
    let covered = placements[0].left_cols | placements[0].right_cols;
    let feet = placements[0].feet.count_ones() as usize;
    let held_cols = if PLAIN { 0 } else { row.hold_mask & covered };
    let holds = held_cols.count_ones() as usize;
    let side_cols = ctx.side_mask & covered;

    let mut movement = [[0.0; COLS]; COLS];
    let mut mask = covered;
    while mask != 0 {
        let to = mask.trailing_zeros() as usize % COLS;
        mask &= mask - 1;
        // Distances are symmetric, so this reads one contiguous table row.
        #[cfg(all(
            any(target_arch = "x86", target_arch = "x86_64"),
            target_feature = "sse2"
        ))]
        {
            #[cfg(target_arch = "x86")]
            use std::arch::x86::{_mm_div_ps, _mm_loadu_ps, _mm_set1_ps, _mm_storeu_ps};
            #[cfg(target_arch = "x86_64")]
            use std::arch::x86_64::{_mm_div_ps, _mm_loadu_ps, _mm_set1_ps, _mm_storeu_ps};
            let base = to * MAX_COLUMNS;
            // SAFETY: SSE2 is enabled; `COLS` is 4 or 8 and `to < COLS <= MAX_COLUMNS`.
            unsafe {
                let div = _mm_set1_ps(elapsed);
                let src = layout.movement_costs.as_ptr().add(base);
                let dst = movement[to].as_mut_ptr();
                _mm_storeu_ps(dst, _mm_div_ps(_mm_loadu_ps(src), div));
                if COLS == MAX_COLUMNS {
                    _mm_storeu_ps(dst.add(4), _mm_div_ps(_mm_loadu_ps(src.add(4)), div));
                }
            }
        }
        #[cfg(not(all(
            any(target_arch = "x86", target_arch = "x86_64"),
            target_feature = "sse2"
        )))]
        for (from, cost) in movement[to].iter_mut().enumerate() {
            *cost = layout_movement_cost(layout, to, from) / elapsed;
        }
    }
    let doublestep = weigh(!prev_row_has_live_hold, DOUBLESTEP_WEIGHT);
    let slow_bracket = if elapsed > SLOW_BRACKET_THRESHOLD && row.note_count >= 2 {
        (elapsed - SLOW_BRACKET_THRESHOLD) * SLOW_BRACKET_WEIGHT
    } else {
        0.0
    };
    let footswitch = if ctx.mine_mask == 0 {
        tap_footswitch_cost(elapsed)
    } else {
        0.0
    };
    let bracket_taps = if PLAIN {
        [0.0, 0.0]
    } else {
        [BRACKETTAP_WEIGHT, BRACKETTAP_WEIGHT * (1.0 / elapsed)]
    };
    let jack = tap_jack_cost(elapsed);
    // Costs only add up when time does not run backward. An edge from a path that
    // costs no less than the best is then useless. Skipping it pays on doubles,
    // where facing and spin are computed, but not on singles, which tabulate them.
    let skips_worse = COLS != 4 && elapsed >= 0.0;

    let steps = steps.for_placements(placements.len());
    for (step, placement) in steps.iter_mut().zip(placements) {
        let held = if PLAIN {
            0
        } else {
            step_holds::<COLS>(step, layout, placement, held_cols, bracket_taps)
        };
        step.held = held;
        step_reach(step, placement, &movement, held, feet);
        let one_side = on_one_side(placement.feet);
        step.key = placement.key | u32::from(held) << 28;
        step.fields = placement.fields;
        step.feet = placement.feet;
        step.hold_spots = placement.spots & spots(held, 0xff);
        step.jack_spots = placement.spots & !step.hold_spots;
        step.switch_spots = spots(LEFT_FOOT_MASK, placement.right_cols)
            | spots(RIGHT_FOOT_MASK, placement.left_cols);
        step.side_spots = spots(!placement.feet & 0x0f, side_cols);
        let steps_free = held == 0 && one_side;
        step.stepping = placement.feet * u8::from(steps_free);
        step.one_side = one_side;
        step.twisted = placement.twisted;
        step.entry = [
            0.0,
            doublestep,
            weigh(steps_free && feet == 2, BRACKETJACK_WEIGHT),
        ];
        if PLAIN {
            let slow_bracket = weigh(one_side, slow_bracket);
            step.entry = step
                .entry
                .map(|cost| cost + slow_bracket + placement.twisted);
        }
    }
    let steps = &*steps;
    let step_count = steps.len();
    let mut edges = [MaybeUninit::<(usize, u32)>::uninit(); MAX_PLACEMENTS];

    for j in 0..g.prev_links.len() {
        let init_id = prev_start + j;
        let is_start = init_id == start_id;
        let init_key = if is_start {
            0
        } else {
            parity_state_key::<COLS>(g, init_id)
        };
        let initial = initial_new::<COLS>(g, init_key, is_start, spin_class4);
        let init_cost = g.prev_links[j].cost;

        for (edge, step) in edges.iter_mut().zip(steps) {
            let stays = step.hold_spots & initial.spots;
            let moved = if PLAIN {
                step.feet
            } else if holds == 1 {
                step.feet & !(step.held * u8::from(stays != 0))
            } else {
                step.feet & !spot_feet(stays)
            };
            let clear = initial.left_clear[usize::from(moved % 4)]
                | initial.right_clear[usize::from(moved / 4 % 4)];
            let key = initial.columns & !(clear | step.fields) | step.key | u32::from(moved) << 24;
            let index = match row_map_probe::<COLS, true>(&g.state_map, key) {
                RowMapProbe::Found(index) => index,
                RowMapProbe::Vacant(slot) => {
                    parity_add_node::<COLS>(g, key);
                    let index = g.next_links.len();
                    g.next_links.push(LayerLink { cost: f32::MAX });
                    row_map_insert_at::<COLS, true>(&mut g.state_map, slot, key, index);
                    index
                }
            };
            edge.write((index, key));
        }

        // SAFETY: the loop above wrote the first `step_count` elements of `edges`.
        let written_edges =
            unsafe { std::slice::from_raw_parts(edges.as_ptr().cast::<(usize, u32)>(), step_count) };
        let jack_spots = initial.spots & spots(initial.repeatable, 0xff);
        for (&(index, key), step) in written_edges.iter().zip(steps) {
            // SAFETY: every `index` in `written_edges` was returned by `row_map_probe`
            // or just pushed onto `g.next_links`, so `index < g.next_links.len()`.
            let best = unsafe { g.next_links.get_unchecked(index) }.cost;
            if skips_worse && init_cost >= best {
                continue;
            }
            let jacked = jack_spots & step.jack_spots != 0;
            let doublestepped = step.stepping & initial.repeatable != 0;
            let entry = step.entry[if jacked {
                2
            } else {
                usize::from(doublestepped)
            }];
            let (mut cost, one_side) = if PLAIN {
                (entry, step.one_side)
            } else {
                let occupied = if mine_mask == 0 {
                    0
                } else if COLS == 8 {
                    occupied_mask_from_key8(key)
                } else {
                    state_from_key::<COLS>(key).occupied_mask
                };
                let mut switch = 0.0;
                for hold in 0..holds {
                    let onto = by_source(&step.switch[hold], initial.sources, step.holder_at[hold]);
                    switch += weigh(initial.spots & step.same_side[hold] == 0, onto);
                }
                let one_side = on_one_side((key >> 24) as u8 % 16);
                let mut cost = weigh(occupied & mine_mask != 0, MINE_WEIGHT);
                cost += switch;
                cost += step.bracket[usize::from(initial.moved_sides) % 4];
                cost += entry;
                cost += weigh(one_side, slow_bracket);
                cost += step.twisted;
                (cost, one_side)
            };
            let (facing, spin) = if COLS == 4 {
                let columns = key as usize & 0x0fff;
                (facing_cost4[columns], spin_class4[columns] >> 2)
            } else {
                facing_and_spin8(layout, key)
            };
            cost += facing;
            cost += initial.spin[usize::from(spin) % 4];
            if footswitch != 0.0 {
                let switched = initial.spots & step.switch_spots != 0;
                cost += weigh(switched, footswitch);
            }
            if side_cols != 0 {
                // Feet that stay behind lose their column to the placement. It
                // covers too few columns, or leaves too few feet, for three.
                let switched = initial.spots & step.side_spots;
                let second = switched & switched.wrapping_sub(1);
                cost +=
                    weigh(switched != 0, SIDESWITCH_WEIGHT) + weigh(second != 0, SIDESWITCH_WEIGHT);
            }
            if mine_mask != 0 {
                cost += weigh(jacked, MISSED_FOOTSWITCH_WEIGHT);
            }
            if jack != 0.0 {
                cost += weigh(jacked && one_side, jack);
            }
            let mut reach = 0.0;
            for (costs, &at) in step.reach.iter().zip(&step.source_at).take(feet) {
                reach += by_source(costs, initial.sources, at);
            }
            cost += reach;

            let total = init_cost + cost;
            if total < best {
                // SAFETY: `index < g.next_links.len()` as above.
                unsafe { g.next_links.get_unchecked_mut(index) }.cost = total;
                parity_set_pred::<COLS>(g, next_start + index, init_id as u32);
            }
        }
    }
}

#[cfg(test)]
const ROW_STEP: RowStep = RowStep {
    key: 0,
    fields: 0,
    jack_spots: 0,
    hold_spots: 0,
    switch_spots: 0,
    side_spots: 0,
    entry: [0.0; 3],
    twisted: 0.0,
    source_at: [0; MAX_PLACED],
    feet: 0,
    stepping: 0,
    one_side: false,
    held: 0,
    bracket: [0.0; 4],
    reach: [[0.0; SOURCES]; MAX_PLACED],
    switch: [[0.0; SOURCES]; MAX_PLACED],
    same_side: [0; MAX_PLACED],
    holder_at: [0; MAX_PLACED],
};

#[cfg(test)]
mod tests {
    use super::super::{FEET, FOOT_FROM_KEY_BITS, dance_double_cache, dance_single_cache};
    use super::*;

    #[test]
    fn placements_match_rows() {
        for cache in [dance_single_cache(), dance_double_cache()] {
            let cols = layout_cols(&cache.layout);
            let mut total = 0;
            for mask in 0u8..=255 {
                let mut expected = Vec::with_capacity(MAX_PLACEMENTS);
                if usize::from(mask) < 1 << cols {
                    let mut feet = [Foot::None; MAX_COLUMNS];
                    permute_row(&cache.layout, mask, &mut feet, 0, cols, 0, &mut |feet| {
                        expected.push(feet);
                    });
                }
                let actual = cache.placements.get(mask).iter().map(|placement| {
                    std::array::from_fn(|column| {
                        FOOT_FROM_KEY_BITS[(placement.key >> (3 * column)) as usize & 0b111]
                    })
                });
                total += expected.len();
                assert_eq!(
                    actual.collect::<Vec<FootPlacement>>(),
                    expected,
                    "columns={cols}, mask={mask}"
                );
            }
            assert_eq!(total, PERM_TOTALS[cols]);
        }
    }

    #[test]
    fn hold_switches_compare_foot_sides() {
        const COLUMN: usize = 2;
        let layout = &dance_single_cache().layout;
        let is_left = |foot| matches!(foot, Foot::LeftHeel | Foot::LeftToe);
        for foot in FEET {
            let mut feet = [Foot::None; MAX_COLUMNS];
            feet[COLUMN] = foot;
            let placement = placement_new(layout, &feet);
            let mut step = ROW_STEP;
            let held = step_holds::<4>(&mut step, layout, &placement, 1 << COLUMN, [0.0; 2]);
            assert_eq!(held, FOOT_MASKS[foot_idx(foot)]);
            for from in [Foot::None].into_iter().chain(FEET) {
                let key = (from as u32) << (3 * COLUMN);
                let there = STATE_BASE4[key as usize].spots & step.same_side[0] != 0;
                assert_eq!(there, from != Foot::None && is_left(from) == is_left(foot));
            }
            // A foot from nowhere pays in full, and one already there nothing.
            let sources = |from: u32| from << step.holder_at[0];
            let onto = |from| by_source(&step.switch[0], sources(from), step.holder_at[0]);
            assert_eq!(onto(SOURCES as u32 - 1), HOLDSWITCH_WEIGHT);
            for from in 0..4 {
                let expected = layout_hold_switch_cost(layout, COLUMN, from);
                assert_eq!(onto(from as u32), expected);
            }
        }
    }
}
