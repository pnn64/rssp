// Precomputed runs of dance-single taps.
//
// After a few plain taps a layer holds exactly eight states: either foot on the
// tapped column, with the other foot on one of the three remaining columns or
// unplaced. Tapping again always yields another such layer, and which states
// merge depends only on the previous and tapped columns.
//
// Inside a run, states live in fixed slots: `foot * 4 + lane`, where lanes 0..=2
// are the other foot's possible columns in ascending order and lane 3 means it
// is unplaced. The general loop breaks equal-cost ties by insertion order, so
// each reachable order is a numbered shape that ranks the slots.
//
// Slots have fixed predecessors except where edges merge, so a solved row needs
// one arena word holding the winners of its four merges instead of eight nodes.
// A run ends with its last layer written out as nodes for the general loop.
//
// Cache contract: process lifetime, shared by all threads through a OnceLock and
// immutable once built. Creating parity scratch warms it without allocating.
// Capacity is fixed at TAP_SHAPES orders (under 4 KiB inline). Layers outside
// the set use the slower loops, so lookups never insert, evict, or allocate, and
// every row does the same bounded amount of work.
use super::tap_list::{charge_footswitch, continues_run, is_plain_tap, rank_cost, ranked_cost};
use super::tap_row::{FOOT_SLOTS, TapStates};
use super::{
    FOOT_MASKS, Row, SIDESWITCH_WEIGHT, SINGLE_COLS, SINGLE_PRED_SHIFT, StageLayout,
    StepParityGenerator, TAP_FEET, foot_idx, layout_movement_cost, tap_footswitch_cost,
    tap_jack_cost,
};
use std::sync::OnceLock;

pub(super) const TAP_LAYER: usize = 8;
const LANES: usize = 4;
const UNPLACED: usize = 3;
const TAP_SHAPES: usize = 132;
// Every layer reachable from the seeds, including the short ones before a run.
const SEEN_LAYERS: usize = 258;

// The columns other than `col` in lane order, then `col` for the unplaced lane.
const LANE_COLS: [[u8; LANES]; SINGLE_COLS] =
    [[1, 2, 3, 0], [0, 2, 3, 1], [0, 1, 3, 2], [0, 1, 2, 3]];

// Written-out run layers keep their rank and slot in the predecessor field,
// above every distance the general loop can store.
pub(super) const RUN_EXIT: u32 = 0xfc0;
// Run words hold two 3-bit winners per foot, then the entry shape plus one.
const FOOT_BITS: usize = 6;
const ENTRY_SHIFT: usize = 2 * FOOT_BITS;

// Typical layer costs behind the arena estimate: a row outside a run, and the
// taps after it that return to a run plus the layer written when the run ends.
const GENERAL_NODES: usize = 12;
const SETTLE_ROWS: usize = 4;
const SETTLE_NODES: usize = 5 * TAP_LAYER;

type FootLanes = [[f32; LANES]; 2];

// One tap on `col` from a layer whose last tap was on `last`.
#[derive(Clone, Copy)]
#[repr(C, align(32))]
struct TapMove {
    // Fixed costs by resting foot and lane, for tapping with the other foot
    // (`cross`) or with the foot that tapped last (`same`).
    cross: FootLanes,
    same: FootLanes,
    // Undivided movement costs from the three lane columns, then from `last`.
    reach: [f32; LANES],
    // Source slot of every unmerged result slot.
    source: [u8; TAP_LAYER],
    // Lane in the result where `last` sits; UNPLACED when the column repeats.
    last_lane: u8,
    // Lane whose column is tapped; UNPLACED when the column repeats.
    tapped_lane: u8,
    side: f32,
}

pub(super) struct TapTable {
    moves: [[TapMove; SINGLE_COLS]; SINGLE_COLS],
    // Tapped column and slot order of each shape, sorted for lookup.
    codes: [u32; TAP_SHAPES],
    // Insertion rank above the slot number, so the lower tag wins a tie.
    tags: [[u8; TAP_LAYER]; TAP_SHAPES],
    next: [[u8; SINGLE_COLS]; TAP_SHAPES],
}

const SLOT_KEYS: [[u32; TAP_LAYER]; SINGLE_COLS] = {
    let mut keys = [[0; TAP_LAYER]; SINGLE_COLS];
    let mut index = 0;
    while index < SINGLE_COLS * TAP_LAYER {
        let (col, slot) = (index / TAP_LAYER, index % TAP_LAYER);
        let (foot, other) = (TAP_FEET[slot / LANES], TAP_FEET[1 - slot / LANES]);
        let mut key = (foot as u32) << (col * 3) | (FOOT_MASKS[foot_idx(foot)] as u32) << 24;
        if slot % LANES != UNPLACED {
            key |= (other as u32) << (LANE_COLS[col][slot % LANES] * 3);
        }
        keys[col][slot] = key;
        index += 1;
    }
    keys
};

// A tap layer in insertion order, with states named as in `tap_row`.
#[derive(Clone, Copy, Default, PartialEq)]
struct Layer {
    col: usize,
    slots: [u8; TAP_LAYER],
    len: usize,
}

impl Layer {
    fn push(&mut self, slot: u8) {
        if !self.slots[..self.len].contains(&slot) {
            self.slots[self.len] = slot;
            self.len += 1;
        }
    }
}

fn lane_of(col: usize, target: usize) -> usize {
    let lane = LANE_COLS[col]
        .iter()
        .position(|&c| usize::from(c) == target);
    lane.expect("every column has a lane")
}

const fn wide_slot(col: usize, slot: usize) -> usize {
    slot / LANES * FOOT_SLOTS + LANE_COLS[col][slot % LANES] as usize
}

// Packs the tapped column and each rank's slot.
#[inline(always)]
fn layer_code(col: usize, slots: &[u8; TAP_LAYER]) -> u32 {
    // Lanes ascend past the tapped column, which itself maps to the last lane.
    slots.iter().fold(col as u32, |code, &slot| {
        let (foot, other) = (
            usize::from(slot) / FOOT_SLOTS,
            usize::from(slot) % FOOT_SLOTS,
        );
        let lane = if other == col {
            UNPLACED
        } else {
            other - usize::from(other > col)
        };
        code << 3 | (foot * LANES + lane) as u32
    })
}

const fn code_slot(code: u32, rank: usize) -> usize {
    (code >> ((TAP_LAYER - 1 - rank) * 3)) as usize % TAP_LAYER
}

fn tap_layer(states: &TapStates, layer: &Layer, col: usize) -> Layer {
    let mut out = Layer {
        col,
        ..Layer::default()
    };
    for &slot in &layer.slots[..layer.len] {
        for edge in states.edges_after(layer.col, usize::from(slot), col) {
            out.push(edge.slot);
        }
    }
    out
}

// Walks every tap layer reachable from the chart start and from the two jumps
// that cannot be bracketed.
fn reachable_layers(states: &TapStates) -> [Layer; SEEN_LAYERS] {
    // Left and right foot columns of the states before the first tap.
    const NONE: usize = SINGLE_COLS;
    const SEEDS: [&[(usize, usize)]; 3] = [&[(NONE, NONE)], &[(0, 3), (3, 0)], &[(1, 2), (2, 1)]];
    let mut layers = [Layer::default(); SEEN_LAYERS];
    let mut len = 0;
    let mut add = |layers: &mut [Layer; SEEN_LAYERS], layer: Layer| {
        if !layers[..len].contains(&layer) {
            layers[len] = layer;
            len += 1;
        }
        len
    };
    let mut found = 0;
    for seed in SEEDS {
        for col in 0..SINGLE_COLS {
            let mut layer = Layer {
                col,
                ..Layer::default()
            };
            for &(left, right) in seed {
                let stays = |other: usize| if other == NONE { col } else { other };
                layer.push(stays(right) as u8);
                layer.push((FOOT_SLOTS + stays(left)) as u8);
            }
            found = add(&mut layers, layer);
        }
    }
    let mut index = 0;
    while index < found {
        for col in 0..SINGLE_COLS {
            let next = tap_layer(states, &layers[index], col);
            found = add(&mut layers, next);
        }
        index += 1;
    }
    assert_eq!(found, SEEN_LAYERS);
    layers
}

fn build_move(layout: &StageLayout, states: &TapStates, last: usize, col: usize) -> TapMove {
    let side = f32::from(u8::from(layout.side_mask & 1 << col != 0)) * SIDESWITCH_WEIGHT;
    let costs = |swap: usize| -> FootLanes {
        std::array::from_fn(|foot| {
            let from = |lane| (last, wide_slot(last, foot * LANES + lane));
            std::array::from_fn(|lane| states.fixed_cost(from(lane), col, foot ^ swap, side))
        })
    };
    let source = std::array::from_fn(|slot| {
        let foot = slot / LANES;
        let target = wide_slot(col, slot) as u8;
        (foot * LANES..(foot + 1) * LANES)
            .find(|&from| states.edges_after(last, wide_slot(last, from), col)[foot].slot == target)
            .unwrap_or(0) as u8
    });
    TapMove {
        cross: costs(1),
        same: costs(0),
        reach: LANE_COLS[last].map(|from| layout_movement_cost(layout, usize::from(from), col)),
        source,
        last_lane: lane_of(col, last) as u8,
        tapped_lane: lane_of(last, col) as u8,
        side,
    }
}

fn build_table(layout: &StageLayout, states: &TapStates) -> TapTable {
    let layers = reachable_layers(states);
    let full = || layers.iter().filter(|layer| layer.len == TAP_LAYER);
    let code = |layer: &Layer| layer_code(layer.col, &layer.slots);
    let mut table = TapTable {
        moves: std::array::from_fn(|last| {
            std::array::from_fn(|col| build_move(layout, states, last, col))
        }),
        codes: [u32::MAX; TAP_SHAPES],
        tags: [[0; TAP_LAYER]; TAP_SHAPES],
        next: [[0; SINGLE_COLS]; TAP_SHAPES],
    };
    assert_eq!(full().count(), TAP_SHAPES);
    for (slot, layer) in table.codes.iter_mut().zip(full()) {
        *slot = code(layer);
    }
    table.codes.sort_unstable();
    for layer in full() {
        let shape = find_shape(&table, layer.col, &layer.slots).expect("full layers have shapes");
        for rank in 0..TAP_LAYER {
            let slot = code_slot(table.codes[shape], rank);
            table.tags[shape][slot] = (rank * TAP_LAYER + slot) as u8;
        }
        for col in 0..SINGLE_COLS {
            let result = find_shape(&table, col, &tap_layer(states, layer, col).slots);
            table.next[shape][col] = result.expect("taps from full layers stay in the set") as u8;
        }
    }
    table
}

pub(super) fn tap_table(layout: &StageLayout, states: &TapStates) -> &'static TapTable {
    static TABLE: OnceLock<TapTable> = OnceLock::new();
    TABLE.get_or_init(|| build_table(layout, states))
}

/// Finds the shape of a full tap layer without toes from its slots in insertion
/// order.
pub(super) fn find_shape(table: &TapTable, col: usize, slots: &[u8]) -> Option<usize> {
    let slots = <&[u8; TAP_LAYER]>::try_from(slots).ok()?;
    let has_toe = slots
        .iter()
        .any(|&slot| usize::from(slot) % FOOT_SLOTS >= SINGLE_COLS);
    if has_toe {
        return None;
    }
    table.codes.binary_search(&layer_code(col, slots)).ok()
}

/// Estimates the arena length for a chart: one word per tap inside a run, and
/// whole layers for other rows and the taps that settle back into a run.
pub(super) fn estimate_nodes(rows: &[Row]) -> usize {
    let mut settling = SETTLE_ROWS;
    let mut nodes = 1 + SETTLE_NODES;
    for row in rows {
        if !is_plain_tap(row) {
            nodes += GENERAL_NODES + usize::from(settling == 0) * SETTLE_NODES;
            settling = SETTLE_ROWS;
        } else if settling == 0 {
            nodes += 1;
        } else {
            settling -= 1;
        }
    }
    // Slack for charts with larger layers, which would otherwise regrow once.
    nodes + nodes / 4
}

fn with_footswitch(tap: &TapMove, footswitch: f32) -> (FootLanes, FootLanes) {
    let (mut cross, mut same) = (tap.cross, tap.same);
    let charge = |cost: &mut f32| *cost = charge_footswitch(*cost, footswitch, tap.side);
    let lane = usize::from(tap.tapped_lane);
    if lane == UNPLACED {
        cross.as_flattened_mut().iter_mut().for_each(charge);
    } else {
        let switches = same.iter_mut().map(|lanes| &mut lanes[lane]);
        switches.for_each(charge);
    }
    (cross, same)
}

#[inline(always)]
fn edge_costs(costs: &[f32; TAP_LAYER], fixed: &FootLanes, step: [f32; LANES]) -> [f32; TAP_LAYER] {
    let fixed = fixed.as_flattened();
    std::array::from_fn(|slot| costs[slot] + (fixed[slot] + step[slot % LANES]))
}

/// Solves consecutive plain taps from `start` on, beginning at a precomputed
/// layer. Returns the first unsolved row.
pub(super) fn solve_tap_run(
    g: &mut StepParityGenerator,
    table: &TapTable,
    mut shape: usize,
    start: usize,
) -> usize {
    let code = table.codes[shape];
    let mut costs = [0.0; TAP_LAYER];
    for (rank, link) in g.prev_links.iter().enumerate() {
        costs[code_slot(code, rank)] = link.cost;
    }

    // Only the first word of a run names a shape, which tells backtracking how
    // to leave the run.
    let mut entry = (shape as u32 + 1) << ENTRY_SHIFT;
    let mut last_col = (code >> (3 * TAP_LAYER)) as usize;
    let mut last = &g.rows[start - 1];
    let mut solved = start;
    for row in &g.rows[start..] {
        if !continues_run(row, last) {
            break;
        }
        let elapsed = row.second - last.second;
        let col = row.note_mask.trailing_zeros() as usize % SINGLE_COLS;
        let tap = &table.moves[last_col][col];
        let tags = &table.tags[shape];

        let mut step = tap.reach.map(|distance| distance / elapsed);
        let mut same_step = std::mem::take(&mut step[UNPLACED]);
        if col == last_col {
            same_step += tap_jack_cost(elapsed);
        }
        let footswitch = tap_footswitch_cost(elapsed);
        let (cross, same) = if footswitch == 0.0 {
            (tap.cross, tap.same)
        } else {
            with_footswitch(tap, footswitch)
        };
        let cross = edge_costs(&costs, &cross, step);
        let same = edge_costs(&costs, &same, [same_step; LANES]);

        let pick =
            |edges: &[f32; TAP_LAYER], slot: usize| rank_cost(edges[slot], u32::from(tags[slot]));
        let last_lane = usize::from(tap.last_lane) % LANES;
        let tapped_lane = usize::from(tap.tapped_lane) % LANES;
        costs = tap.source.map(|slot| same[usize::from(slot) % TAP_LAYER]);
        let mut word = std::mem::take(&mut entry);
        for foot in 0..2 {
            let (own, other) = (foot * LANES, (1 - foot) * LANES);
            let unplaced = pick(&same, own + tapped_lane).min(pick(&same, own + UNPLACED));
            let mut crossed = pick(&cross, other)
                .min(pick(&cross, other + 1))
                .min(pick(&cross, other + 2).min(pick(&cross, other + 3)));
            // A repeated column merges both groups into the unplaced lane.
            if last_lane == UNPLACED {
                crossed = crossed.min(unplaced);
            }
            costs[own + UNPLACED] = ranked_cost(unplaced);
            costs[own + last_lane] = ranked_cost(crossed);
            word |= ((unplaced as u32 % 8) | ((crossed as u32 % 8) << 3)) << (foot * FOOT_BITS);
        }
        g.single_nodes.push(word);
        shape = usize::from(table.next[shape][col]);
        (last, last_col) = (row, col);
        solved += 1;
    }

    if solved == start {
        return solved;
    }
    let code = table.codes[shape];
    for (rank, link) in g.prev_links.iter_mut().enumerate() {
        let slot = code_slot(code, rank);
        link.cost = costs[slot];
        let exit = RUN_EXIT + (rank * TAP_LAYER + slot) as u32;
        g.single_nodes
            .push(SLOT_KEYS[last_col][slot] | exit << SINGLE_PRED_SHIFT);
    }
    solved
}

/// Follows the solved path back through a run, from its written-out node `cur`
/// for row `end - 1`, storing each row's key from `keys_at` on. Those words lie
/// past the run words still to be read. Returns the run's first row and the node
/// solved before it.
pub(super) fn backtrack_run(
    g: &mut StepParityGenerator,
    table: &TapTable,
    keys_at: usize,
    cur: usize,
    end: usize,
) -> (usize, usize) {
    let exit = (g.single_nodes[cur] >> SINGLE_PRED_SHIFT) as usize % (TAP_LAYER * TAP_LAYER);
    let mut slot = exit % TAP_LAYER;
    let mut index = cur - exit / TAP_LAYER;
    let mut row = end;
    let tapped = |row: usize| g.rows[row].note_mask.trailing_zeros() as usize % SINGLE_COLS;
    let mut col = tapped(row - 1);
    loop {
        index -= 1;
        row -= 1;
        g.single_nodes[keys_at + row] = SLOT_KEYS[col][slot];
        let last_col = tapped(row - 1);
        let tap = &table.moves[last_col][col];
        let word = g.single_nodes[index];
        let (won, lane) = (word >> (slot / LANES * FOOT_BITS), slot % LANES);
        slot = if lane == usize::from(tap.last_lane) {
            (won >> 3) as usize % TAP_LAYER
        } else if lane == UNPLACED {
            won as usize % TAP_LAYER
        } else {
            usize::from(tap.source[slot])
        };
        col = last_col;
        if let Some(shape) = (word >> ENTRY_SHIFT).checked_sub(1) {
            let rank = usize::from(table.tags[shape as usize][slot]) / TAP_LAYER;
            return (row, index - TAP_LAYER + rank);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{dance_single_cache, parity_gen};
    use super::*;

    #[test]
    fn tap_tables_stay_compact() {
        let g = parity_gen(dance_single_cache(), false);
        let table = g.tap_table.expect("dance-single has a tap table");
        assert_eq!(size_of::<TapMove>(), 96);
        assert!(size_of::<TapTable>() <= 4_096);
        assert!(table.codes.is_sorted_by(|a, b| a < b));
    }
}
