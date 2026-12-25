use std::sync::OnceLock;

use crate::timing::{
    BeatTimeCursorF32, FakeRowCursor, ROWS_PER_BEAT, TimingData, beat_to_note_row_f32,
    fakes as timing_fakes, fixed_timing_parts, get_time_for_beat_f32,
};

mod lanes;
mod row_step;
mod single_row;
mod tap_list;
mod tap_row;
mod tap_run;
mod tap_settle;
mod tap_tech;

use tap_run::WideRows;
use tap_tech::TapTally;

const INVALID_COLUMN: i8 = -1;
const CLM_SECOND_INVALID: f32 = -1.0;
const HOLD_END_NONE: f32 = -1.0;
const MAX_NOTE_ROW: i32 = 1 << 30;
const MISSING_HOLD_LENGTH_BEATS: f32 = MAX_NOTE_ROW as f32 / ROWS_PER_BEAT as f32;

// Weights and thresholds
const DOUBLESTEP_WEIGHT: f32 = 850.0;
const BRACKETJACK_WEIGHT: f32 = 20.0;
const JACK_WEIGHT: f32 = 30.0;
const SLOW_BRACKET_WEIGHT: f32 = 300.0;
const TWISTED_FOOT_WEIGHT: f32 = 100_000.0;
const BRACKETTAP_WEIGHT: f32 = 400.0;
const HOLDSWITCH_WEIGHT: f32 = 55.0;
const MINE_WEIGHT: f32 = 10000.0;
const FOOTSWITCH_WEIGHT: f32 = 325.0;
const MISSED_FOOTSWITCH_WEIGHT: f32 = 500.0;
const FACING_WEIGHT: f32 = 2.0;
const DISTANCE_WEIGHT: f32 = 6.0;
const SPIN_WEIGHT: f32 = 1000.0;
const SIDESWITCH_WEIGHT: f32 = 130.0;

const JACK_THRESHOLD: f32 = 0.1;
const SLOW_BRACKET_THRESHOLD: f32 = 0.15;
const SLOW_FOOTSWITCH_THRESHOLD: f32 = 0.2;
const SLOW_FOOTSWITCH_IGNORE: f32 = 0.4;
const JACK_CUTOFF: f32 = 0.176;
const FOOTSWITCH_CUTOFF: f32 = 0.3;
const DOUBLESTEP_CUTOFF: f32 = 0.235;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Ord, PartialOrd, Default)]
#[repr(u8)]
pub enum Foot {
    #[default]
    None = 0,
    LeftHeel = 1,
    LeftToe = 2,
    RightHeel = 3,
    RightToe = 4,
}

#[inline(always)]
const fn foot_idx(f: Foot) -> usize {
    f as usize
}

const NUM_FEET: usize = 5;
const MAX_COLUMNS: usize = 8;
const PAIR_STRIDE: usize = MAX_COLUMNS + 1;
const PAIR_LEN: usize = PAIR_STRIDE * PAIR_STRIDE;
const DIST_LEN: usize = MAX_COLUMNS * MAX_COLUMNS;
const SINGLE_COLS: usize = 4;
const FEET: [Foot; 4] = [
    Foot::LeftHeel,
    Foot::LeftToe,
    Foot::RightHeel,
    Foot::RightToe,
];
const TAP_FEET: [Foot; 2] = [Foot::LeftHeel, Foot::RightHeel];
const FOOT_FROM_KEY_BITS: [Foot; 8] = [
    Foot::None,
    Foot::LeftHeel,
    Foot::LeftToe,
    Foot::RightHeel,
    Foot::RightToe,
    Foot::None,
    Foot::None,
    Foot::None,
];
const FOOT_MASKS: [u8; NUM_FEET] = [0, 1, 2, 4, 8];
const OTHER_FOOT_IDXS: [usize; NUM_FEET] = [0, 2, 1, 4, 3];
const LEFT_FOOT_MASK: u8 = FOOT_MASKS[1] | FOOT_MASKS[2];
const RIGHT_FOOT_MASK: u8 = FOOT_MASKS[3] | FOOT_MASKS[4];
// Exact permutation totals for the fixed dance-single and dance-double layouts.
const PERM_TOTALS: [usize; 9] = [0, 0, 0, 0, 85, 0, 0, 0, 517];
const OTHER_PART_OF_FOOT: [Foot; NUM_FEET] = [
    Foot::None,
    Foot::LeftToe,
    Foot::LeftHeel,
    Foot::RightToe,
    Foot::RightHeel,
];

const ROW_MAP_MIN_CAP: usize = 256;

struct RowStateMap {
    entries: Vec<RowMapEntry>,
    epoch: u32,
    mask: usize,
}

#[derive(Clone, Copy, Default)]
struct RowMapEntry {
    key: u32,
    meta: u32,
}

const fn row_map_hash(x: u32) -> usize {
    // 0x9E3779B9 is the 32-bit golden ratio prime
    x.wrapping_mul(0x9E37_79B9) as usize
}

// Dance-single has at most 625 states per layer; dance-double can encode at
// most 868,608 moved/holding placements. The narrower single value leaves a
// 22-bit epoch, avoiding periodic table clears on long charts.
const fn row_map_val_bits<const COLS: usize, const LAYER_LOCAL: bool>() -> u32 {
    if COLS == 4 && LAYER_LOCAL { 10 } else { 20 }
}

const fn row_map_val_mask<const COLS: usize, const LAYER_LOCAL: bool>() -> u32 {
    (1 << row_map_val_bits::<COLS, LAYER_LOCAL>()) - 1
}

const fn row_map_epoch_max<const COLS: usize, const LAYER_LOCAL: bool>() -> u32 {
    (1 << (u32::BITS - row_map_val_bits::<COLS, LAYER_LOCAL>())) - 1
}

#[derive(Clone, Copy)]
enum RowMapProbe {
    Found(usize),
    Vacant(usize),
}

#[inline(always)]
const fn row_map_hash_for_key<const COLS: usize>(key: u32) -> usize {
    let hash = row_map_hash(key);
    if COLS == SINGLE_COLS {
        // The minimum table mask selects the low product byte. Fold the upper
        // byte into it so column 4 and moved/holding flags affect every size.
        hash ^ (hash >> 24)
    } else if COLS == MAX_COLUMNS && key >> 28 == 0 {
        // Dance-double column bits extend above the low bits selected by the
        // power-of-two table. Fold them down for states without active holds.
        hash ^ (hash >> 16)
    } else {
        hash
    }
}

const fn row_map_new() -> RowStateMap {
    RowStateMap {
        entries: Vec::new(),
        epoch: 1,
        mask: 0,
    }
}

fn row_map_cap<const COLS: usize>(expected: usize) -> usize {
    let min_cap = if COLS == MAX_COLUMNS {
        1024
    } else {
        ROW_MAP_MIN_CAP
    };
    let target = expected.saturating_mul(2).max(min_cap);
    let mut cap = min_cap;
    while cap < target && cap <= (usize::MAX >> 1) {
        cap <<= 1;
    }
    cap
}

fn row_map_reset<const COLS: usize, const LAYER_LOCAL: bool>(
    map: &mut RowStateMap,
    expected: usize,
) {
    let need = row_map_cap::<COLS>(expected);
    if need > map.entries.len() {
        map.entries.resize(need, RowMapEntry::default());
        map.mask = need - 1;
    }
    map.epoch += 1;
    if map.epoch > row_map_epoch_max::<COLS, LAYER_LOCAL>() {
        for entry in &mut map.entries {
            entry.meta = 0;
        }
        map.epoch = 1;
    }
}

#[inline(always)]
fn row_map_probe<const COLS: usize, const LAYER_LOCAL: bool>(
    map: &RowStateMap,
    key: u32,
) -> RowMapProbe {
    debug_assert!(map.mask != 0 && map.mask < map.entries.len());
    let hash = row_map_hash_for_key::<COLS>(key);
    let mut idx = hash & map.mask;
    loop {
        // SAFETY: `row_map_reset` sets `map.mask = need - 1` where `need <= map.entries.len()`
        // is a power of two, so `idx & map.mask < map.entries.len()`.
        let entry = unsafe { map.entries.get_unchecked(idx) };
        let meta = entry.meta;
        if meta >> row_map_val_bits::<COLS, LAYER_LOCAL>() != map.epoch {
            return RowMapProbe::Vacant(idx);
        }
        if entry.key == key {
            return RowMapProbe::Found((meta & row_map_val_mask::<COLS, LAYER_LOCAL>()) as usize);
        }
        idx = (idx + 1) & map.mask;
    }
}

#[inline(always)]
fn row_map_insert_at<const COLS: usize, const LAYER_LOCAL: bool>(
    map: &mut RowStateMap,
    idx: usize,
    key: u32,
    val: usize,
) {
    debug_assert!(idx < map.entries.len());
    debug_assert!(val <= row_map_val_mask::<COLS, LAYER_LOCAL>() as usize);
    // SAFETY: `idx` came from `row_map_probe`, which guarantees `idx <= map.mask < entries.len()`.
    let entry = unsafe { map.entries.get_unchecked_mut(idx) };
    entry.key = key;
    entry.meta = (map.epoch << row_map_val_bits::<COLS, LAYER_LOCAL>()) | val as u32;
}

#[derive(Debug, Clone, Copy, Default)]
struct StagePoint {
    x: f32,
    y: f32,
}

#[derive(Debug, Clone)]
struct StageLayout {
    cols: u8,
    columns: [StagePoint; MAX_COLUMNS],
    up_mask: u8,
    down_mask: u8,
    side_mask: u8,
    avg_points: [StagePoint; PAIR_LEN],
    facing_x_penalty: [f32; PAIR_LEN],
    facing_y_penalty: [f32; PAIR_LEN],
    bracket_ok: [bool; DIST_LEN],
    hold_switch_cost: [f32; DIST_LEN],
    movement_costs: [f32; DIST_LEN],
}

fn dance_single_layout() -> StageLayout {
    layout_new(
        &[
            StagePoint { x: 0.0, y: 1.0 },
            StagePoint { x: 1.0, y: 0.0 },
            StagePoint { x: 1.0, y: 2.0 },
            StagePoint { x: 2.0, y: 1.0 },
        ],
        1u8 << 2,
        1u8 << 1,
        (1u8 << 0) | (1u8 << 3),
    )
}

fn dance_double_layout() -> StageLayout {
    layout_new(
        &[
            StagePoint { x: 0.0, y: 1.0 },
            StagePoint { x: 1.0, y: 0.0 },
            StagePoint { x: 1.0, y: 2.0 },
            StagePoint { x: 2.0, y: 1.0 },
            StagePoint { x: 3.0, y: 1.0 },
            StagePoint { x: 4.0, y: 0.0 },
            StagePoint { x: 4.0, y: 2.0 },
            StagePoint { x: 5.0, y: 1.0 },
        ],
        (1u8 << 2) | (1u8 << 6),
        (1u8 << 1) | (1u8 << 5),
        (1u8 << 0) | (1u8 << 3) | (1u8 << 4) | (1u8 << 7),
    )
}

#[allow(clippy::similar_names)] // Paired x/y coordinate tables are intentionally parallel.
fn layout_new(points: &[StagePoint], up_mask: u8, down_mask: u8, side_mask: u8) -> StageLayout {
    let cols = points.len();
    debug_assert!(cols <= MAX_COLUMNS);
    let mut columns = [StagePoint::default(); MAX_COLUMNS];
    columns[..cols].copy_from_slice(points);

    let pair_stride = cols + 1;
    let invalid = cols;

    let mut avg_points = [StagePoint::default(); PAIR_LEN];
    let mut facing_x_penalty = [0.0f32; PAIR_LEN];
    let mut facing_y_penalty = [0.0f32; PAIR_LEN];

    // ITGmania calls C++ pow on float inputs and narrows back to float.
    // Matching that order keeps path costs stable on exact-tie charts.
    let facing_penalty = |v: f32| -> f32 {
        let base = -(v.min(0.0));
        if base > 0.0 {
            (f64::from(base).powf(1.8) * 100.0) as f32
        } else {
            0.0
        }
    };

    for left in 0..pair_stride {
        for right in 0..pair_stride {
            let idx = left * PAIR_STRIDE + right;
            let lp = if left == invalid {
                None
            } else {
                Some(columns[left])
            };
            let rp = if right == invalid {
                None
            } else {
                Some(columns[right])
            };

            avg_points[idx] = match (lp, rp) {
                (None, None) => StagePoint::default(),
                (None, Some(r)) => r,
                (Some(l), None) => l,
                (Some(l), Some(r)) => StagePoint {
                    // Preserve ITG-compatible overflow and rounding behavior.
                    #[allow(clippy::manual_midpoint)]
                    x: (l.x + r.x) / 2.0,
                    #[allow(clippy::manual_midpoint)]
                    y: (l.y + r.y) / 2.0,
                },
            };

            if left == right || left == invalid || right == invalid {
                continue;
            }

            let (dx, dy) = (
                columns[right].x - columns[left].x,
                columns[right].y - columns[left].y,
            );
            let dist = (dx * dx + dy * dy).sqrt();
            if dist == 0.0 {
                continue;
            }

            let (ndx, ndy) = (dx / dist, dy / dist);
            let (mut xm, mut ym) = (
                f64::from(ndx).powf(4.0) as f32,
                f64::from(ndy).powf(4.0) as f32,
            );
            if ndx <= 0.0 {
                xm = -xm;
            }
            if ndy <= 0.0 {
                ym = -ym;
            }
            facing_x_penalty[idx] = facing_penalty(xm) * FACING_WEIGHT;
            facing_y_penalty[idx] = facing_penalty(ym) * FACING_WEIGHT;
        }
    }

    let mut bracket_ok = [false; DIST_LEN];
    let mut hold_switch_cost = [0.0f32; DIST_LEN];
    let mut movement_costs = [0.0f32; DIST_LEN];

    for l in 0..cols {
        for r in 0..cols {
            let (dx, dy) = (columns[l].x - columns[r].x, columns[l].y - columns[r].y);
            let sq = dx * dx + dy * dy;
            let idx = l * MAX_COLUMNS + r;
            bracket_ok[idx] = sq <= 2.0;
            let dist = sq.sqrt();
            hold_switch_cost[idx] = dist * HOLDSWITCH_WEIGHT;
            movement_costs[idx] = dist * DISTANCE_WEIGHT;
        }
    }

    StageLayout {
        cols: cols as u8,
        columns,
        up_mask,
        down_mask,
        side_mask,
        avg_points,
        facing_x_penalty,
        facing_y_penalty,
        bracket_ok,
        hold_switch_cost,
        movement_costs,
    }
}

#[inline(always)]
const fn layout_cols(layout: &StageLayout) -> usize {
    layout.cols as usize
}

#[inline(always)]
const fn layout_bracket_ok(layout: &StageLayout, c1: usize, c2: usize) -> bool {
    layout.bracket_ok[c1 * MAX_COLUMNS + c2]
}

#[inline(always)]
const fn layout_hold_switch_cost(layout: &StageLayout, c1: usize, c2: usize) -> f32 {
    layout.hold_switch_cost[c1 * MAX_COLUMNS + c2]
}

#[inline(always)]
const fn layout_movement_cost(layout: &StageLayout, c1: usize, c2: usize) -> f32 {
    layout.movement_costs[c1 * MAX_COLUMNS + c2]
}

#[inline(always)]
const fn layout_pair_idx(layout: &StageLayout, left: i8, right: i8) -> usize {
    let max = if (layout.cols as usize) < MAX_COLUMNS {
        layout.cols as usize
    } else {
        MAX_COLUMNS
    };
    let l = if left < 0 {
        max
    } else {
        (left as usize) & (MAX_COLUMNS - 1)
    };
    let r = if right < 0 {
        max
    } else {
        (right as usize) & (MAX_COLUMNS - 1)
    };
    l * PAIR_STRIDE + r
}

#[inline(always)]
const fn layout_facing_x(layout: &StageLayout, l: i8, r: i8) -> f32 {
    layout.facing_x_penalty[layout_pair_idx(layout, l, r)]
}

#[inline(always)]
const fn layout_facing_y(layout: &StageLayout, l: i8, r: i8) -> f32 {
    layout.facing_y_penalty[layout_pair_idx(layout, l, r)]
}

#[inline(always)]
const fn layout_avg_point(layout: &StageLayout, l: i8, r: i8) -> StagePoint {
    layout.avg_points[layout_pair_idx(layout, l, r)]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum TapNoteType {
    #[default]
    Empty,
    Tap,
    Lift,
    HoldHead,
    Mine,
    Fake,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct IntermediateNoteData {
    note_type: TapNoteType,
    col: usize,
    beat: f32,
    hold_length: f32,
    fake: bool,
    second: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct Row {
    second: f32,
    beat: f32,
    note_count: u8,
    note_mask: u8,
    hold_mask: u8,
    tech_mask: u8,
    mine_mask: u8,
    mine_i32_mask: u8,
    fake_mine_mask: u8,
    // Derived while rows are built so the DP never rescans hold endpoints.
    has_live_hold: bool,
}

#[derive(Clone, Copy)]
struct RowCostCtx {
    active_mask: u8,
    mine_mask: u8,
    side_mask: u8,
    has_hold: bool,
}

const fn row_new() -> Row {
    Row {
        second: 0.0,
        beat: 0.0,
        note_count: 0,
        note_mask: 0,
        tech_mask: 0,
        hold_mask: 0,
        mine_mask: 0,
        mine_i32_mask: 0,
        fake_mine_mask: 0,
        has_live_hold: false,
    }
}

#[inline(always)]
const fn row_cost_ctx(row: &Row, layout: &StageLayout) -> RowCostCtx {
    let active_mask = row.note_mask | row.hold_mask;
    let mine_mask = row.mine_mask | row.fake_mine_mask;
    RowCostCtx {
        active_mask,
        mine_mask,
        side_mask: active_mask & layout.side_mask,
        has_hold: row.hold_mask != 0,
    }
}

/// Whether a time is at least `from` and below `end`, which are positive. As integers
/// such floats keep their order, below NaN and anything negative, and their bounds take
/// up no vector registers.
#[inline(always)]
const fn is_within(elapsed: f32, from: f32, end: f32) -> bool {
    let bits = elapsed.to_bits();
    from.to_bits() <= bits && bits < end.to_bits()
}

#[inline(always)]
fn tap_footswitch_cost(elapsed: f32) -> f32 {
    if is_within(elapsed, SLOW_FOOTSWITCH_THRESHOLD, SLOW_FOOTSWITCH_IGNORE) {
        let scaled = elapsed - SLOW_FOOTSWITCH_THRESHOLD;
        (scaled / (SLOW_FOOTSWITCH_THRESHOLD + scaled)) * FOOTSWITCH_WEIGHT
    } else {
        0.0
    }
}

#[inline(always)]
fn tap_jack_cost(elapsed: f32) -> f32 {
    if elapsed < JACK_THRESHOLD {
        quick_jack_cost(elapsed)
    } else {
        0.0
    }
}

/// The cost of a jack below `JACK_THRESHOLD`.
#[inline(always)]
fn quick_jack_cost(elapsed: f32) -> f32 {
    (1.0 / (JACK_THRESHOLD - elapsed) - 1.0 / JACK_THRESHOLD) * JACK_WEIGHT
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct State {
    combined_columns: [Foot; MAX_COLUMNS],
    where_the_feet_are: [i8; NUM_FEET],
    occupied_mask: u8,
    moved_mask: u8,
    holding_mask: u8,
}

const fn state_new() -> State {
    State {
        combined_columns: [Foot::None; MAX_COLUMNS],
        // ITGmania's default State zero-initializes this array even before any
        // foot is placed. That affects the first movement cost and path ties.
        where_the_feet_are: [0; NUM_FEET],
        occupied_mask: 0,
        moved_mask: 0,
        holding_mask: 0,
    }
}

#[derive(Clone, Copy)]
struct StateBase4 {
    combined_columns: [Foot; 4],
    where_the_feet_are: [i8; NUM_FEET],
    occupied_mask: u8,
    // Dense index among the arrangements a state can have, or `NO_ARRANGEMENT`
    // for keys that repeat a foot or name none.
    id: u8,
    spots: u32,
}

const NO_ARRANGEMENT: u8 = u8::MAX;

const START_BASE4: StateBase4 = StateBase4 {
    combined_columns: [Foot::None; 4],
    where_the_feet_are: [0; NUM_FEET],
    occupied_mask: 0,
    id: tap_row::START,
    spots: 0,
};

const SINGLE_STATE_COUNT: usize = 1 << 12;
// Covers the state bound of every row that places a foot.
const SINGLE_WORK_CAP: usize = 192;
// Layers of most double charts, whose first ones are too small to grow from.
const DOUBLE_WORK_CAP: usize = 512;
// Ways the unplaced feet can occupy the columns a row leaves open, by the number
// of open columns: each open column holds one of as many feet, or none.
const OPEN_COLUMN_STATES: [usize; SINGLE_COLS + 1] = [1, 2, 7, 34, 209];
const SINGLE_STATE_MASK: u32 = 0xff00_0fff;
const SINGLE_PRED_SHIFT: u32 = 12;
const SINGLE_PRED_MASK: u32 = 0x0fff;
// Compile-time, process-lifetime dance-single decode table. It is immutable and
// shared lock-free, has exactly 4,096 entries, never misses or evicts, performs
// no warmup/allocation/destruction work, and makes every lookup constant-time.
static STATE_BASE4: [StateBase4; SINGLE_STATE_COUNT] = {
    const EMPTY: StateBase4 = StateBase4 {
        combined_columns: [Foot::None; 4],
        where_the_feet_are: [INVALID_COLUMN; NUM_FEET],
        occupied_mask: 0,
        id: NO_ARRANGEMENT,
        spots: 0,
    };

    let mut table = [EMPTY; SINGLE_STATE_COUNT];
    let mut arrangements = 0;
    let mut key = 0usize;
    while key < SINGLE_STATE_COUNT {
        let mut entry = EMPTY;
        let mut column = 0usize;
        let mut valid = true;
        while column < 4 {
            let bits = (key >> (column * 3)) & 0b111;
            let foot = FOOT_FROM_KEY_BITS[bits];
            entry.combined_columns[column] = foot;
            valid &= foot as usize == bits;
            if foot as u8 != Foot::None as u8 {
                valid &= entry.where_the_feet_are[foot_idx(foot)] == INVALID_COLUMN;
                entry.where_the_feet_are[foot_idx(foot)] = column as i8;
                entry.occupied_mask |= 1u8 << column;
                entry.spots |= row_step::spot(foot_idx(foot), column);
            }
            column += 1;
        }
        if valid {
            entry.id = arrangements;
            arrangements += 1;
        }
        table[key] = entry;
        key += 1;
    }
    assert!(arrangements as usize == tap_row::ARRANGEMENTS);
    table
};

#[inline(always)]
fn state_from_key<const COLS: usize>(key: u32) -> State {
    if COLS == 4 {
        let base = STATE_BASE4[key as usize & (SINGLE_STATE_COUNT - 1)];
        let mut combined_columns = [Foot::None; MAX_COLUMNS];
        combined_columns[..4].copy_from_slice(&base.combined_columns);
        return State {
            combined_columns,
            where_the_feet_are: base.where_the_feet_are,
            occupied_mask: base.occupied_mask,
            moved_mask: ((key >> 24) & 0x0f) as u8,
            holding_mask: ((key >> 28) & 0x0f) as u8,
        };
    }
    if COLS == 8 {
        let lower = STATE_BASE4[key as usize & (SINGLE_STATE_COUNT - 1)];
        let upper = STATE_BASE4[(key as usize >> 12) & (SINGLE_STATE_COUNT - 1)];
        let mut combined_columns = [Foot::None; MAX_COLUMNS];
        combined_columns[..4].copy_from_slice(&lower.combined_columns);
        combined_columns[4..].copy_from_slice(&upper.combined_columns);
        let mut where_the_feet_are = lower.where_the_feet_are;
        let mut foot = 0;
        while foot < NUM_FEET {
            if upper.where_the_feet_are[foot] != INVALID_COLUMN {
                where_the_feet_are[foot] = upper.where_the_feet_are[foot] + 4;
            }
            foot += 1;
        }
        return State {
            combined_columns,
            where_the_feet_are,
            occupied_mask: lower.occupied_mask | upper.occupied_mask << 4,
            moved_mask: ((key >> 24) & 0x0f) as u8,
            holding_mask: ((key >> 28) & 0x0f) as u8,
        };
    }

    unreachable!("step parity supports only four or eight columns")
}

type FootPlacement = [Foot; MAX_COLUMNS];

#[derive(Debug, Clone)]
struct StepParityNode {
    state_key: u32,
    pred: u32,
}

type SingleParityNode = u32;

#[derive(Clone, Copy)]
struct LayerLink {
    cost: f32,
}

// --- Cost Calculations (free functions to avoid borrow issues) ---

fn calc_twisted_foot_cost(layout: &StageLayout, hit: [i8; NUM_FEET]) -> f32 {
    let lh = hit[1];
    let lt = hit[2];
    let rh = hit[3];
    let rt = hit[4];

    let left_pos = layout_avg_point(layout, lh, lt);
    let right_pos = layout_avg_point(layout, rh, rt);
    let crossed = right_pos.x < left_pos.x;

    let backward = |heel: i8, toe: i8| -> bool {
        heel != INVALID_COLUMN
            && toe != INVALID_COLUMN
            && layout.columns[toe as usize].y < layout.columns[heel as usize].y
    };

    if !crossed && (backward(rh, rt) || backward(lh, lt)) {
        TWISTED_FOOT_WEIGHT
    } else {
        0.0
    }
}

#[inline(always)]
fn feet_word8(key: u32) -> u32 {
    let lower = &STATE_BASE4[key as usize & (SINGLE_STATE_COUNT - 1)].where_the_feet_are;
    let upper = &STATE_BASE4[(key as usize >> 12) & (SINGLE_STATE_COUNT - 1)].where_the_feet_are;
    debug_assert!((1..NUM_FEET).all(|f| lower[f] == INVALID_COLUMN || upper[f] == INVALID_COLUMN));
    let lo = u32::from_le_bytes([
        lower[1].cast_unsigned(),
        lower[2].cast_unsigned(),
        lower[3].cast_unsigned(),
        lower[4].cast_unsigned(),
    ]);
    let hi = u32::from_le_bytes([
        upper[1].cast_unsigned(),
        upper[2].cast_unsigned(),
        upper[3].cast_unsigned(),
        upper[4].cast_unsigned(),
    ]);
    // Each valid foot appears in at most one half: `0..=3` in `lo` with `0xff` in `hi`,
    // `0..=3` in `hi` (becoming `4..=7` via `| 4`) with `0xff` in `lo`, or `0xff` in both.
    lo & (hi | 0x0404_0404)
}

#[inline(always)]
fn feet_from_key8(key: u32) -> [i8; NUM_FEET] {
    let [lh, lt, rh, rt] = feet_word8(key).to_le_bytes();
    [
        INVALID_COLUMN,
        lh.cast_signed(),
        lt.cast_signed(),
        rh.cast_signed(),
        rt.cast_signed(),
    ]
}

#[inline(always)]
fn feet_slots8(key: u32) -> [usize; 4] {
    #[inline(always)]
    const fn to_slot(b: u8) -> usize {
        // `0..=7` maps to `0..=7`; `0xff` (`INVALID_COLUMN`) maps to `7 + 1 = 8`.
        // Sum of `0..=7` and `0..=1` is statically bounded to `0..=8`.
        (b & 7) as usize + (b >> 7) as usize
    }
    let [lh, lt, rh, rt] = feet_word8(key).to_le_bytes();
    [to_slot(lh), to_slot(lt), to_slot(rh), to_slot(rt)]
}

#[inline(always)]
fn facing_and_spin8(layout: &StageLayout, key: u32) -> (f32, u8) {
    debug_assert_eq!(layout.cols as usize, MAX_COLUMNS);
    let [lh, mut lt, rh, mut rt] = feet_slots8(key);
    if lt == MAX_COLUMNS {
        lt = lh;
    }
    if rt == MAX_COLUMNS {
        rt = rh;
    }
    let left_idx = lh * PAIR_STRIDE + lt;
    let right_idx = rh * PAIR_STRIDE + rt;
    let heel_idx = lh * PAIR_STRIDE + rh;
    let toe_idx = lt * PAIR_STRIDE + rt;
    let heel_facing = layout.facing_x_penalty[heel_idx];
    let toe_facing = layout.facing_x_penalty[toe_idx];
    let left_facing = layout.facing_y_penalty[left_idx];
    let right_facing = layout.facing_y_penalty[right_idx];
    let facing = heel_facing + toe_facing + left_facing + right_facing;
    let left = layout.avg_points[left_idx];
    let right = layout.avg_points[right_idx];
    let spin = if right.x >= left.x {
        0
    } else if right.y < left.y {
        1
    } else if right.y > left.y {
        2
    } else {
        0
    };
    (facing, spin)
}

#[inline(always)]
fn occupied_mask_from_key8(key: u32) -> u8 {
    let lower = STATE_BASE4[key as usize & (SINGLE_STATE_COUNT - 1)].occupied_mask;
    let upper = STATE_BASE4[(key as usize >> 12) & (SINGLE_STATE_COUNT - 1)].occupied_mask;
    lower | upper << 4
}

#[inline(always)]
fn calc_facing_cost_feet(layout: &StageLayout, feet: &[i8; NUM_FEET]) -> f32 {
    let (lh, mut lt) = (feet[1], feet[2]);
    let (rh, mut rt) = (feet[3], feet[4]);

    if lt == INVALID_COLUMN {
        lt = lh;
    }
    if rt == INVALID_COLUMN {
        rt = rh;
    }

    let heel_facing = layout_facing_x(layout, lh, rh);
    let toe_facing = layout_facing_x(layout, lt, rt);
    let left_facing = layout_facing_y(layout, lh, lt);
    let right_facing = layout_facing_y(layout, rh, rt);
    heel_facing + toe_facing + left_facing + right_facing
}

fn calc_facing_cost(layout: &StageLayout, result: &State) -> f32 {
    calc_facing_cost_feet(layout, &result.where_the_feet_are)
}

#[inline(always)]
fn spin_class_feet(layout: &StageLayout, feet: &[i8; NUM_FEET], toe_fallback: bool) -> u8 {
    let (lh, mut lt) = (feet[1], feet[2]);
    let (rh, mut rt) = (feet[3], feet[4]);
    if toe_fallback {
        if lt == INVALID_COLUMN {
            lt = lh;
        }
        if rt == INVALID_COLUMN {
            rt = rh;
        }
    }
    let left = layout_avg_point(layout, lh, lt);
    let right = layout_avg_point(layout, rh, rt);
    if right.x >= left.x {
        0
    } else if right.y < left.y {
        1
    } else if right.y > left.y {
        2
    } else {
        0
    }
}

fn spin_class(layout: &StageLayout, state: &State, toe_fallback: bool) -> u8 {
    spin_class_feet(layout, &state.where_the_feet_are, toe_fallback)
}

#[inline(always)]
fn row_has_live_hold(row: &Row) -> bool {
    row.has_live_hold
}

// --- Generator ---

struct StepParityGenerator {
    layout: &'static StageLayout,
    placements: &'static row_step::PlacementTable,
    facing_cost4: Option<&'static [f32; SINGLE_STATE_COUNT]>,
    spin_class4: Option<&'static [u8; SINGLE_STATE_COUNT]>,
    single_table: Option<&'static single_row::SingleTable>,
    double_taps: Option<&'static tap_list::DoubleTaps>,
    tap_states: Option<&'static tap_row::TapStates>,
    tap_tech: &'static [u8],
    tap_table: Option<&'static tap_run::TapTable>,
    settle_table: Option<&'static tap_settle::SettleTable>,
    column_count: usize,
    // Backtracking leaves the chosen state of each row in the last `rows.len()`
    // words, for doubles too. See `chosen_keys`.
    single_nodes: Vec<SingleParityNode>,
    double_nodes: Vec<StepParityNode>,
    rows: Vec<Row>,
    prev_links: Vec<LayerLink>,
    next_links: Vec<LayerLink>,
    state_map: RowStateMap,
    // Row-build state shared by every row instead of 32 endpoint bytes per row.
    active_hold_ends: [f32; MAX_COLUMNS],
    // Upper bound of `active_hold_ends`, so rows past every hold skip the scan.
    last_hold_end: f32,
    // What sizes the node arena.
    wide_rows: WideRows,
}

fn parity_gen(cache: &'static LayoutCache, reserve_work: bool) -> StepParityGenerator {
    let column_count = layout_cols(&cache.layout);
    let facing_cost4 = (column_count == 4).then(|| facing_cost4(&cache.layout));
    let spin_class4 = (column_count == 4).then(|| spin_class4(&cache.layout));
    let tap_states = facing_cost4
        .zip(spin_class4)
        .map(|(facing, spin)| tap_row::tap_states(&cache.layout, facing, spin));
    let tap_table = tap_states.map(|states| tap_run::tap_table(&cache.layout, states));
    let settle_table = tap_states.and_then(tap_settle::settle_table);
    let single_table = facing_cost4.zip(spin_class4).map(|(facing, spin)| {
        single_row::single_table(&cache.layout, &cache.placements, facing, spin)
    });
    let work_cap = match column_count {
        _ if !reserve_work => 0,
        4 => SINGLE_WORK_CAP,
        _ => DOUBLE_WORK_CAP,
    };
    StepParityGenerator {
        column_count,
        layout: &cache.layout,
        placements: &cache.placements,
        facing_cost4,
        spin_class4,
        single_table,
        double_taps: cache.double_taps.as_deref(),
        tap_states,
        tap_tech: &cache.tap_tech,
        tap_table,
        settle_table,
        single_nodes: Vec::new(),
        double_nodes: Vec::new(),
        rows: Vec::new(),
        prev_links: Vec::with_capacity(work_cap),
        next_links: Vec::with_capacity(work_cap),
        state_map: row_map_new(),
        active_hold_ends: [HOLD_END_NONE; MAX_COLUMNS],
        last_hold_end: HOLD_END_NONE,
        wide_rows: WideRows::default(),
    }
}

#[inline(always)]
fn parity_reset(g: &mut StepParityGenerator, cols: usize) {
    g.column_count = cols;
    g.single_nodes.clear();
    g.double_nodes.clear();
    g.rows.clear();
    g.active_hold_ends.fill(HOLD_END_NONE);
    g.last_hold_end = HOLD_END_NONE;
    g.wide_rows = WideRows::default();
}

#[inline(always)]
fn parity_finish(g: &mut StepParityGenerator) -> bool {
    if g.rows.is_empty() {
        return false;
    }
    match g.column_count {
        4 => parity_finish_columns::<4>(g),
        8 => parity_finish_columns::<8>(g),
        _ => false,
    }
}

#[inline(always)]
fn parity_finish_columns<const COLS: usize>(g: &mut StepParityGenerator) -> bool {
    let Some(best) = parity_dp_rows::<COLS>(g) else {
        g.single_nodes.clear();
        return false;
    };
    parity_backtrack::<COLS>(g, best)
}

fn parity_analyze(
    g: &mut StepParityGenerator,
    notes: Vec<IntermediateNoteData>,
    cols: usize,
) -> bool {
    parity_reset(g, cols);
    parity_create_rows(g, notes);
    parity_reserve(g);
    parity_finish(g)
}

fn parity_reserve(g: &mut StepParityGenerator) {
    // The arenas are empty here, so replacing one skips copying old nodes.
    if g.column_count == 4 {
        // Taps that settle by state leave whole layers too.
        let settling = if g.settle_table.is_some() { 24 } else { 40 };
        let nodes = 1 + g.rows.len() + g.wide_rows.estimate_nodes(12, settling);
        if nodes > g.single_nodes.capacity() {
            g.single_nodes = Vec::with_capacity(nodes);
        }
    } else {
        let nodes = 1 + g.wide_rows.estimate_nodes(32, 48);
        if nodes > g.double_nodes.capacity() {
            g.double_nodes = Vec::with_capacity(nodes);
        }
    }
}

fn parity_create_rows(g: &mut StepParityGenerator, notes: Vec<IntermediateNoteData>) {
    let mut build = row_build_new();
    for note in notes {
        if note.note_type == TapNoteType::Mine {
            push_mine(g, &mut build, note.col, note.second, note.fake);
        }
        if note.fake || matches!(note.note_type, TapNoteType::Empty | TapNoteType::Mine) {
            continue;
        }
        let hold_end = if note.note_type == TapNoteType::HoldHead {
            note.beat + note.hold_length
        } else {
            HOLD_END_NONE
        };
        let counts_for_placement = note.note_type != TapNoteType::Lift;
        open_row(g, &mut build, note.second, note.beat);
        push_note(g, &mut build, note.col, hold_end, counts_for_placement);
    }
    close_row(g, &mut build);
}

#[inline(always)]
fn row_quantized(beat_raw: f32) -> (i32, f32) {
    let row_i32 = beat_to_note_row_f32(beat_raw);
    (row_i32, row_i32 as f32 / ROWS_PER_BEAT as f32)
}

// Rows are read as one word with a byte per column, zero where nothing is placed.
const BLANK_WORD: u64 = u64::from_ne_bytes([b'0'; MAX_COLUMNS]);
const TAP_WORD: u64 = 0x0101_0101_0101_0101;

#[inline(always)]
fn row_word<const LANES: usize>(row: &[u8; LANES]) -> u64 {
    let len = LANES.min(MAX_COLUMNS);
    let mut bytes = [b'0'; MAX_COLUMNS];
    bytes[..len].copy_from_slice(&row[..len]);
    u64::from_le_bytes(bytes) ^ BLANK_WORD
}

#[inline(always)]
const fn is_tap_word(word: u64) -> bool {
    word & !TAP_WORD == 0
}

/// The columns of a word whose bytes are all zero or one.
#[inline(always)]
const fn tap_columns(word: u64) -> u8 {
    (word.wrapping_mul(0x0102_0408_1020_4080) >> 56) as u8
}

/// The columns of a word's nonzero bytes.
#[inline(always)]
const fn word_columns(word: u64) -> u8 {
    tap_columns((((word & 0x7f7f_7f7f_7f7f_7f7f) + 0x7f7f_7f7f_7f7f_7f7f) | word) >> 7 & TAP_WORD)
}

// Room for the holds of charts that follow one with few.
const MIN_HOLD_ENDS: usize = 128;

/// Lists the end beat of every hold head in row and column order, or
/// `HOLD_END_NONE` for heads that never end.
fn fill_hold_ends<const LANES: usize>(
    rows: &[[u8; LANES]],
    row_to_beat: &[f32],
    out: &mut Vec<f32>,
) {
    out.clear();
    if out.capacity() == 0 {
        let notes = rows.as_flattened().iter();
        let heads = notes.filter(|&&ch| matches!(ch, b'2' | b'4')).count();
        out.reserve_exact(heads.max(MIN_HOLD_ENDS));
    }
    let mut open = 0u8;
    let mut heads = [(0usize, 0i32, 0.0f32); MAX_COLUMNS];

    let mut idx = 0usize;
    if LANES == 4 {
        while idx + 4 <= rows.len() {
            let p = rows[idx..idx + 4].as_flattened();
            let w01 = u64::from_le_bytes(p[0..8].try_into().unwrap()) ^ BLANK_WORD;
            let w23 = u64::from_le_bytes(p[8..16].try_into().unwrap()) ^ BLANK_WORD;
            let any = w01 | w23;
            if is_tap_word(any) {
                if open != 0 && any != 0 {
                    let collapsed = (any | (any >> 32)) & 0xffff_ffff;
                    open &= !tap_columns(collapsed);
                }
                idx += 4;
                continue;
            }
            for sub in 0..4 {
                let r_idx = idx + sub;
                let row = &rows[r_idx];
                let word = row_word(row);
                if is_tap_word(word) {
                    open &= !tap_columns(word);
                    continue;
                }
                let (row_i32, beat) = row_quantized(row_to_beat[r_idx]);
                let mut mask = word_columns(word);
                while mask != 0 {
                    let c = mask.trailing_zeros() as usize;
                    let bit = 1u8 << c;
                    mask &= mask - 1;
                    match row[c] {
                        b'1' | b'L' | b'M' | b'F' => open &= !bit,
                        b'2' | b'4' => {
                            open |= bit;
                            heads[c] = (out.len(), row_i32, beat);
                            out.push(HOLD_END_NONE);
                        }
                        b'3' if open & bit != 0 => {
                            let (head, start_row, start_beat) = heads[c];
                            let len = (row_i32 - start_row) as f32 / ROWS_PER_BEAT as f32;
                            out[head] = start_beat + len;
                            open &= !bit;
                        }
                        _ => {}
                    }
                }
            }
            idx += 4;
        }
    }

    for (off, row) in rows[idx..].iter().enumerate() {
        let r_idx = idx + off;
        let word = row_word(row);
        if is_tap_word(word) {
            open &= !tap_columns(word);
            continue;
        }
        let (row_i32, beat) = row_quantized(row_to_beat[r_idx]);
        let mut mask = word_columns(word);
        while mask != 0 {
            let c = mask.trailing_zeros() as usize;
            let bit = 1u8 << c;
            mask &= mask - 1;
            match row[c] {
                b'1' | b'L' | b'M' | b'F' => open &= !bit,
                b'2' | b'4' => {
                    open |= bit;
                    heads[c] = (out.len(), row_i32, beat);
                    out.push(HOLD_END_NONE);
                }
                b'3' if open & bit != 0 => {
                    let (head, start_row, start_beat) = heads[c];
                    let len = (row_i32 - start_row) as f32 / ROWS_PER_BEAT as f32;
                    out[head] = start_beat + len;
                    open &= !bit;
                }
                _ => {}
            }
        }
    }
}

// How many rows are read together, and appended together if all are taps.
const ROW_BLOCK: usize = 16;
// Blocks with fewer filled rows than this get their seconds one row at a time.
const MIN_TIMED_ROWS: u32 = 4;
// Below this beat, note rows survive the way to beats and back.
const MAX_TIMED_BEAT: f32 = 65_536.0;

/// Whether the beats ascend within the range `row_quantized` can do side by side.
#[inline(always)]
fn can_time_block(beats: &[f32]) -> bool {
    let (Some(&first), Some(&last)) = (beats.first(), beats.last()) else {
        return false;
    };
    let ascending = |pair: (&f32, &f32)| pair.0 <= pair.1;
    first >= 0.0
        && last < MAX_TIMED_BEAT
        && beats
            .iter()
            .zip(&beats[1..])
            .fold(true, |all, pair| all & ascending(pair))
}

/// The words of a block of rows, with quantized beats and seconds for those filled.
struct RowBlock {
    words: [u64; ROW_BLOCK],
    // A bit for each row that is not blank.
    filled: u32,
    is_taps: bool,
    rows: [i32; ROW_BLOCK],
    beats: [f32; ROW_BLOCK],
    seconds: [f32; ROW_BLOCK],
}

const fn row_block_new() -> RowBlock {
    RowBlock {
        words: [0; ROW_BLOCK],
        filled: 0,
        is_taps: true,
        rows: [0; ROW_BLOCK],
        beats: [0.0; ROW_BLOCK],
        seconds: [0.0; ROW_BLOCK],
    }
}

/// The lowest bit of a mask that is not empty, which it is taken out of.
#[inline(always)]
const fn take_row(filled: &mut u32) -> usize {
    let index = filled.trailing_zeros() as usize % ROW_BLOCK;
    *filled &= *filled - 1;
    index
}

impl RowBlock {
    #[inline(always)]
    fn read<const LANES: usize>(&mut self, rows: &[[u8; LANES]]) {
        #[cfg(all(
            any(target_arch = "x86", target_arch = "x86_64"),
            target_feature = "sse2"
        ))]
        if LANES == 4 && rows.len() == ROW_BLOCK {
            #[cfg(target_arch = "x86")]
            use std::arch::x86 as simd;
            #[cfg(target_arch = "x86_64")]
            use std::arch::x86_64 as simd;
            // SAFETY: SSE2 is enabled; `LANES == 4 && rows.len() == 16` gives 64 readable bytes,
            // and `self.words` holds 16 `u64`s (128 bytes).
            unsafe {
                let src = rows.as_ptr().cast::<u8>();
                let b0 = simd::_mm_set1_epi8(b'0'.cast_signed());
                let zero = simd::_mm_setzero_si128();
                let x0 = simd::_mm_xor_si128(simd::_mm_loadu_si128(src.cast()), b0);
                let x1 = simd::_mm_xor_si128(simd::_mm_loadu_si128(src.add(16).cast()), b0);
                let x2 = simd::_mm_xor_si128(simd::_mm_loadu_si128(src.add(32).cast()), b0);
                let x3 = simd::_mm_xor_si128(simd::_mm_loadu_si128(src.add(48).cast()), b0);

                let m0 = (!simd::_mm_movemask_ps(simd::_mm_castsi128_ps(simd::_mm_cmpeq_epi32(
                    x0, zero,
                )))
                .cast_unsigned())
                    & 0xf;
                let m1 = (!simd::_mm_movemask_ps(simd::_mm_castsi128_ps(simd::_mm_cmpeq_epi32(
                    x1, zero,
                )))
                .cast_unsigned())
                    & 0xf;
                let m2 = (!simd::_mm_movemask_ps(simd::_mm_castsi128_ps(simd::_mm_cmpeq_epi32(
                    x2, zero,
                )))
                .cast_unsigned())
                    & 0xf;
                let m3 = (!simd::_mm_movemask_ps(simd::_mm_castsi128_ps(simd::_mm_cmpeq_epi32(
                    x3, zero,
                )))
                .cast_unsigned())
                    & 0xf;
                let filled = m0 | (m1 << 4) | (m2 << 8) | (m3 << 12);
                self.filled = filled;
                if filled == 0 {
                    self.is_taps = true;
                    return;
                }
                let any = simd::_mm_or_si128(simd::_mm_or_si128(x0, x1), simd::_mm_or_si128(x2, x3));
                let non_tap = simd::_mm_andnot_si128(simd::_mm_set1_epi8(1), any);
                self.is_taps = simd::_mm_movemask_epi8(simd::_mm_cmpeq_epi8(non_tap, zero)) == 0xffff;

                let dst = self.words.as_mut_ptr();
                simd::_mm_storeu_si128(dst.cast(), simd::_mm_unpacklo_epi32(x0, zero));
                simd::_mm_storeu_si128(dst.add(2).cast(), simd::_mm_unpackhi_epi32(x0, zero));
                simd::_mm_storeu_si128(dst.add(4).cast(), simd::_mm_unpacklo_epi32(x1, zero));
                simd::_mm_storeu_si128(dst.add(6).cast(), simd::_mm_unpackhi_epi32(x1, zero));
                simd::_mm_storeu_si128(dst.add(8).cast(), simd::_mm_unpacklo_epi32(x2, zero));
                simd::_mm_storeu_si128(dst.add(10).cast(), simd::_mm_unpackhi_epi32(x2, zero));
                simd::_mm_storeu_si128(dst.add(12).cast(), simd::_mm_unpacklo_epi32(x3, zero));
                simd::_mm_storeu_si128(dst.add(14).cast(), simd::_mm_unpackhi_epi32(x3, zero));
                return;
            }
        }
        let mut filled = 0;
        let mut any = 0;
        for (index, (word, row)) in self.words.iter_mut().zip(rows).enumerate() {
            *word = row_word(row);
            any |= *word;
            filled |= u32::from(*word != 0) << index;
        }
        self.filled = filled;
        self.is_taps = is_tap_word(any);
    }

    /// Does what `time_row` does for all filled rows together, unless there are too few
    /// for that to pay or the beats do not ascend. Returns whether it did.
    #[inline(always)]
    fn time_all(&mut self, cursor: &mut BeatTimeCursorF32<'_>, beats: &[f32]) -> bool {
        if self.filled.count_ones() < MIN_TIMED_ROWS || !can_time_block(beats) {
            return false;
        }
        #[cfg(all(
            any(target_arch = "x86", target_arch = "x86_64"),
            target_feature = "sse2"
        ))]
        if beats.len() == ROW_BLOCK {
            #[cfg(target_arch = "x86")]
            use std::arch::x86 as simd;
            #[cfg(target_arch = "x86_64")]
            use std::arch::x86_64 as simd;
            // SAFETY: SSE2 is enabled; `beats`, `self.rows`, and `self.beats` each hold 16 elements.
            // `can_time_block` guarantees `0.0 <= beat < 65_536.0`, so `beat * 48.0 < 2^22`
            // and `_mm_cvtps_epi32` matches `lrint_small` bit-for-bit under IEEE round-to-even.
            unsafe {
                let scale = simd::_mm_set1_ps(ROWS_PER_BEAT as f32);
                let src = beats.as_ptr();
                let dst_r = self.rows.as_mut_ptr();
                let dst_b = self.beats.as_mut_ptr();
                for off in [0usize, 4, 8, 12] {
                    let b = simd::_mm_loadu_ps(src.add(off));
                    let r = simd::_mm_cvtps_epi32(simd::_mm_mul_ps(b, scale));
                    simd::_mm_storeu_si128(dst_r.add(off).cast(), r);
                    let qb = simd::_mm_div_ps(simd::_mm_cvtepi32_ps(r), scale);
                    simd::_mm_storeu_ps(dst_b.add(off), qb);
                }
            }
            let is_blank = |index: usize| self.filled >> index & 1 == 0;
            cursor.times_for_rows_with_beats(&self.rows, &self.beats, &mut self.seconds, is_blank);
            return true;
        }
        for (row, &beat) in self.rows.iter_mut().zip(beats) {
            *row = crate::math::lrint_small(beat * ROWS_PER_BEAT as f32);
        }
        for (beat, &row) in self.beats.iter_mut().zip(&self.rows) {
            *beat = row as f32 / ROWS_PER_BEAT as f32;
        }
        let is_blank = |index: usize| self.filled >> index & 1 == 0;
        let len = beats.len();
        cursor.times_for_rows_with_beats(
            &self.rows[..len],
            &self.beats[..len],
            &mut self.seconds[..len],
            is_blank,
        );
        true
    }

    /// Quantizes the beat of a row and finds its second.
    #[inline(always)]
    fn time_row(&mut self, cursor: &mut BeatTimeCursorF32<'_>, index: usize, beat: f32) {
        let (row, beat) = row_quantized(beat);
        self.rows[index] = row;
        self.beats[index] = beat;
        self.seconds[index] = cursor.time_for_row(row, beat) as f32;
    }

    /// Appends a row for each that is filled in a block of taps. Returns whether each
    /// is at a valid second other than that of the row before, `last_second` for the
    /// first.
    #[inline(always)]
    fn extend_taps(
        &self,
        out: &mut Vec<Row>,
        wide_rows: &mut WideRows,
        last_second: &mut f32,
    ) -> bool {
        let mut filled = self.filled;
        let len = filled.count_ones() as usize;
        let (mut before, mut opens, mut wide) = (*last_second, true, 0);
        out.reserve(len);
        // Written as a loop to keep all that changes in registers.
        for row in &mut out.spare_capacity_mut()[..len] {
            let index = take_row(&mut filled);
            let second = self.seconds[index];
            opens &= second != before && second != CLM_SECOND_INVALID;
            before = second;
            let row = row.write(tap_row(self.words[index], second, self.beats[index]));
            wide = wide << 1 | u32::from(row.note_count != 1);
        }
        // SAFETY: The loop wrote the next `len` rows.
        unsafe { out.set_len(out.len() + len) };
        *last_second = before;
        wide_rows.count_block(wide, len);
        opens
    }
}

/// Builds the rows of a chart with one constant tempo and nothing but taps, or
/// clears them and returns false for any other note.
fn parity_create_tap_rows_fixed<const LANES: usize>(
    g: &mut StepParityGenerator,
    rows: &[[u8; LANES]],
    row_to_beat: &[f32],
    timing: &TimingData,
) -> bool {
    let mut cursor = BeatTimeCursorF32::new(timing);
    let mut block = row_block_new();
    let row_to_beat = &row_to_beat[..rows.len()];
    for (rows, beats) in rows.chunks(ROW_BLOCK).zip(row_to_beat.chunks(ROW_BLOCK)) {
        block.read(rows);
        if !block.is_taps {
            g.rows.clear();
            g.wide_rows = WideRows::default();
            return false;
        }
        if block.time_all(&mut cursor, beats) {
            block.extend_taps(&mut g.rows, &mut g.wide_rows, &mut 0.0);
            continue;
        }
        let mut filled = block.filled;
        while filled != 0 {
            let at = take_row(&mut filled);
            block.time_row(&mut cursor, at, beats[at]);
            let row = tap_row(block.words[at], block.seconds[at], block.beats[at]);
            g.wide_rows.count(row.note_count != 1);
            g.rows.push(row);
        }
    }
    true
}

/// Appends a block of taps whose rows open a row each, if closing the rows before
/// them changes nothing. Returns whether it did. The beats must ascend.
#[inline(always)]
fn push_tap_block(g: &mut StepParityGenerator, build: &mut RowBuild, block: &RowBlock) -> bool {
    let (len, wide_rows) = (g.rows.len(), g.wide_rows);
    let Some(open) = g.rows.last() else {
        return false;
    };
    let has_mines = build.mine_mask | build.mine_i32_mask | build.fake_mine_mask != 0;
    let in_hold = build.has_hold_ends || g.last_hold_end >= open.beat.min(block.beats[0]);
    if has_mines || in_hold || build.last_second == CLM_SECOND_INVALID {
        return false;
    }
    let mut last_second = build.last_second;
    let opens = block.extend_taps(&mut g.rows, &mut g.wide_rows, &mut last_second);
    if opens {
        build.last_second = last_second;
    } else {
        g.rows.truncate(len);
        g.wide_rows = wide_rows;
    }
    opens
}

/// Builds the rows of any chart. Every hold head takes the next of `hold_ends`,
/// and is ignored without one.
fn parity_create_timed_rows<const LANES: usize>(
    g: &mut StepParityGenerator,
    hold_ends: &[f32],
    rows: &[[u8; LANES]],
    row_to_beat: &[f32],
    timing: &TimingData,
) {
    let mut build = row_build_new();
    let mut hold_ends = hold_ends.iter();
    let has_fakes = !timing_fakes(timing).is_empty();
    let mut time_cursor = BeatTimeCursorF32::new(timing);
    let mut fake_cursor = FakeRowCursor::new(timing);
    let mut block = row_block_new();
    let row_to_beat = &row_to_beat[..rows.len()];

    for (rows, beats) in rows.chunks(ROW_BLOCK).zip(row_to_beat.chunks(ROW_BLOCK)) {
        block.read(rows);
        let is_timed = block.time_all(&mut time_cursor, beats);
        if is_timed && block.is_taps && !has_fakes && push_tap_block(g, &mut build, &block) {
            continue;
        }
        let mut filled = block.filled;
        while filled != 0 {
            let at = take_row(&mut filled);
            if !is_timed {
                block.time_row(&mut time_cursor, at, beats[at]);
            }
            let is_fake = has_fakes && fake_cursor.is_fake(block.rows[at]);
            let (word, time) = (block.words[at], (block.seconds[at], block.beats[at]));
            push_row(
                g,
                &mut build,
                &rows[at],
                word,
                &mut hold_ends,
                time,
                is_fake,
            );
        }
    }
    close_row(g, &mut build);
}

/// Adds the notes of one row of text.
#[inline(always)]
fn push_row<const LANES: usize>(
    g: &mut StepParityGenerator,
    build: &mut RowBuild,
    row: &[u8; LANES],
    word: u64,
    hold_ends: &mut std::slice::Iter<'_, f32>,
    (second, beat): (f32, f32),
    row_fake: bool,
) {
    if is_tap_word(word) {
        if !row_fake {
            push_taps(g, build, word, second, beat);
        }
        return;
    }
    let mut mask = word_columns(word);
    while mask != 0 {
        let c = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        let hold_end = match row[c] {
            b'1' | b'L' => HOLD_END_NONE,
            b'2' | b'4' => match hold_ends.next() {
                Some(&end) if end != HOLD_END_NONE => end,
                _ => continue,
            },
            b'M' => {
                push_mine(g, build, c, second, row_fake);
                continue;
            }
            _ => continue,
        };
        if !row_fake {
            open_row(g, build, second, beat);
            push_note(g, build, c, hold_end, row[c] != b'L');
        }
    }
}

fn rows_have_holds<const LANES: usize>(rows: &[[u8; LANES]], cols: usize) -> bool {
    let copy_len = cols.min(LANES);
    let has_hold = |row: &[u8; LANES]| {
        row.iter()
            .take(copy_len)
            .any(|&ch| matches!(ch, b'2' | b'4'))
    };
    if copy_len == LANES {
        // Eight supported rows span at most 64 bytes. Preserve the cheap early
        // exit for holds near the chart's start before entering the bulk scan.
        let (head, tail) = rows.split_at(rows.len().min(8));
        return head.iter().any(has_hold)
            || crate::scan::find_any(tail.as_flattened(), *b"24").is_some();
    }
    rows.iter().any(has_hold)
}
fn parity_analyze_sparse<const LANES: usize>(
    g: &mut StepParityGenerator,
    hold_ends: &mut Vec<f32>,
    rows: &[[u8; LANES]],
    row_to_beat: &[f32],
    timing: &TimingData,
    has_holds: bool,
) -> bool {
    parity_reset(g, LANES);
    if g.rows.capacity() < rows.len() {
        // Counting in `u32`, as wide as a row, keeps this loop dense when vectorized.
        let is_filled = |row: &[u8; LANES]| u32::from(*row != [b'0'; LANES]);
        let filled = rows.iter().map(is_filled).sum::<u32>();
        g.rows.reserve(filled as usize);
    }
    let is_fixed = if has_holds {
        fill_hold_ends(rows, row_to_beat, hold_ends);
        false
    } else {
        hold_ends.clear();
        fixed_timing_parts(timing).is_some() && timing_fakes(timing).is_empty()
    };
    if !is_fixed || !parity_create_tap_rows_fixed(g, rows, row_to_beat, timing) {
        parity_create_timed_rows(g, hold_ends, rows, row_to_beat, timing);
    }
    parity_reserve(g);
    parity_finish(g)
}

// --- Row building ---

/// State carried between notes. The open row, still taking notes at
/// `last_second`, is the last of `StepParityGenerator::rows`.
struct RowBuild {
    last_second: f32,
    // Hold ends by column for heads in the open row.
    hold_ends: [f32; MAX_COLUMNS],
    has_hold_ends: bool,
    // Mines the next row takes over.
    mine_mask: u8,
    mine_i32_mask: u8,
    fake_mine_mask: u8,
}

const fn row_build_new() -> RowBuild {
    RowBuild {
        last_second: CLM_SECOND_INVALID,
        hold_ends: [HOLD_END_NONE; MAX_COLUMNS],
        has_hold_ends: false,
        mine_mask: 0,
        mine_i32_mask: 0,
        fake_mine_mask: 0,
    }
}

const fn tap_row(word: u64, second: f32, beat: f32) -> Row {
    let mask = tap_columns(word);
    let mut row = row_new();
    row.second = second;
    row.beat = beat;
    row.note_count = (word.wrapping_mul(TAP_WORD) >> 56) as u8;
    row.note_mask = mask;
    row.tech_mask = mask;
    row
}

/// Opens a row unless one is open at the same second.
#[inline(always)]
fn open_row(g: &mut StepParityGenerator, build: &mut RowBuild, second: f32, beat: f32) {
    if build.last_second != second {
        start_row(g, build, tap_row(0, second, beat));
    }
}

#[inline(always)]
fn start_row(g: &mut StepParityGenerator, build: &mut RowBuild, mut row: Row) {
    close_row(g, build);
    build.last_second = row.second;
    row.mine_mask = std::mem::take(&mut build.mine_mask);
    row.mine_i32_mask = std::mem::take(&mut build.mine_i32_mask);
    row.fake_mine_mask = std::mem::take(&mut build.fake_mine_mask);
    // Rows that open without their notes are about to get a hold head.
    let has_mines = row.mine_mask | row.fake_mine_mask != 0;
    let in_hold = g.last_hold_end >= row.beat;
    g.wide_rows
        .count((row.note_count != 1) | has_mines | in_hold);
    g.rows.push(row);
}

#[inline(always)]
fn push_taps(g: &mut StepParityGenerator, build: &mut RowBuild, word: u64, second: f32, beat: f32) {
    if build.last_second != second {
        start_row(g, build, tap_row(word, second, beat));
        return;
    }
    let mut mask = tap_columns(word);
    while mask != 0 {
        push_note(
            g,
            build,
            mask.trailing_zeros() as usize,
            HOLD_END_NONE,
            true,
        );
        mask &= mask - 1;
    }
}

/// Adds a note to the open row.
#[inline(always)]
fn push_note(
    g: &mut StepParityGenerator,
    build: &mut RowBuild,
    col: usize,
    hold_end: f32,
    counts_for_placement: bool,
) {
    // No row is open yet if the first notes fall on the invalid second.
    let Some(row) = g.rows.last_mut() else {
        return;
    };
    let bit = 1u8 << col;
    // ITGmania stores one note per column in a parity row, so warp-collapsed
    // same-column notes contribute one note count, not one count per event.
    row.note_count += u8::from(row.tech_mask & bit == 0);
    row.tech_mask |= bit;
    if counts_for_placement {
        row.note_mask |= bit;
    }
    if hold_end != HOLD_END_NONE {
        build.hold_ends[col] = hold_end;
        build.has_hold_ends = true;
    }
}

/// Adds a mine to the open row if it shares its second, else to the next row.
/// `ITGmania` also passes mines on to the next row while the first row is open.
fn push_mine(
    g: &mut StepParityGenerator,
    build: &mut RowBuild,
    col: usize,
    second: f32,
    fake: bool,
) {
    let has_closed_rows = g.rows.len() > 1;
    let (mines, mines_i32, fakes) = match g.rows.last_mut() {
        Some(row) if second == build.last_second && has_closed_rows => (
            &mut row.mine_mask,
            &mut row.mine_i32_mask,
            &mut row.fake_mine_mask,
        ),
        _ => (
            &mut build.mine_mask,
            &mut build.mine_i32_mask,
            &mut build.fake_mine_mask,
        ),
    };
    let set = |mask: &mut u8, on: bool| *mask = *mask & !(1 << col) | u8::from(on) << col;
    if fake {
        set(fakes, second != 0.0);
    } else {
        set(mines, second != 0.0);
        set(mines_i32, second as i32 != 0);
    }
}

/// Settles the holds of the open row, or drops it if it has no valid second.
#[inline(always)]
fn close_row(g: &mut StepParityGenerator, build: &mut RowBuild) {
    if build.last_second == CLM_SECOND_INVALID {
        g.rows.pop();
    } else if let Some(row) = g.rows.last_mut()
        && (build.has_hold_ends || g.last_hold_end >= row.beat)
    {
        for c in 0..g.column_count.min(MAX_COLUMNS) {
            let previous_end = g.active_hold_ends[c];
            let next_end = build.hold_ends[c];
            if previous_end >= row.beat && next_end < 0.0 {
                row.hold_mask |= 1u8 << c;
                row.has_live_hold |= previous_end > row.beat;
            }
            if next_end >= 0.0 {
                g.active_hold_ends[c] = next_end;
                g.last_hold_end = g.last_hold_end.max(next_end);
            }
        }
    }
    if build.has_hold_ends {
        build.hold_ends.fill(HOLD_END_NONE);
        build.has_hold_ends = false;
    }
}

#[inline(always)]
fn parity_node_len<const COLS: usize>(g: &StepParityGenerator) -> usize {
    if COLS == 4 {
        g.single_nodes.len()
    } else {
        g.double_nodes.len()
    }
}

#[inline(always)]
fn parity_add_node<const COLS: usize>(g: &mut StepParityGenerator, state_key: u32) -> usize {
    if COLS == 4 {
        let idx = g.single_nodes.len();
        debug_assert_eq!(state_key & !SINGLE_STATE_MASK, 0);
        g.single_nodes.push(state_key);
        idx
    } else {
        let idx = g.double_nodes.len();
        g.double_nodes.push(StepParityNode {
            state_key,
            pred: u32::MAX,
        });
        idx
    }
}

#[inline(always)]
fn parity_state_key<const COLS: usize>(g: &StepParityGenerator, id: usize) -> u32 {
    if COLS == 4 {
        g.single_nodes[id]
    } else {
        g.double_nodes[id].state_key
    }
}

#[inline(always)]
fn parity_set_pred<const COLS: usize>(g: &mut StepParityGenerator, id: usize, pred: u32) {
    if COLS == 4 {
        debug_assert!(id > pred as usize);
        let delta = id - pred as usize;
        debug_assert!(delta <= SINGLE_PRED_MASK as usize);
        g.single_nodes[id] =
            (g.single_nodes[id] & SINGLE_STATE_MASK) | (delta as u32) << SINGLE_PRED_SHIFT;
    } else {
        g.double_nodes[id].pred = pred;
    }
}

// Bounds the distinct dance-single states after a row. Each placement fixes the
// active columns, and a held foot differs only in whether it had to move there.
const fn single_layer_bound(active_mask: u8, hold_mask: u8, perm_count: usize) -> usize {
    let open = SINGLE_COLS - (active_mask & 0x0f).count_ones() as usize;
    (perm_count * OPEN_COLUMN_STATES[open]) << (hold_mask & 0x0f).count_ones()
}

// Dynamic-programming transitions stay together to preserve the allocation-free
// row loop and make state updates auditable. Dispatching AVX2 once per chart
// eliminates per-row/per-run feature detection and SSE/AVX transition overhead.
#[allow(clippy::too_many_lines)]
#[inline(never)]
fn parity_dp_rows_in<const COLS: usize, const WIDE: bool>(
    g: &mut StepParityGenerator,
) -> Option<usize> {
    debug_assert_eq!(g.column_count, COLS);
    if COLS != 4 {
        // Runs of taps keep a word where backtracking stores the key of a row.
        g.single_nodes.resize(g.rows.len(), 0);
    }
    let start_id = parity_add_node::<COLS>(g, 0);
    let mut prev_start = start_id;
    g.prev_links.clear();
    g.prev_links.push(LayerLink { cost: 0.0 });
    g.next_links.clear();

    let mut prev_second = g.rows.first().map_or(-1.0, |r| r.second - 1.0);
    let mut steps = row_step::RowSteps::default();
    let mut singles = single_row::SingleRows::default();
    let mut i = 0;

    while i < g.rows.len() {
        let row = g.rows[i];
        let elapsed = row.second - prev_second;
        let taps = if COLS == 4 {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            if WIDE {
                // SAFETY: caller detected AVX2 when `WIDE` is true.
                unsafe { tap_row::solve_taps_wide(g, i, prev_start, elapsed) }
            } else {
                tap_row::solve_taps_baseline(g, i, prev_start, elapsed)
            }
            #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
            tap_row::solve_taps_baseline(g, i, prev_start, elapsed)
        } else {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            if WIDE {
                // SAFETY: caller detected AVX2 when `WIDE` is true.
                unsafe { tap_list::solve_taps_wide(g, i, prev_start) }
            } else {
                tap_list::solve_taps_with::<lanes::Baseline>(g, i, prev_start)
            }
            #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
            tap_list::solve_taps_with::<lanes::Baseline>(g, i, prev_start)
        };
        if let Some((solved, start)) = taps {
            (i, prev_start) = (solved, start);
            prev_second = g.rows[i - 1].second;
            continue;
        }
        prev_second = row.second;
        let prev_row_has_live_hold = i > 0 && row_has_live_hold(&g.rows[i - 1]);

        let row_ctx = row_cost_ctx(&row, g.layout);
        let placements = g.placements.for_row(&row);
        let estimate = g.prev_links.len().saturating_mul(placements.len());
        let layer_estimate = if COLS == 4 {
            let bound = single_layer_bound(row_ctx.active_mask, row.hold_mask, placements.len());
            estimate.min(bound)
        } else {
            estimate
        };
        let next_start = parity_node_len::<COLS>(g);
        g.next_links.clear();
        g.next_links.reserve(layer_estimate);

        let solved = COLS == 4 && {
            let step = single_row::Step {
                row: &row,
                prev_start,
                is_start: prev_start == start_id,
                elapsed,
                after_live_hold: prev_row_has_live_hold,
            };
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            if WIDE {
                // SAFETY: caller detected AVX2 when `WIDE` is true.
                unsafe { single_row::solve_row_wide(g, &mut singles, step) }
            } else {
                single_row::solve_row_baseline(g, &mut singles, step)
            }
            #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
            single_row::solve_row_baseline(g, &mut singles, step)
        };
        if !solved {
            row_map_reset::<COLS, true>(&mut g.state_map, layer_estimate);
            let solve = if row_ctx.has_hold || row_ctx.mine_mask != 0 {
                row_step::solve_row::<COLS, false>
            } else {
                row_step::solve_row::<COLS, true>
            };
            solve(
                g,
                &mut steps,
                placements,
                prev_start,
                start_id,
                next_start,
                &row,
                row_ctx,
                elapsed,
                prev_row_has_live_hold,
            );
        }

        if COLS == 4 {
            assert!(
                g.prev_links.len() + g.next_links.len() < tap_settle::SETTLE_EXIT as usize,
                "single-panel layer pair exceeded packed predecessor domain"
            );
            debug_assert_eq!(parity_node_len::<COLS>(g) - next_start, g.next_links.len());
        }
        prev_start = next_start;
        std::mem::swap(&mut g.prev_links, &mut g.next_links);
        i += 1;
    }

    g.prev_links
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| a.cost.total_cmp(&b.cost))
        .map(|(index, _)| prev_start + index)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
fn parity_dp_rows<const COLS: usize>(g: &mut StepParityGenerator) -> Option<usize> {
    if is_x86_feature_detected!("avx2") {
        return parity_dp_rows_in::<COLS, true>(g);
    }
    parity_dp_rows_in::<COLS, false>(g)
}

#[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
fn parity_dp_rows<const COLS: usize>(g: &mut StepParityGenerator) -> Option<usize> {
    parity_dp_rows_in::<COLS, false>(g)
}

fn parity_backtrack<const COLS: usize>(g: &mut StepParityGenerator, mut cur: usize) -> bool {
    // Every solved row left at least one word in the single arena. Counted from
    // the end, a row's key therefore lands at or past its own layer, which has
    // been read by then, and never on the layers still to be read. For doubles that
    // arena has just one word per row.
    let mut write = g.rows.len();
    let keys_at = g.single_nodes.len() - write;
    while write > 0 {
        if COLS == 4
            && let Some(table) = g.tap_table
            && let delta = (g.single_nodes[cur] >> SINGLE_PRED_SHIFT) & SINGLE_PRED_MASK
            && delta >= tap_settle::SETTLE_EXIT
        {
            (write, cur) = if delta >= tap_run::RUN_EXIT {
                tap_run::backtrack_run(g, table, keys_at, cur, write)
            } else {
                tap_settle::backtrack_settled(g, keys_at, cur, write)
            };
            continue;
        }
        if COLS != 4
            && let pred = g.double_nodes[cur].pred
            && pred >= tap_list::TAPS_EXIT
            && pred != u32::MAX
        {
            (write, cur) = tap_list::backtrack_taps(g, cur, write);
            continue;
        }
        write -= 1;
        let (key, prev) = if COLS == 4 {
            let node = g.single_nodes[cur];
            let delta = (node >> SINGLE_PRED_SHIFT) & SINGLE_PRED_MASK;
            let prev = if delta == 0 {
                u32::MAX
            } else {
                cur as u32 - delta
            };
            (node & SINGLE_STATE_MASK, prev)
        } else {
            let node = &g.double_nodes[cur];
            (node.state_key, node.pred)
        };
        g.single_nodes[keys_at + write] = key;
        if prev == u32::MAX {
            g.single_nodes.clear();
            return false;
        }
        cur = prev as usize;
    }

    let ok = cur == 0;
    if !ok {
        g.single_nodes.clear();
    }
    ok
}

/// Packed states of a solved chart by row, or nothing if solving failed. They are
/// decoded only at the columns classification reads.
fn chosen_keys(g: &StepParityGenerator) -> &[u32] {
    let start = g.single_nodes.len().checked_sub(g.rows.len());
    start.map_or(&[], |start| &g.single_nodes[start..])
}

// --- Permutation ---

fn permute_row<F: FnMut(FootPlacement)>(
    layout: &StageLayout,
    mask: u8,
    cols: &mut FootPlacement,
    col: usize,
    col_count: usize,
    used: u8,
    emit: &mut F,
) {
    if col >= col_count {
        let (mut lh, mut lt, mut rh, mut rt) = (
            INVALID_COLUMN,
            INVALID_COLUMN,
            INVALID_COLUMN,
            INVALID_COLUMN,
        );
        for (i, &f) in cols.iter().enumerate().take(col_count) {
            match f {
                Foot::LeftHeel => lh = i as i8,
                Foot::LeftToe => lt = i as i8,
                Foot::RightHeel => rh = i as i8,
                Foot::RightToe => rt = i as i8,
                Foot::None => {}
            }
        }

        // Toe without heel check
        if (lh == INVALID_COLUMN && lt != INVALID_COLUMN)
            || (rh == INVALID_COLUMN && rt != INVALID_COLUMN)
        {
            return;
        }

        // Bracket distance check
        if lh != INVALID_COLUMN
            && lt != INVALID_COLUMN
            && !layout_bracket_ok(layout, lh as usize, lt as usize)
        {
            return;
        }
        if rh != INVALID_COLUMN
            && rt != INVALID_COLUMN
            && !layout_bracket_ok(layout, rh as usize, rt as usize)
        {
            return;
        }

        emit(*cols);
        return;
    }

    let active = (mask & (1u8 << col)) != 0;

    if active {
        for &foot in &FEET {
            let fm = FOOT_MASKS[foot_idx(foot)];
            if used & fm != 0 {
                continue;
            }
            cols[col] = foot;
            permute_row(layout, mask, cols, col + 1, col_count, used | fm, emit);
            cols[col] = Foot::None;
        }
    } else {
        permute_row(layout, mask, cols, col + 1, col_count, used, emit);
    }
}

// --- Tech Counts ---

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub struct TechCounts {
    pub crossovers: u32,
    pub half_crossovers: u32,
    pub full_crossovers: u32,
    pub footswitches: u32,
    pub up_footswitches: u32,
    pub down_footswitches: u32,
    pub sideswitches: u32,
    pub jacks: u32,
    pub brackets: u32,
    pub doublesteps: u32,
}

impl core::ops::AddAssign for TechCounts {
    fn add_assign(&mut self, o: Self) {
        self.crossovers += o.crossovers;
        self.half_crossovers += o.half_crossovers;
        self.full_crossovers += o.full_crossovers;
        self.footswitches += o.footswitches;
        self.up_footswitches += o.up_footswitches;
        self.down_footswitches += o.down_footswitches;
        self.sideswitches += o.sideswitches;
        self.jacks += o.jacks;
        self.brackets += o.brackets;
        self.doublesteps += o.doublesteps;
    }
}

#[inline(always)]
const fn key_foot(key: u32, column: usize) -> Foot {
    FOOT_FROM_KEY_BITS[((key >> (column * 3)) & 0b111) as usize]
}

// Columns of the feet that step on a row.
#[inline(always)]
fn hit_positions(key: u32, row: &Row) -> [i8; NUM_FEET] {
    let mut pos = [INVALID_COLUMN; NUM_FEET];
    let mut mask = row.tech_mask;
    while mask != 0 {
        let column = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        let foot = key_foot(key, column);
        if foot != Foot::None {
            pos[foot_idx(foot)] = column as i8;
        }
    }
    pos
}

const fn rows_fit_layout(rows: &[Row], layout: &StageLayout) -> bool {
    let col_mask = u8::MAX >> (MAX_COLUMNS - layout_cols(layout));
    let mut index = 0;
    while index < rows.len() && rows[index].tech_mask & !col_mask == 0 {
        index += 1;
    }
    index == rows.len()
}

fn calculate_tech_counts(
    rows: &[Row],
    keys: &[u32],
    layout: &StageLayout,
    tap_tech: &[u8],
) -> TechCounts {
    let mut out = TechCounts::default();
    if rows.len() < 2 || keys.len() != rows.len() {
        return out;
    }
    debug_assert!(rows_fit_layout(rows, layout));

    let positions = |i: usize| hit_positions(keys[i], &rows[i]);
    // Rows other than taps, and the taps that settle after them, go through the
    // shared classifier. It also built the table, so counts here and the per-row
    // annotation flags never drift.
    let mut classify = |i: usize| {
        let prev_prev_pos = if i > 1 {
            positions(i - 2)
        } else {
            [INVALID_COLUMN; NUM_FEET]
        };
        classify_row_tech(
            layout,
            &rows[i],
            &rows[i - 1],
            keys[i],
            keys[i - 1],
            &positions(i),
            &positions(i - 1),
            &prev_prev_pos,
            i,
            &mut out,
        );
    };
    classify(1);
    let mut taps = TapTally::new(layout, tap_tech);
    taps.count_all(rows, keys, classify);
    out += taps.total();
    out
}

/// Classify all tech categories triggered by a single judged row. This is the
/// single source of truth shared by
/// [`calculate_tech_counts`] (which accumulates the counts) and
/// [`collect_annotations`] (which stores them per row). Summing the per-row
/// results over a chart reproduces the aggregate [`TechCounts`], so the two can
/// never drift apart.
#[allow(clippy::too_many_arguments)]
fn classify_row_tech(
    layout: &StageLayout,
    curr: &Row,
    prev: &Row,
    curr_key: u32,
    prev_key: u32,
    curr_pos: &[i8; NUM_FEET],
    prev_pos: &[i8; NUM_FEET],
    prev_prev_pos: &[i8; NUM_FEET],
    i: usize,
    out: &mut TechCounts,
) {
    let elapsed = curr.second - prev.second;

    // Jacks and doublesteps
    if curr.note_count == 1 && prev.note_count == 1 {
        if layout.cols == 4 {
            let cc = curr.tech_mask.trailing_zeros() as i8;
            let foot = key_foot(curr_key, cc as usize);
            if foot != Foot::None {
                let pc = prev_pos[foot_idx(foot)];
                if cc == pc && elapsed < JACK_CUTOFF {
                    out.jacks += 1;
                } else if cc != pc && pc != INVALID_COLUMN && elapsed < DOUBLESTEP_CUTOFF {
                    out.doublesteps += 1;
                }
            }
        } else {
            for &foot in &FEET {
                let (cc, pc) = (curr_pos[foot_idx(foot)], prev_pos[foot_idx(foot)]);
                if cc == INVALID_COLUMN || pc == INVALID_COLUMN {
                    continue;
                }
                if cc == pc && elapsed < JACK_CUTOFF {
                    out.jacks += 1;
                } else if cc != pc && elapsed < DOUBLESTEP_CUTOFF {
                    out.doublesteps += 1;
                }
            }
        }
    }

    // Brackets
    if curr.note_count >= 2 {
        if curr_pos[1] != INVALID_COLUMN && curr_pos[2] != INVALID_COLUMN {
            out.brackets += 1;
        }
        if curr_pos[3] != INVALID_COLUMN && curr_pos[4] != INVALID_COLUMN {
            out.brackets += 1;
        }
    }

    // Footswitches by arrow type
    if elapsed < FOOTSWITCH_CUTOFF {
        let switch_mask = prev.tech_mask & curr.tech_mask;
        let mut mask = layout.up_mask & switch_mask;
        while mask != 0 {
            let c = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if is_footswitch(key_foot(prev_key, c), key_foot(curr_key, c)) {
                out.up_footswitches += 1;
                out.footswitches += 1;
            }
        }
        mask = layout.down_mask & switch_mask;
        while mask != 0 {
            let c = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if is_footswitch(key_foot(prev_key, c), key_foot(curr_key, c)) {
                out.down_footswitches += 1;
                out.footswitches += 1;
            }
        }
        mask = layout.side_mask & switch_mask;
        while mask != 0 {
            let c = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if is_footswitch(key_foot(prev_key, c), key_foot(curr_key, c)) {
                out.sideswitches += 1;
            }
        }
    }

    // Crossovers
    match classify_crossover(layout, curr_pos, prev_pos, prev_prev_pos, i) {
        CrossoverKind::Full => {
            out.full_crossovers += 1;
            out.crossovers += 1;
        }
        CrossoverKind::Half => {
            out.half_crossovers += 1;
            out.crossovers += 1;
        }
        CrossoverKind::None => {}
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CrossoverKind {
    None,
    Half,
    Full,
}

/// Classify whether the current row is a crossover relative to the previous
/// (and prev-prev) foot positions. This is the single source of truth shared by
/// `calculate_tech_counts` (for aggregate counting) and `collect_annotations`
/// (for per-row crossover cue annotations), so the two never drift apart.
fn classify_crossover(
    layout: &StageLayout,
    curr_pos: &[i8; NUM_FEET],
    prev_pos: &[i8; NUM_FEET],
    prev_prev_pos: &[i8; NUM_FEET],
    i: usize,
) -> CrossoverKind {
    let left_heel = curr_pos[foot_idx(Foot::LeftHeel)];
    let left_toe = curr_pos[foot_idx(Foot::LeftToe)];
    let right_heel = curr_pos[foot_idx(Foot::RightHeel)];
    let right_toe = curr_pos[foot_idx(Foot::RightToe)];

    let prev_left_heel = prev_pos[foot_idx(Foot::LeftHeel)];
    let prev_left_toe = prev_pos[foot_idx(Foot::LeftToe)];
    let prev_right_heel = prev_pos[foot_idx(Foot::RightHeel)];
    let prev_right_toe = prev_pos[foot_idx(Foot::RightToe)];

    // Right foot crossing over left
    if right_heel != INVALID_COLUMN
        && prev_left_heel != INVALID_COLUMN
        && prev_right_heel == INVALID_COLUMN
    {
        let left_pos = layout_avg_point(layout, prev_left_heel, prev_left_toe);
        let right_pos = layout_avg_point(layout, right_heel, right_toe);
        if right_pos.x < left_pos.x {
            if i > 1 {
                let prev_prev_rh = prev_prev_pos[foot_idx(Foot::RightHeel)];
                if prev_prev_rh != INVALID_COLUMN && prev_prev_rh != right_heel {
                    let prev_prev_point = layout.columns[prev_prev_rh as usize];
                    return if prev_prev_point.x > left_pos.x {
                        CrossoverKind::Full
                    } else {
                        CrossoverKind::Half
                    };
                }
            } else {
                return CrossoverKind::Half;
            }
        }
    // Left foot crossing over right
    } else if left_heel != INVALID_COLUMN
        && prev_right_heel != INVALID_COLUMN
        && prev_left_heel == INVALID_COLUMN
    {
        let left_pos = layout_avg_point(layout, left_heel, left_toe);
        let right_pos = layout_avg_point(layout, prev_right_heel, prev_right_toe);
        if right_pos.x < left_pos.x {
            if i > 1 {
                let prev_prev_lh = prev_prev_pos[foot_idx(Foot::LeftHeel)];
                if prev_prev_lh != INVALID_COLUMN && prev_prev_lh != left_heel {
                    let prev_prev_point = layout.columns[prev_prev_lh as usize];
                    return if right_pos.x > prev_prev_point.x {
                        CrossoverKind::Full
                    } else {
                        CrossoverKind::Half
                    };
                }
            } else {
                return CrossoverKind::Half;
            }
        }
    }

    CrossoverKind::None
}

/// Per-row `StepParity` annotation, mirroring the full data the engine's
/// `GetNoteAnnotations()` exposes (and Simply Love's `CrossoverCues.lua` reads):
/// the beat, the elapsed second, the set of foot-bearing columns
/// (`column_mask`, equivalent to `footPlacement` keys), the foot assigned to
/// each column (via [`foot`](Self::foot) / [`feet`](Self::feet)), and the full
/// per-row tech classification (`row_tech`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RowAnnotation {
    pub beat: f32,
    pub second: f32,
    /// Occupancy bitmask of the foot-bearing columns this row (0-indexed) — the
    /// bitset form of [`feet`](Self::feet). Equivalent to the engine's
    /// `footPlacement` keys.
    pub column_mask: u8,
    /// Foot assigned to each column (`Foot::None` where no foot steps this row).
    /// Private so the storage width is not part of the public API; read it via
    /// [`foot`](Self::foot) / [`feet`](Self::feet).
    feet: [Foot; MAX_COLUMNS],
    /// Full per-row tech classification (per-category counts for this row). The
    /// per-row counts sum to the chart's aggregate [`TechCounts`].
    pub row_tech: TechCounts,
}

impl RowAnnotation {
    /// Number of feet placed on this row (`== column_mask.count_ones()`).
    #[inline]
    #[must_use]
    pub fn foot_count(&self) -> u32 {
        self.column_mask.count_ones()
    }

    /// Foot assigned to `column` (`Foot::None` if no foot steps there or the
    /// column is out of range).
    #[inline]
    #[must_use]
    pub fn foot(&self, column: usize) -> Foot {
        self.feet.get(column).copied().unwrap_or(Foot::None)
    }

    /// Per-column foot assignment, indexed by column (`Foot::None` where no foot
    /// steps). Only the columns in `column_mask` are set.
    #[inline]
    #[must_use]
    pub fn feet(&self) -> &[Foot] {
        &self.feet
    }
}

#[cfg(test)]
fn collect_annotations_in(
    rows: &[Row],
    keys: &[u32],
    layout: &StageLayout,
    out: &mut Vec<RowAnnotation>,
) -> TechCounts {
    collect_annotations_with_table(rows, keys, layout, None, out)
}

#[inline(always)]
const fn single_foot_array(col: usize, foot: Foot) -> [Foot; MAX_COLUMNS] {
    let bytes = ((foot as u64) << ((col & (MAX_COLUMNS - 1)) * 8)).to_le_bytes();
    // SAFETY: `Foot` is `#[repr(u8)]` with `Foot::None = 0`, so every byte in `bytes`
    // is either `Foot::None` or `foot`, which is already a valid `Foot` discriminant.
    unsafe { std::mem::transmute(bytes) }
}

#[inline(always)]
const fn decode_tap_outcome(bits: u8) -> TechCounts {
    let full = (bits & 1) as u32;
    let half = ((bits >> 1) & 1) as u32;
    let up = ((bits >> 2) & 1) as u32;
    let down = ((bits >> 3) & 1) as u32;
    let side = ((bits >> 4) & 1) as u32;
    let double = ((bits >> 5) & 1) as u32;
    let jacks = ((bits >> 6) & 1) as u32;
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

#[allow(clippy::too_many_lines)]
fn collect_annotations_with_table(
    rows: &[Row],
    keys: &[u32],
    layout: &StageLayout,
    tap_tech: Option<&[u8]>,
    out: &mut Vec<RowAnnotation>,
) -> TechCounts {
    const CROSSOVERS: u8 = 0b11;
    const SWITCHES: u8 = 0b111 << 2;
    const DOUBLESTEPS: u8 = 1 << 5;
    const JACKS: u8 = 1 << 6;

    let n = rows.len();
    out.clear();
    if n == 0 || keys.len() != n {
        return TechCounts::default();
    }
    out.reserve(n);
    let mut counts = TechCounts::default();

    debug_assert!(rows_fit_layout(rows, layout));

    // Foot assigned to each foot-bearing column (`Foot::None` elsewhere).
    let feet_of = |key: u32, mask: u8| -> [Foot; MAX_COLUMNS] {
        let mut feet = [Foot::None; MAX_COLUMNS];
        let mut m = mask;
        while m != 0 {
            let c = m.trailing_zeros() as usize;
            m &= m - 1;
            feet[c] = key_foot(key, c);
        }
        feet
    };

    let bits = (2 * layout_cols(layout)).trailing_zeros();
    let table_len = 1usize << (3 * bits as usize);
    let table_mask = table_len - 1;
    let table = tap_tech.filter(|t| t.len() >= table_len);

    let spare = &mut out.spare_capacity_mut()[..n];

    let first_row = &rows[0];
    let first_key = keys[0];
    spare[0].write(RowAnnotation {
        beat: first_row.beat,
        second: first_row.second,
        column_mask: first_row.tech_mask,
        feet: feet_of(first_key, first_row.tech_mask),
        row_tech: TechCounts::default(),
    });

    let mut window = 0usize;
    let mut streak = 0usize;
    if table.is_some() && first_row.note_count == 1 {
        let col = first_row.tech_mask.trailing_zeros() as usize & (MAX_COLUMNS - 1);
        let foot = ((first_key >> (3 * col)) & 0b111) as usize;
        if foot & 1 != 0 {
            window = 2 * col + (foot >> 1);
            streak = 1;
        }
    }

    let mut prev_prev_pos = [INVALID_COLUMN; NUM_FEET];
    let mut prev_pos = [INVALID_COLUMN; NUM_FEET];
    let mut pos_valid = false;

    for i in 1..n {
        let (curr, prev) = (&rows[i], &rows[i - 1]);
        let curr_key = keys[i];

        if let Some(tbl) = table
            && curr.note_count == 1
        {
            let col = curr.tech_mask.trailing_zeros() as usize & (MAX_COLUMNS - 1);
            let foot_bits = ((curr_key >> (3 * col)) & 0b111) as usize;
            if foot_bits & 1 != 0 {
                window = ((window << bits) | (2 * col + (foot_bits >> 1))) & table_mask;
                streak += 1;
                if streak >= 3 {
                    // SAFETY: `table` was verified to have `len >= table_len` and
                    // `window <= table_mask = table_len - 1`.
                    let raw = unsafe { *tbl.get_unchecked(window) };
                    let feet = single_foot_array(col, FOOT_FROM_KEY_BITS[foot_bits]);
                    if raw == 0 {
                        spare[i].write(RowAnnotation {
                            beat: curr.beat,
                            second: curr.second,
                            column_mask: curr.tech_mask,
                            feet,
                            row_tech: TechCounts::default(),
                        });
                    } else {
                        let allowed = if raw & !CROSSOVERS == 0 {
                            CROSSOVERS
                        } else {
                            let elapsed = curr.second - prev.second;
                            CROSSOVERS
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
                                | if elapsed < JACK_CUTOFF { JACKS } else { 0 }
                        };
                        let filtered = raw & allowed;
                        let tech = if filtered == 0 {
                            TechCounts::default()
                        } else {
                            let t = decode_tap_outcome(filtered);
                            counts += t;
                            t
                        };
                        spare[i].write(RowAnnotation {
                            beat: curr.beat,
                            second: curr.second,
                            column_mask: curr.tech_mask,
                            feet,
                            row_tech: tech,
                        });
                    }
                    pos_valid = false;
                    continue;
                }
            } else {
                streak = 0;
            }
        } else {
            streak = 0;
        }

        if !pos_valid {
            prev_pos = hit_positions(keys[i - 1], prev);
            prev_prev_pos = if i > 1 {
                hit_positions(keys[i - 2], &rows[i - 2])
            } else {
                [INVALID_COLUMN; NUM_FEET]
            };
        }
        let curr_pos = hit_positions(curr_key, curr);
        let mut tech = TechCounts::default();
        classify_row_tech(
            layout,
            curr,
            prev,
            curr_key,
            keys[i - 1],
            &curr_pos,
            &prev_pos,
            &prev_prev_pos,
            i,
            &mut tech,
        );
        counts += tech;

        spare[i].write(RowAnnotation {
            beat: curr.beat,
            second: curr.second,
            column_mask: curr.tech_mask,
            feet: feet_of(curr_key, curr.tech_mask),
            row_tech: tech,
        });

        prev_prev_pos = prev_pos;
        prev_pos = curr_pos;
        pos_valid = true;
    }

    // SAFETY: every slot in `spare[0..n]` was written above.
    unsafe { out.set_len(n) };
    counts
}

#[inline(always)]
fn is_footswitch(prev: Foot, curr: Foot) -> bool {
    prev != Foot::None
        && curr != Foot::None
        && prev != curr
        && OTHER_PART_OF_FOOT[foot_idx(prev)] != curr
}

// --- Parsing ---
// Process-lifetime analysis cache, initialized through OnceLock and immutable
// afterwards, so concurrent readers need no locks. Callers may warm it by
// creating parity scratch at load time; a first-use miss only enumerates the
// fixed layout in memory and allocates twice (no I/O). Capacity is fixed at 85
// single or 517 double placements with a range per mask, plus tap costs for doubles.
// Reads never allocate, miss, evict, or destroy entries. The OS reclaims storage
// at process teardown.
struct LayoutCache {
    layout: StageLayout,
    placements: row_step::PlacementTable,
    double_taps: Option<Box<tap_list::DoubleTaps>>,
    tap_tech: Box<[u8]>,
}

fn layout_cache_new(layout: StageLayout) -> LayoutCache {
    let placements = row_step::placement_table(&layout);
    let is_double = layout_cols(&layout) == MAX_COLUMNS;
    let double_taps = is_double.then(|| Box::new(tap_list::double_taps(&layout)));
    let tap_tech = tap_tech::tap_tech(&layout);
    LayoutCache {
        layout,
        placements,
        double_taps,
        tap_tech,
    }
}

// Process-lifetime, single-panel-only table initialized with its owning layout.
// Once warmed it is immutable and lock-free, has 4,096 inline entries, never
// misses or evicts, performs no heap allocation, and drops at process teardown.
// Only the arrangements that states can have are computed.
fn facing_cost4(layout: &StageLayout) -> &'static [f32; SINGLE_STATE_COUNT] {
    static COSTS: OnceLock<[f32; SINGLE_STATE_COUNT]> = OnceLock::new();
    COSTS.get_or_init(|| by_arrangement(|state| calc_facing_cost(layout, state)))
}

fn spin_class4(layout: &StageLayout) -> &'static [u8; SINGLE_STATE_COUNT] {
    // Process-lifetime dance-single table: OnceLock provides thread-safe startup,
    // parity scratch creation warms all 4,096 inline bytes before solving, and
    // solves have no misses, allocation, eviction, or destruction work. The
    // cycle/allocation harnesses cover its constant lookup and worst-row cost.
    static CLASSES: OnceLock<[u8; SINGLE_STATE_COUNT]> = OnceLock::new();
    CLASSES.get_or_init(|| {
        by_arrangement(|state| {
            spin_class(layout, state, false) | (spin_class(layout, state, true) << 2)
        })
    })
}

fn by_arrangement<T: Default>(value: impl Fn(&State) -> T) -> [T; SINGLE_STATE_COUNT] {
    std::array::from_fn(|key| {
        if STATE_BASE4[key].id == NO_ARRANGEMENT {
            T::default()
        } else {
            value(&state_from_key::<4>(key as u32))
        }
    })
}

fn dance_single_cache() -> &'static LayoutCache {
    static CACHE: OnceLock<LayoutCache> = OnceLock::new();
    CACHE.get_or_init(|| layout_cache_new(dance_single_layout()))
}

fn dance_double_cache() -> &'static LayoutCache {
    static CACHE: OnceLock<LayoutCache> = OnceLock::new();
    CACHE.get_or_init(|| layout_cache_new(dance_double_layout()))
}

fn layout_for_lanes(lanes: usize) -> Option<&'static LayoutCache> {
    match lanes {
        4 => Some(dance_single_cache()),
        8 => Some(dance_double_cache()),
        _ => None,
    }
}

#[inline(always)]
const fn trim_ws(mut s: &[u8]) -> &[u8] {
    while let Some((&f, r)) = s.split_first() {
        if f.is_ascii_whitespace() {
            s = r;
        } else {
            break;
        }
    }
    while let Some((&l, r)) = s.split_last() {
        if l.is_ascii_whitespace() {
            s = r;
        } else {
            break;
        }
    }
    s
}

#[inline(always)]
fn obj_mask(line: &[u8]) -> u8 {
    if line.len() == 4 {
        return u8::from(line[0] != b'0')
            | (u8::from(line[1] != b'0') << 1)
            | (u8::from(line[2] != b'0') << 2)
            | (u8::from(line[3] != b'0') << 3);
    }
    if line.len() == 8 {
        return u8::from(line[0] != b'0')
            | (u8::from(line[1] != b'0') << 1)
            | (u8::from(line[2] != b'0') << 2)
            | (u8::from(line[3] != b'0') << 3)
            | (u8::from(line[4] != b'0') << 4)
            | (u8::from(line[5] != b'0') << 5)
            | (u8::from(line[6] != b'0') << 6)
            | (u8::from(line[7] != b'0') << 7);
    }

    let mut mask = 0u8;
    for (i, &b) in line.iter().enumerate() {
        mask |= u8::from(b != b'0') << i;
    }
    mask
}
#[inline(always)]
fn invalidate_hold(
    notes: &mut Vec<IntermediateNoteData>,
    hold_idx: &mut [usize; MAX_COLUMNS],
    col: usize,
) {
    let idx = hold_idx[col];
    if idx != usize::MAX {
        notes[idx].note_type = TapNoteType::Empty;
        hold_idx[col] = usize::MAX;
        if idx + 1 == notes.len() {
            while notes
                .last()
                .is_some_and(|n| n.note_type == TapNoteType::Empty)
            {
                notes.pop();
            }
        }
    }
}

#[inline(always)]
const fn note_new(
    note_type: TapNoteType,
    col: usize,
    beat: f32,
    second: f32,
    hold_length: f32,
    fake: bool,
) -> IntermediateNoteData {
    IntermediateNoteData {
        note_type,
        col,
        beat,
        hold_length,
        fake,
        second,
    }
}

#[inline(always)]
fn parse_note_char(
    notes: &mut Vec<IntermediateNoteData>,
    hold_idx: &mut [usize; MAX_COLUMNS],
    hold_row: &mut [i32; MAX_COLUMNS],
    ch: u8,
    col: usize,
    row_i32: i32,
    beat: f32,
    second: f32,
    row_fake: bool,
) {
    if matches!(ch, b'1' | b'M' | b'L' | b'F') {
        invalidate_hold(notes, hold_idx, col);
    }
    match ch {
        b'2' | b'4' => {
            invalidate_hold(notes, hold_idx, col);
            hold_idx[col] = notes.len();
            hold_row[col] = row_i32;
            notes.push(note_new(
                TapNoteType::HoldHead,
                col,
                beat,
                second,
                MISSING_HOLD_LENGTH_BEATS,
                row_fake,
            ));
        }
        b'3' => {
            let idx = hold_idx[col];
            if idx != usize::MAX {
                notes[idx].hold_length = (row_i32 - hold_row[col]) as f32 / ROWS_PER_BEAT as f32;
                hold_idx[col] = usize::MAX;
            }
        }
        b'1' => notes.push(note_new(TapNoteType::Tap, col, beat, second, 0.0, row_fake)),
        b'L' => notes.push(note_new(
            TapNoteType::Lift,
            col,
            beat,
            second,
            0.0,
            row_fake,
        )),
        b'M' => notes.push(note_new(
            TapNoteType::Mine,
            col,
            beat,
            second,
            0.0,
            row_fake,
        )),
        b'F' => notes.push(note_new(TapNoteType::Fake, col, beat, second, 0.0, true)),
        _ => {}
    }
}
fn build_notes_fused<F>(
    data: &[u8],
    cols: usize,
    timing: Option<&TimingData>,
    mut get_second: F,
) -> Vec<IntermediateNoteData>
where
    F: FnMut(f32) -> f32,
{
    let mut notes = Vec::new();
    if cols == 0 || cols > MAX_COLUMNS {
        return notes;
    }

    let mut hold_idx = [usize::MAX; MAX_COLUMNS];
    let mut hold_row = [0i32; MAX_COLUMNS];
    let mut fake_cursor = timing.map(FakeRowCursor::new);
    let row_capacity = data.len() / (cols + 1);
    // Singles and jumps stay within 1.5 emitted notes per encoded row in the
    // common case; denser charts retain Vec's normal growth fallback.
    let note_capacity = row_capacity.saturating_add(row_capacity / 2).max(1);

    for (measure_idx, measure) in data.split(|&b| b == b',').enumerate() {
        // Beat spacing depends on the number of non-empty lines. Rescanning the
        // contiguous measure avoids materializing a temporary Vec of line refs.
        let num = measure
            .split(|&b| b == b'\n')
            .filter(|line| !trim_ws(line).is_empty())
            .count();
        if num == 0 {
            continue;
        }

        let start = measure_idx as f32 * 4.0;
        let step = 4.0 / num as f32;
        let mut row_idx = 0usize;
        for line in measure.split(|&b| b == b'\n') {
            let line = trim_ws(line);
            if line.is_empty() {
                continue;
            }
            let current_row = row_idx;
            row_idx += 1;
            let copy = line.len().min(cols);
            let mut mask = obj_mask(&line[..copy]);
            if mask == 0 {
                continue;
            }
            if notes.capacity() == 0 {
                notes.reserve(note_capacity);
            }

            let beat = (current_row as f32).mul_add(step, start);
            let row = beat_to_note_row_f32(beat);
            let beat = row as f32 / ROWS_PER_BEAT as f32;
            let second = get_second(beat);
            let row_fake = fake_cursor
                .as_mut()
                .is_some_and(|cursor| cursor.is_fake(row));
            while mask != 0 {
                let col = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                parse_note_char(
                    &mut notes,
                    &mut hold_idx,
                    &mut hold_row,
                    line[col],
                    col,
                    row,
                    beat,
                    second,
                    row_fake,
                );
            }
        }
    }

    for col in 0..cols {
        invalidate_hold(&mut notes, &mut hold_idx, col);
    }
    notes
}

// --- Public API ---

fn analyze_notes(
    cache: &'static LayoutCache,
    notes: Vec<IntermediateNoteData>,
    cols: usize,
) -> TechCounts {
    let mut generator = parity_gen(cache, true);
    if !parity_analyze(&mut generator, notes, cols) {
        return TechCounts::default();
    }
    calculate_tech_counts(
        &generator.rows,
        chosen_keys(&generator),
        generator.layout,
        generator.tap_tech,
    )
}

fn analyze_core<F>(
    cache: &'static LayoutCache,
    data: &[u8],
    cols: usize,
    timing: Option<&TimingData>,
    get_second: F,
) -> TechCounts
where
    F: FnMut(f32) -> f32,
{
    analyze_notes(
        cache,
        build_notes_fused(data, cols, timing, get_second),
        cols,
    )
}

#[must_use]
pub fn analyze_lanes(
    minimized_note_data: &[u8],
    bpm_map: &[(f64, f64)],
    offset: f64,
    lanes: usize,
) -> TechCounts {
    let Some(cache) = layout_for_lanes(lanes) else {
        return TechCounts::default();
    };

    let cols = layout_cols(&cache.layout);
    debug_assert!(!minimized_note_data.contains(&b';'));
    let offset = offset as f32;
    let mut bpm_idx = 0usize;
    let mut bpm = bpm_map.first().map_or(60.0, |b| b.1);
    let mut last_beat = 0.0f64;
    let mut last_time = 0.0f64;
    while bpm_idx < bpm_map.len() && bpm_map[bpm_idx].0 <= last_beat {
        bpm = bpm_map[bpm_idx].1;
        bpm_idx += 1;
    }
    analyze_core(cache, minimized_note_data, cols, None, |beat| {
        let target = f64::from(beat);
        if target < last_beat {
            return time_between_beats(0.0, beat, bpm_map) as f32 - offset;
        }

        while bpm_idx < bpm_map.len() {
            let (change_beat, change_bpm) = bpm_map[bpm_idx];
            if change_beat <= last_beat {
                bpm = change_bpm;
                bpm_idx += 1;
                continue;
            }
            if change_beat >= target {
                break;
            }
            last_time += (change_beat - last_beat) * 60.0 / bpm;
            last_beat = change_beat;
            bpm = change_bpm;
            bpm_idx += 1;
        }
        if target > last_beat {
            last_time += (target - last_beat) * 60.0 / bpm;
            last_beat = target;
        }
        last_time as f32 - offset
    })
}

#[must_use]
pub fn analyze_timing_lanes(
    minimized_note_data: &[u8],
    timing: &TimingData,
    lanes: usize,
) -> TechCounts {
    let Some(cache) = layout_for_lanes(lanes) else {
        return TechCounts::default();
    };

    let cols = layout_cols(&cache.layout);
    debug_assert!(!minimized_note_data.contains(&b';'));
    analyze_core(cache, minimized_note_data, cols, Some(timing), |beat| {
        get_time_for_beat_f32(timing, f64::from(beat)) as f32
    })
}

pub struct TimingRowsScratch<const LANES: usize> {
    generator: StepParityGenerator,
    hold_ends: Vec<f32>,
}

impl<const LANES: usize> TimingRowsScratch<LANES> {
    /// Pre-sizes row storage once when a cold scratch sees larger later charts
    /// of the same type in the simfile, avoiding repeated growth across ascending
    /// difficulties without over-allocating on sparse or marathon charts.
    pub fn reserve_for_simfile(&mut self, max_note_bytes: usize) {
        let est_rows = (max_note_bytes / ((LANES + 1) * 10)).min(2_048);
        if est_rows > self.generator.rows.capacity() {
            self.generator.rows.reserve_exact(est_rows);
        }
        if LANES != SINGLE_COLS && est_rows > self.generator.single_nodes.capacity() {
            self.generator.single_nodes.reserve_exact(est_rows);
        }
    }
}

#[must_use]
pub fn timing_rows_scratch<const LANES: usize>() -> Option<TimingRowsScratch<LANES>> {
    let cache = layout_for_lanes(LANES)?;
    Some(TimingRowsScratch {
        generator: parity_gen(cache, true),
        hold_ends: Vec::new(),
    })
}

pub fn analyze_timing_rows<const LANES: usize>(
    rows: &[[u8; LANES]],
    row_to_beat: &[f32],
    timing: &TimingData,
    scratch: &mut TimingRowsScratch<LANES>,
) -> TechCounts {
    let has_holds = rows_have_holds(rows, layout_cols(scratch.generator.layout));
    analyze_timing_rows_known_holds(rows, row_to_beat, timing, has_holds, scratch)
}

pub fn analyze_timing_rows_known_holds<const LANES: usize>(
    rows: &[[u8; LANES]],
    row_to_beat: &[f32],
    timing: &TimingData,
    has_holds: bool,
    scratch: &mut TimingRowsScratch<LANES>,
) -> TechCounts {
    if !parity_analyze_sparse(
        &mut scratch.generator,
        &mut scratch.hold_ends,
        rows,
        row_to_beat,
        timing,
        has_holds,
    ) {
        return TechCounts::default();
    }
    calculate_tech_counts(
        &scratch.generator.rows,
        chosen_keys(&scratch.generator),
        scratch.generator.layout,
        scratch.generator.tap_tech,
    )
}

pub fn analyze_and_annotate_timing_rows<const LANES: usize>(
    rows: &[[u8; LANES]],
    row_to_beat: &[f32],
    timing: &TimingData,
    scratch: &mut TimingRowsScratch<LANES>,
) -> (TechCounts, Vec<RowAnnotation>) {
    let has_holds = rows_have_holds(rows, layout_cols(scratch.generator.layout));
    analyze_and_annotate_timing_rows_known_holds(rows, row_to_beat, timing, has_holds, scratch)
}

pub fn analyze_and_annotate_timing_rows_known_holds<const LANES: usize>(
    rows: &[[u8; LANES]],
    row_to_beat: &[f32],
    timing: &TimingData,
    has_holds: bool,
    scratch: &mut TimingRowsScratch<LANES>,
) -> (TechCounts, Vec<RowAnnotation>) {
    let mut out = Vec::new();
    let counts = analyze_and_annotate_timing_rows_known_holds_in(
        rows,
        row_to_beat,
        timing,
        has_holds,
        scratch,
        &mut out,
    );
    (counts, out)
}

/// An allocation-reusing variant of [`analyze_and_annotate_timing_rows`].
/// Clears `out` while retaining its capacity, then fills it with the current
/// row annotations and returns their aggregate tech counts.
pub fn analyze_and_annotate_timing_rows_in<const LANES: usize>(
    rows: &[[u8; LANES]],
    row_to_beat: &[f32],
    timing: &TimingData,
    scratch: &mut TimingRowsScratch<LANES>,
    out: &mut Vec<RowAnnotation>,
) -> TechCounts {
    let has_holds = rows_have_holds(rows, layout_cols(scratch.generator.layout));
    analyze_and_annotate_timing_rows_known_holds_in(
        rows,
        row_to_beat,
        timing,
        has_holds,
        scratch,
        out,
    )
}

/// An allocation-reusing variant of
/// [`analyze_and_annotate_timing_rows_known_holds`].
pub fn analyze_and_annotate_timing_rows_known_holds_in<const LANES: usize>(
    rows: &[[u8; LANES]],
    row_to_beat: &[f32],
    timing: &TimingData,
    has_holds: bool,
    scratch: &mut TimingRowsScratch<LANES>,
    out: &mut Vec<RowAnnotation>,
) -> TechCounts {
    out.clear();
    if !parity_analyze_sparse(
        &mut scratch.generator,
        &mut scratch.hold_ends,
        rows,
        row_to_beat,
        timing,
        has_holds,
    ) {
        return TechCounts::default();
    }
    collect_annotations_with_table(
        &scratch.generator.rows,
        chosen_keys(&scratch.generator),
        scratch.generator.layout,
        Some(scratch.generator.tap_tech),
        out,
    )
}

/// Per-row crossover annotations for the given row arrays, mirroring
/// [`analyze_timing_rows`] but returning [`RowAnnotation`] for every judged
/// parity row instead of aggregate [`TechCounts`]. Intended for gameplay
/// features (e.g. crossover cues) that need to know which rows are crossovers
/// and where the feet land.
pub fn annotate_timing_rows<const LANES: usize>(
    rows: &[[u8; LANES]],
    row_to_beat: &[f32],
    timing: &TimingData,
    scratch: &mut TimingRowsScratch<LANES>,
) -> Vec<RowAnnotation> {
    let has_holds = rows_have_holds(rows, layout_cols(scratch.generator.layout));
    annotate_timing_rows_known_holds(rows, row_to_beat, timing, has_holds, scratch)
}

pub fn annotate_timing_rows_known_holds<const LANES: usize>(
    rows: &[[u8; LANES]],
    row_to_beat: &[f32],
    timing: &TimingData,
    has_holds: bool,
    scratch: &mut TimingRowsScratch<LANES>,
) -> Vec<RowAnnotation> {
    let mut out = Vec::new();
    analyze_and_annotate_timing_rows_known_holds_in(
        rows,
        row_to_beat,
        timing,
        has_holds,
        scratch,
        &mut out,
    );
    out
}

fn time_between_beats(start: f32, end: f32, bpm_map: &[(f64, f64)]) -> f64 {
    if end <= start {
        return 0.0;
    }
    let mut bpm = bpm_map.first().map_or(60.0, |b| b.1);
    let mut time = 0.0;
    let mut last = f64::from(start);

    for &(beat, value) in bpm_map {
        if beat <= last {
            bpm = value;
            continue;
        }
        if beat >= f64::from(end) {
            break;
        }
        time += (beat - last) * 60.0 / bpm;
        last = beat;
        bpm = value;
    }
    time + (f64::from(end) - last) * 60.0 / bpm
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::minimize_rows_typed;
    use crate::timing::{TimingFormat, timing_data_from_chart_data};

    #[test]
    fn hold_scan_edges() {
        assert!(!rows_have_holds::<4>(&[], 4));
        assert!(!rows_have_holds(&[[b'0'; 0]], 0));
        for count in [1, 2, 3, 4, 7, 8, 9, 16, 17, 1024] {
            let mut rows = vec![*b"01MLF30X"; count];
            assert!(!rows_have_holds(&rows, 8));
            for head in *b"24" {
                rows[count - 1][7] = head;
                assert!(rows_have_holds(&rows, 8));
                assert!(rows_have_holds(&rows, 9));
                assert!(!rows_have_holds(&rows, 7));
                assert!(!rows_have_holds(&rows, 0));
                rows[count - 1][7] = b'X';
                rows[0][0] = head;
                assert!(rows_have_holds(&rows, 8));
                assert!(rows_have_holds(&rows, 1));
                rows[0][0] = b'0';
            }
        }
    }

    fn basic_timing() -> TimingData {
        timing_data_from_chart_data(
            0.0,
            0.0,
            None,
            "0.000=120.000",
            None,
            "",
            None,
            "",
            None,
            "",
            None,
            "",
            None,
            "",
            None,
            "",
            TimingFormat::Ssc,
            true,
        )
    }
    #[test]
    fn hot_storage_stays_compact() {
        assert_eq!(std::mem::size_of::<Row>(), 16);
        assert_eq!(std::mem::size_of::<StateBase4>(), 16);
        assert_eq!(std::mem::size_of::<StepParityNode>(), 8);
        assert_eq!(std::mem::size_of::<SingleParityNode>(), 4);
        assert_eq!(std::mem::size_of::<LayerLink>(), 4);
        assert_eq!(std::mem::size_of::<RowMapEntry>(), 8);
        assert_eq!(std::mem::size_of_val(&STATE_BASE4), 65_536);
        assert_eq!(
            std::mem::size_of_val(facing_cost4(&dance_single_cache().layout)),
            16_384
        );
        assert_eq!(
            std::mem::size_of_val(spin_class4(&dance_single_cache().layout)),
            4_096
        );
    }

    #[test]
    fn row_map_epoch_wrap_forgets_entries() {
        let mut map = row_map_new();
        row_map_reset::<4, true>(&mut map, 1);
        let RowMapProbe::Vacant(slot) = row_map_probe::<4, true>(&map, 7) else {
            panic!("new map entry should be vacant");
        };
        row_map_insert_at::<4, true>(&mut map, slot, 7, row_map_val_mask::<4, true>() as usize);
        assert!(matches!(
            row_map_probe::<4, true>(&map, 7),
            RowMapProbe::Found(value) if value == row_map_val_mask::<4, true>() as usize
        ));

        map.epoch = row_map_epoch_max::<4, true>();
        row_map_reset::<4, true>(&mut map, 1);
        assert_eq!(map.epoch, 1);
        assert!(matches!(
            row_map_probe::<4, true>(&map, 7),
            RowMapProbe::Vacant(_)
        ));
    }

    #[test]
    fn single_row_hash_uses_all_state_regions() {
        const MASK: usize = ROW_MAP_MIN_CAP - 1;
        let keys = [0x19, 0x0100_0019, 0x1000_0019, 0x1100_0019, 0x619];
        let buckets = keys.map(|key| row_map_hash_for_key::<4>(key) & MASK);
        for i in 0..buckets.len() {
            for &other in &buckets[i + 1..] {
                assert_ne!(buckets[i], other);
            }
        }
    }

    #[test]
    fn movement_table_matches_scalar_geometry() {
        for layout in [dance_single_layout(), dance_double_layout()] {
            for initial in 0..layout_cols(&layout) {
                for result in 0..layout_cols(&layout) {
                    let dx = layout.columns[initial].x - layout.columns[result].x;
                    let dy = layout.columns[initial].y - layout.columns[result].y;
                    let expected = (dx * dx + dy * dy).sqrt() * DISTANCE_WEIGHT;
                    assert_eq!(
                        layout_movement_cost(&layout, initial, result).to_bits(),
                        expected.to_bits()
                    );
                }
            }
        }
    }

    fn assert_rows_match_lanes(data: &[u8], has_holds: bool) {
        let timing = basic_timing();
        let (minimized, _stats, _densities, rows, row_to_beat, _last) =
            minimize_rows_typed::<4>(data);
        let Some(mut scratch) = timing_rows_scratch::<4>() else {
            panic!("dance-single parity layout should exist");
        };

        assert_eq!(
            analyze_timing_lanes(&minimized, &timing, 4),
            analyze_timing_rows_known_holds(&rows, &row_to_beat, &timing, has_holds, &mut scratch)
        );
    }

    #[test]
    fn lift_only_row_does_not_panic() {
        let Some(mut scratch) = timing_rows_scratch::<4>() else {
            panic!("dance-single parity layout should exist");
        };
        let rows = [*b"0L00"];
        let beats = [0.0];

        let counts = analyze_timing_rows_known_holds(
            &rows,
            &beats,
            &TimingData::default(),
            false,
            &mut scratch,
        );

        assert_eq!(counts, TechCounts::default());
    }

    #[test]
    fn no_hold_rows_match_lanes_path() {
        assert_rows_match_lanes(
            b"1000
0100
0010
0001
,
1100
0011
0000
1000
;",
            false,
        );
    }

    #[test]
    fn hold_rows_match_lanes_path() {
        assert_rows_match_lanes(
            b"2000
0100
3000
0001
,
0200
0010
0300
1000
;",
            true,
        );
    }
    #[test]
    fn invalid_hold_rows_match_lanes_path() {
        assert_rows_match_lanes(
            b"2000
0100
0001
,
0200
0020
0010
0300
1000
;",
            true,
        );
    }

    fn annotations_for(data: &[u8]) -> (TechCounts, Vec<RowAnnotation>) {
        let timing = basic_timing();
        let (minimized, _stats, _densities, rows, row_to_beat, _last) =
            minimize_rows_typed::<4>(data);
        let counts = analyze_timing_lanes(&minimized, &timing, 4);
        let mut scratch = timing_rows_scratch::<4>().expect("dance-single layout");
        let has_holds = rows_have_holds(&rows, 4);
        let annotations =
            annotate_timing_rows_known_holds(&rows, &row_to_beat, &timing, has_holds, &mut scratch);
        (counts, annotations)
    }

    #[test]
    fn doubles_taps_fill_every_state() {
        // Visits every panel, so layers hold all sixteen states a tap can leave.
        let panels = b"0312457643201346754231023547653421301457643124657423021356475341";
        let mut data = Vec::new();
        for (index, &panel) in panels.iter().enumerate() {
            let mut row = *b"00000000";
            row[usize::from(panel - b'0')] = b'1';
            data.extend_from_slice(&row);
            data.push(b'\n');
            if index % 16 == 15 {
                data.extend_from_slice(b",\n");
            }
        }
        let (minimized, ..) = minimize_rows_typed::<8>(&data);
        let counts = analyze_timing_lanes(&minimized, &basic_timing(), 8);
        let expected = TechCounts {
            crossovers: 19,
            half_crossovers: 7,
            full_crossovers: 12,
            doublesteps: 2,
            ..TechCounts::default()
        };
        assert_eq!(counts, expected);
    }

    #[test]
    fn annotation_crossover_count_matches_tech_counts() {
        // A crossover-heavy candle/crossover stream in dance-single.
        let data = b"1000
0010
0001
0010
1000
0010
0001
0010
1000
;";
        let (counts, annotations) = annotations_for(data);
        let annotated_crossovers = annotations
            .iter()
            .filter(|a| a.row_tech.crossovers > 0)
            .count() as u32;
        assert_eq!(annotated_crossovers, counts.crossovers);
        // The pattern is designed to actually contain crossovers, so this
        // guards against the annotation path silently classifying nothing.
        assert!(
            counts.crossovers > 0,
            "expected the test pattern to crossover"
        );
    }

    #[test]
    fn per_row_tech_sums_to_aggregate() {
        // Every per-row tech category, summed over the chart, must reproduce the
        // aggregate TechCounts (computed independently). This guards the shared
        // classify_row_tech invariant for the whole tech vector, not just
        // crossovers.
        let data = b"1000
0010
0001
0010
1000
0010
0001
0010
1000
;";
        let (counts, annotations) = annotations_for(data);
        let mut summed = TechCounts::default();
        for a in &annotations {
            summed += a.row_tech;
        }
        assert_eq!(summed, counts);
    }

    #[test]
    fn single_rows_classify_jacks_and_doublesteps() {
        let row = |second: f32, mask: u8| {
            let mut row = row_new();
            row.second = second;
            row.note_count = mask.count_ones() as u8;
            row.note_mask = mask;
            row.tech_mask = mask;
            row
        };
        let placement = |feet: &[(usize, Foot)]| {
            let mut placement = [Foot::None; MAX_COLUMNS];
            for &(column, foot) in feet {
                placement[column] = foot;
            }
            placement
        };
        let rows = [
            row(0.0, 0b0001),
            row(0.1, 0b0001),
            row(0.3, 0b0010),
            row(0.5, 0b0010),
            row(1.0, 0b0011),
        ];
        let placements = [
            placement(&[(0, Foot::LeftHeel)]),
            placement(&[(0, Foot::LeftHeel)]),
            placement(&[(1, Foot::LeftHeel)]),
            placement(&[(1, Foot::LeftHeel)]),
            placement(&[(0, Foot::LeftHeel), (1, Foot::LeftToe)]),
        ];
        let keys = placements.map(|placement| {
            placement
                .iter()
                .enumerate()
                .fold(0u32, |key, (column, &foot)| {
                    key | (foot as u32) << (column * 3)
                })
        });
        let count_tech = |cache: &LayoutCache| {
            calculate_tech_counts(&rows, &keys, &cache.layout, &cache.tap_tech)
        };
        let layout = &dance_single_cache().layout;

        let counts = count_tech(dance_single_cache());
        assert_eq!(counts.jacks, 1);
        assert_eq!(counts.doublesteps, 1);
        assert_eq!(counts.brackets, 1);
        assert_eq!(count_tech(dance_double_cache()), counts);

        let mut annotations = Vec::new();
        assert_eq!(
            collect_annotations_in(&rows, &keys, layout, &mut annotations),
            counts
        );
        assert_eq!(annotations[1].row_tech.jacks, 1);
        assert_eq!(annotations[2].row_tech.doublesteps, 1);
        assert_eq!(annotations[3].row_tech, TechCounts::default());
        assert_eq!(annotations[4].row_tech.brackets, 1);
    }

    #[test]
    fn combined_counts_and_annotations_match_separate_solves() {
        let data = b"2000
0010
3000
0001
,
1000
0010
0001
0010
1000
;";
        let timing = basic_timing();
        let (_minimized, _stats, _densities, rows, row_to_beat, _last) =
            minimize_rows_typed::<4>(data);
        let has_holds = rows_have_holds(&rows, 4);

        let mut separate_scratch = timing_rows_scratch::<4>().expect("dance-single layout");
        let separate_counts = analyze_timing_rows_known_holds(
            &rows,
            &row_to_beat,
            &timing,
            has_holds,
            &mut separate_scratch,
        );
        let separate_annotations = annotate_timing_rows_known_holds(
            &rows,
            &row_to_beat,
            &timing,
            has_holds,
            &mut separate_scratch,
        );

        let mut combined_scratch = timing_rows_scratch::<4>().expect("dance-single layout");
        let combined = analyze_and_annotate_timing_rows_known_holds(
            &rows,
            &row_to_beat,
            &timing,
            has_holds,
            &mut combined_scratch,
        );

        assert_eq!(combined.0, separate_counts);
        assert_eq!(combined.1, separate_annotations);
    }

    #[test]
    fn in_place_annotations_match_owned_and_reuse_capacity() {
        let data = b"1000
0010
0001
0100
1001
;";
        let timing = basic_timing();
        let (_minimized, _stats, _densities, rows, row_to_beat, _last) =
            minimize_rows_typed::<4>(data);
        let mut owned_scratch = timing_rows_scratch::<4>().expect("dance-single layout");
        let owned =
            analyze_and_annotate_timing_rows(&rows, &row_to_beat, &timing, &mut owned_scratch);

        let mut reused = Vec::with_capacity(rows.len() + 8);
        reused.push(RowAnnotation::default());
        let allocation = reused.as_ptr();
        let capacity = reused.capacity();
        let mut reused_scratch = timing_rows_scratch::<4>().expect("dance-single layout");
        let counts = analyze_and_annotate_timing_rows_in(
            &rows,
            &row_to_beat,
            &timing,
            &mut reused_scratch,
            &mut reused,
        );

        assert_eq!(counts, owned.0);
        assert_eq!(reused, owned.1);
        assert_eq!(reused.capacity(), capacity);
        assert_eq!(reused.as_ptr(), allocation);

        let empty_counts = analyze_and_annotate_timing_rows_in(
            &[],
            &[],
            &timing,
            &mut reused_scratch,
            &mut reused,
        );
        assert_eq!(empty_counts, TechCounts::default());
        assert_eq!(reused, []);
        assert_eq!(reused.capacity(), capacity);
    }

    #[test]
    fn long_solve_keeps_row_annotations_aligned() {
        const ROWS: usize = 128;
        const MASKS: [u8; 8] = [
            0b0001, 0b0100, 0b1000, 0b0010, 0b0011, 0b1100, 0b0101, 0b1010,
        ];
        let rows: Vec<[u8; 4]> = (0..ROWS)
            .map(|idx| {
                let mask = MASKS[idx % MASKS.len()];
                std::array::from_fn(|column| {
                    if mask & (1 << column) == 0 {
                        b'0'
                    } else {
                        b'1'
                    }
                })
            })
            .collect();
        let beats: Vec<_> = (0..u16::try_from(ROWS).expect("test row count fits u16"))
            .map(|idx| f32::from(idx) * 0.25)
            .collect();
        let mut scratch = timing_rows_scratch::<4>().expect("dance-single layout");

        let (counts, annotations) = analyze_and_annotate_timing_rows_known_holds(
            &rows,
            &beats,
            &basic_timing(),
            false,
            &mut scratch,
        );

        assert_eq!(annotations.len(), ROWS);
        let mut summed = TechCounts::default();
        for (idx, annotation) in annotations.iter().enumerate() {
            let mask = MASKS[idx % MASKS.len()];
            assert_eq!(annotation.beat.to_bits(), beats[idx].to_bits());
            assert_eq!(annotation.column_mask, mask);
            assert_eq!(annotation.foot_count(), mask.count_ones());
            summed += annotation.row_tech;
        }
        assert_eq!(summed, counts);
    }
    #[test]
    fn annotation_rows_align_with_parity_rows() {
        let data = b"1000
0100
0010
0001
,
1100
0011
0000
1000
;";
        let (_counts, annotations) = annotations_for(data);
        assert_ne!(annotations, []);
        // Beats are strictly non-decreasing and every annotated row carries at
        // least one foot-bearing column.
        let mut prev_beat = f32::NEG_INFINITY;
        for ann in &annotations {
            assert!(ann.beat >= prev_beat, "annotation beats must be ordered");
            prev_beat = ann.beat;
            assert!(ann.column_mask != 0, "annotated row should have notes");
            assert_eq!(ann.foot_count(), ann.column_mask.count_ones());
        }
        // The first row can never be a crossover (no predecessor).
        assert_eq!(annotations[0].row_tech.crossovers, 0);
    }

    #[test]
    fn annotation_empty_for_no_rows() {
        let mut scratch = timing_rows_scratch::<4>().expect("dance-single layout");
        let rows: [[u8; 4]; 0] = [];
        let beats: [f32; 0] = [];
        let annotations = annotate_timing_rows_known_holds(
            &rows,
            &beats,
            &TimingData::default(),
            false,
            &mut scratch,
        );
        assert_eq!(annotations, []);
    }

    #[test]
    fn tabulated_annotations_match_general_classifier() {
        let timing = basic_timing();
        // Dance-single: runs of single taps mixed with jumps, jacks, crossovers, holds.
        let single_rows: Vec<[u8; 4]> = [
            *b"1000", *b"0100", *b"0010", *b"0001", *b"1000", *b"1000", *b"0010", *b"0100",
            *b"0001", *b"1000", *b"1100", *b"0010", *b"0100", *b"1000", *b"0001", *b"0010",
            *b"2000", *b"0100", *b"3001", *b"0010", *b"0100", *b"1000", *b"0001", *b"0010",
        ]
        .into_iter()
        .collect();
        let single_beats: Vec<f32> = (0..single_rows.len()).map(|i| i as f32 * 0.25).collect();
        let cache4 = dance_single_cache();
        let mut g4 = parity_gen(cache4, true);
        let mut hold_ends4 = Vec::new();
        assert!(parity_analyze_sparse::<4>(
            &mut g4,
            &mut hold_ends4,
            &single_rows,
            &single_beats,
            &timing,
            true,
        ));
        let keys4 = chosen_keys(&g4);
        let mut general4 = Vec::new();
        let mut tabulated4 = Vec::new();
        let c_gen4 =
            collect_annotations_with_table(&g4.rows, keys4, &cache4.layout, None, &mut general4);
        let c_tab4 = collect_annotations_with_table(
            &g4.rows,
            keys4,
            &cache4.layout,
            Some(&cache4.tap_tech),
            &mut tabulated4,
        );
        assert_eq!(c_tab4, c_gen4);
        assert_eq!(tabulated4, general4);

        // Dance-double: single taps crossing pads, jacks, jumps, holds.
        let double_rows: Vec<[u8; 8]> = [
            *b"10000000",
            *b"01000000",
            *b"00010000",
            *b"00001000",
            *b"00000100",
            *b"00000010",
            *b"00000001",
            *b"00000001",
            *b"00000100",
            *b"00010000",
            *b"00110000",
            *b"00001000",
            *b"00000010",
            *b"00000001",
            *b"00000100",
            *b"00010000",
        ]
        .into_iter()
        .collect();
        let double_beats: Vec<f32> = (0..double_rows.len()).map(|i| i as f32 * 0.25).collect();
        let cache8 = dance_double_cache();
        let mut g8 = parity_gen(cache8, true);
        let mut hold_ends8 = Vec::new();
        assert!(parity_analyze_sparse::<8>(
            &mut g8,
            &mut hold_ends8,
            &double_rows,
            &double_beats,
            &timing,
            false,
        ));
        let keys8 = chosen_keys(&g8);
        let mut general8 = Vec::new();
        let mut tabulated8 = Vec::new();
        let c_gen8 =
            collect_annotations_with_table(&g8.rows, keys8, &cache8.layout, None, &mut general8);
        let c_tab8 = collect_annotations_with_table(
            &g8.rows,
            keys8,
            &cache8.layout,
            Some(&cache8.tap_tech),
            &mut tabulated8,
        );
        assert_eq!(c_tab8, c_gen8);
        assert_eq!(tabulated8, general8);
    }
}
