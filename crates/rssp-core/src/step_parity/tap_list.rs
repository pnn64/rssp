// Plain-tap rows over layers without toes or holds, for four and eight columns.
//
// After a tap, one foot rests on the tapped column and the other is on a
// remaining column or unplaced, so a layer has at most 16 states. Each is named
// by a slot: `foot * 8 + other`, where `other` repeats the tapped column when the
// other foot is unplaced. Tabulated edges then replace key building, hashing,
// and geometry. States keep the general loop's insertion order and costs are
// added in its order, so path ties and rounding stay identical.
//
// The table lives in its layout's process-lifetime cache: 16 KiB for doubles and
// 4 KiB for singles, built once, immutable, and read without locks.
use super::{
    DOUBLESTEP_WEIGHT, FOOT_MASKS, INVALID_COLUMN, LayerLink, MAX_COLUMNS, NUM_FEET, Row,
    SIDESWITCH_WEIGHT, SPIN_WEIGHT, StageLayout, StepParityGenerator, StepParityNode, TAP_FEET,
    calc_facing_cost, foot_idx, layout_cols, layout_movement_cost, spin_class, state_from_key,
    state_new, tap_footswitch_cost, tap_jack_cost,
};
use super::{SINGLE_PRED_SHIFT, SINGLE_STATE_MASK, tap_run};

pub(super) const TAP_SLOTS: usize = 2 * MAX_COLUMNS;
// Shorter gaps could overflow the movement cost. They take the general loop.
const MIN_ELAPSED: f32 = 1.0e-6;
// Far above any reachable path cost, and low enough that sums stay finite.
const MAX_ENTRY_COST: f32 = 1.0e30;

// Step codes 0..=7 name the moved foot's previous column.
const CODE_UNPLACED: usize = 8;
const CODE_JACK: usize = 9;
const STEP_CODES: usize = 16;

#[derive(Clone, Copy, Default)]
pub(super) struct TapEdge {
    /// Doublestep, facing, spin, and sideswitch costs.
    pub(super) cost: f32,
    pub(super) slot: u8,
    code: u8,
    // Whether the foot replaces the other foot on the tapped column.
    switch: bool,
}

/// Edges for one previous and one tapped column, by slot and tapping foot.
pub(super) type TapEdges = [[TapEdge; 2]; TAP_SLOTS];

fn tap_edge(layout: &StageLayout, last: usize, col: usize, slot: usize, foot: usize) -> TapEdge {
    let (resting, other) = (slot / MAX_COLUMNS, slot % MAX_COLUMNS);
    let feet = |resting: usize, on: usize, other: usize| {
        let mut state = state_new();
        state.where_the_feet_are = [INVALID_COLUMN; NUM_FEET];
        state.where_the_feet_are[foot_idx(TAP_FEET[resting])] = on as i8;
        if other != on {
            state.where_the_feet_are[foot_idx(TAP_FEET[1 - resting])] = other as i8;
        }
        state
    };
    let from = feet(resting, last, other);
    let repeats = foot == resting;
    // The foot left behind is unplaced when the tap lands on its column.
    let left = if repeats && other != last {
        other
    } else if repeats {
        col
    } else {
        last
    };
    let to = feet(foot, col, left);
    let source = from.where_the_feet_are[foot_idx(TAP_FEET[foot])];
    let switch = if repeats {
        other == col && last != col
    } else {
        last == col
    };

    let mut cost = 0.0;
    if repeats && last != col {
        cost += DOUBLESTEP_WEIGHT;
    }
    cost += calc_facing_cost(layout, &to);
    if spin_class(layout, &from, false) + spin_class(layout, &to, true) == 3 {
        cost += SPIN_WEIGHT;
    }
    if switch && layout.side_mask & 1 << col != 0 {
        cost += SIDESWITCH_WEIGHT;
    }
    TapEdge {
        cost,
        slot: (foot * MAX_COLUMNS + left) as u8,
        code: if repeats && last == col {
            CODE_JACK
        } else if source == INVALID_COLUMN {
            CODE_UNPLACED
        } else {
            source as usize
        } as u8,
        switch,
    }
}

pub(super) fn tap_edges(layout: &StageLayout) -> Box<[TapEdges]> {
    let cols = layout_cols(layout);
    (0..cols * cols)
        .map(|index| {
            std::array::from_fn(|slot| {
                std::array::from_fn(|foot| {
                    if slot % MAX_COLUMNS < cols {
                        tap_edge(layout, index / cols, index % cols, slot, foot)
                    } else {
                        TapEdge::default()
                    }
                })
            })
        })
        .collect()
}

/// The packed state key of a slot after a tap on `col`.
const fn slot_key(col: usize, slot: usize) -> u32 {
    let (foot, other) = (slot / MAX_COLUMNS, slot % MAX_COLUMNS);
    let (resting, moved) = (TAP_FEET[foot], TAP_FEET[1 - foot]);
    let mut key = (resting as u32) << (3 * col) | (FOOT_MASKS[foot_idx(resting)] as u32) << 24;
    if other != col {
        key |= (moved as u32) << (3 * other);
    }
    key
}

/// Keys of every slot by tapped column.
const SLOT_KEYS: [[u32; TAP_SLOTS]; MAX_COLUMNS] = {
    let mut keys = [[0; TAP_SLOTS]; MAX_COLUMNS];
    let mut index = 0;
    while index < MAX_COLUMNS * TAP_SLOTS {
        keys[index / TAP_SLOTS][index % TAP_SLOTS] = slot_key(index / TAP_SLOTS, index % TAP_SLOTS);
        index += 1;
    }
    keys
};

#[inline(always)]
pub(super) const fn is_plain_tap(row: &Row) -> bool {
    row.note_mask.is_power_of_two()
        && row.note_count < 2
        && row.hold_mask | row.mine_mask | row.fake_mine_mask == 0
}

/// Whether tabulated edges cover the tap on `row` after `last`.
#[inline(always)]
pub(super) fn continues_run(row: &Row, last: &Row) -> bool {
    is_plain_tap(row)
        && !last.has_live_hold
        && (MIN_ELAPSED..f32::INFINITY).contains(&(row.second - last.second))
}

/// Slow taps charge a footswitch between the fixed costs and the sideswitch.
/// Fixed costs on switch edges are small whole numbers, because the replaced foot
/// leaves no facing cost, so taking the sideswitch out again is exact.
#[inline(always)]
pub(super) fn charge_footswitch(cost: f32, footswitch: f32, side: f32) -> f32 {
    (cost - side) + footswitch + side
}

/// Orders finite, nonnegative costs by value, then by the lower tag.
#[inline(always)]
pub(super) fn rank_cost(cost: f32, tag: u32) -> u64 {
    u64::from(cost.to_bits()) << 32 | u64::from(tag)
}

#[inline(always)]
pub(super) fn ranked_cost(rank: u64) -> f32 {
    f32::from_bits((rank >> 32) as u32)
}

// Solving writes each edge's slot before knowing whether it is new, so a full
// layer needs room for one write past its end.
const LISTED_SLOTS: usize = 2 * TAP_SLOTS;

struct TapLayer {
    slots: [u8; LISTED_SLOTS],
    costs: [f32; TAP_SLOTS],
    len: usize,
}

// Names each state of the last solved layer, unless one needs the general loop.
fn read_layer<const COLS: usize>(
    g: &StepParityGenerator,
    prev_start: usize,
    last_col: usize,
) -> Option<TapLayer> {
    let mut layer = TapLayer {
        slots: [0; LISTED_SLOTS],
        costs: [0.0; TAP_SLOTS],
        len: g.prev_links.len(),
    };
    if layer.len > TAP_SLOTS {
        return None;
    }
    for (index, link) in g.prev_links.iter().enumerate() {
        let key = if COLS == 4 {
            g.single_nodes[prev_start + index] & SINGLE_STATE_MASK
        } else {
            g.double_nodes[prev_start + index].state_key
        };
        let feet = state_from_key::<COLS>(key).where_the_feet_are;
        let foot = usize::from(key >> 24 != 1);
        let other = feet[foot_idx(TAP_FEET[1 - foot])];
        let slot = foot * MAX_COLUMNS
            + if other == INVALID_COLUMN {
                last_col
            } else {
                other as usize
            };
        if SLOT_KEYS[last_col][slot] != key || !(0.0..MAX_ENTRY_COST).contains(&link.cost) {
            return None;
        }
        layer.slots[index] = slot as u8;
        layer.costs[index] = link.cost;
    }
    Some(layer)
}

/// Solves consecutive plain taps after row `start - 1`, which must be a plain tap
/// solved into the layer at `prev_start`. Returns the first unsolved row, the
/// start of the last layer, and for singles the shape that lets a run take over.
pub(super) fn solve_taps<const COLS: usize>(
    g: &mut StepParityGenerator,
    start: usize,
    mut prev_start: usize,
) -> Option<(usize, usize, Option<usize>)> {
    let mut last = &g.rows[start - 1];
    let mut last_col = last.note_mask.trailing_zeros() as usize % COLS;
    let mut layer = read_layer::<COLS>(g, prev_start, last_col)?;
    let shape_of = |layer: &TapLayer, col: usize| {
        let table = g.tap_table.filter(|_| COLS == 4)?;
        let slots = <&[u8; tap_run::TAP_LAYER]>::try_from(&layer.slots[..layer.len]).ok()?;
        tap_run::find_shape(table, col, slots)
    };
    let mut shape = shape_of(&layer, last_col);
    let mut solved = start;

    for row in &g.rows[start..] {
        if shape.is_some() || !continues_run(row, last) {
            break;
        }
        let elapsed = row.second - last.second;
        let col = row.note_mask.trailing_zeros() as usize % COLS;
        let edges = &g.tap_edges[last_col * COLS + col];
        let mut step = [0.0; STEP_CODES];
        for (from, cost) in step.iter_mut().enumerate().take(COLS) {
            *cost = layout_movement_cost(g.layout, col, from) / elapsed;
        }
        step[CODE_JACK] = tap_jack_cost(elapsed);
        let footswitch = tap_footswitch_cost(elapsed);
        let side = f32::from(u8::from(g.layout.side_mask & row.note_mask != 0)) * SIDESWITCH_WEIGHT;

        let mut best = [u64::MAX; TAP_SLOTS];
        let mut next = TapLayer {
            slots: [0; LISTED_SLOTS],
            costs: [0.0; TAP_SLOTS],
            len: 0,
        };
        let mut seen = 0u32;
        for index in 0..layer.len {
            for edge in &edges[usize::from(layer.slots[index]) % TAP_SLOTS] {
                let mut fixed = edge.cost;
                if footswitch != 0.0 && edge.switch {
                    fixed = charge_footswitch(fixed, footswitch, side);
                }
                let cost = layer.costs[index] + (fixed + step[usize::from(edge.code) % STEP_CODES]);
                let slot = usize::from(edge.slot) % TAP_SLOTS;
                best[slot] = best[slot].min(rank_cost(cost, index as u32));
                // Record the slot, and keep it only on its first appearance.
                next.slots[next.len % LISTED_SLOTS] = edge.slot;
                next.len += usize::from(seen & 1 << slot == 0);
                seen |= 1 << slot;
            }
        }

        let next_start = prev_start + layer.len;
        for index in 0..next.len {
            let slot = usize::from(next.slots[index]);
            let pred = best[slot] as u32;
            next.costs[index] = ranked_cost(best[slot]);
            let state_key = SLOT_KEYS[col][slot];
            if COLS == 4 {
                let delta = (layer.len + index) as u32 - pred;
                g.single_nodes.push(state_key | delta << SINGLE_PRED_SHIFT);
            } else {
                g.double_nodes.push(StepParityNode {
                    state_key,
                    pred: prev_start as u32 + pred,
                });
            }
        }
        (layer, prev_start) = (next, next_start);
        (last, last_col) = (row, col);
        shape = shape_of(&layer, col);
        solved += 1;
    }

    g.prev_links.clear();
    let costs = layer.costs[..layer.len].iter();
    g.prev_links.extend(costs.map(|&cost| LayerLink { cost }));
    Some((solved, prev_start, shape))
}

#[cfg(test)]
mod tests {
    use super::super::{dance_double_cache, dance_single_cache};
    use super::*;

    #[test]
    fn switch_costs_split_exactly() {
        for cache in [dance_single_cache(), dance_double_cache()] {
            let edges = cache.tap_edges.as_flattened().as_flattened();
            for edge in edges.iter().filter(|edge| edge.switch) {
                assert_eq!(edge.cost.fract(), 0.0);
                assert!(edge.cost < 4096.0);
            }
        }
    }

    #[test]
    fn edges_reach_the_states_of_the_general_loop() {
        for (index, edges) in dance_single_cache().tap_edges.iter().enumerate() {
            let (last, col) = (index / 4, index % 4);
            for (slot, pair) in edges.iter().enumerate() {
                if slot % MAX_COLUMNS >= 4 {
                    continue;
                }
                for (edge, foot) in pair.iter().zip(TAP_FEET) {
                    let key =
                        super::super::parity_result_tap_key4(SLOT_KEYS[last][slot], foot, col);
                    assert_eq!(SLOT_KEYS[col][usize::from(edge.slot)], key);
                }
            }
        }
    }
}
