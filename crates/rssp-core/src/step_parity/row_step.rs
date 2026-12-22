// One dynamic-programming step for rows outside a precomputed tap run.
//
// Everything a foot placement determines on its own is tabulated once per
// layout, and everything an initial state determines is derived once per state.
// Each edge then combines the two with a few mask operations. Costs are added in
// ITGmania's order so rounding and path ties stay identical.
use super::{
    BRACKETJACK_WEIGHT, BRACKETTAP_WEIGHT, DOUBLESTEP_WEIGHT, FOOT_MASKS, FOOTSWITCH_WEIGHT, Foot,
    FootPlacement, HOLDSWITCH_WEIGHT, INVALID_COLUMN, LEFT_FOOT_MASK, LayerLink, MAX_COLUMNS,
    MINE_WEIGHT, MISSED_FOOTSWITCH_WEIGHT, NUM_FEET, OTHER_FOOT_IDXS, PERM_TOTALS, RIGHT_FOOT_MASK,
    Row, RowCostCtx, RowMapProbe, SIDESWITCH_WEIGHT, SLOW_BRACKET_THRESHOLD, SLOW_BRACKET_WEIGHT,
    SLOW_FOOTSWITCH_IGNORE, SLOW_FOOTSWITCH_THRESHOLD, SPIN_WEIGHT, StageLayout,
    StepParityGenerator, calc_facing_cost, calc_twisted_foot_cost, foot_idx, layout_cols,
    layout_hold_switch_cost, layout_movement_cost, parity_add_node, parity_set_pred,
    parity_state_key, permute_row, row_map_insert_at, row_map_probe, spin_class, state_from_key,
    state_new, tap_jack_cost,
};

// Four feet over at least four columns allow at most 4! placements.
const MAX_PLACEMENTS: usize = 24;
// Column fields of a packed state key.
const COLUMN_BITS: u32 = 0x00ff_ffff;

/// The row-independent facts of one foot placement.
#[derive(Clone, Copy)]
pub(super) struct Placement {
    // Placed feet in their key columns, and the key bits of those columns.
    key: u32,
    fields: u32,
    // Column of each foot, as in `State::where_the_feet_are`.
    hit: [i8; NUM_FEET],
    feet: u8,
    left_cols: u8,
    right_cols: u8,
    hit_word: u32,
    twisted: f32,
}

pub(super) struct PlacementTable {
    values: Box<[Placement]>,
    // Start and end in `values` by active mask, then the empty placement.
    ranges: [(u16, u16); 256],
}

const fn column_bit(column: i8) -> u8 {
    // An invalid column shifts its bit out of the narrowed mask.
    (1u32 << (column as u32 & 31)) as u8
}

const fn column_field(column: i8) -> u32 {
    (0b111u64 << (3 * (column as u32 & 15))) as u32 & COLUMN_BITS
}

fn placement_new(layout: &StageLayout, feet: &FootPlacement) -> Placement {
    let mut out = Placement {
        key: 0,
        fields: 0,
        hit: [INVALID_COLUMN; NUM_FEET],
        feet: 0,
        left_cols: 0,
        right_cols: 0,
        hit_word: 0,
        twisted: 0.0,
    };
    for (column, &foot) in feet.iter().enumerate() {
        if foot == Foot::None {
            continue;
        }
        let mask = FOOT_MASKS[foot_idx(foot)];
        out.key |= (foot as u32) << (3 * column);
        out.fields |= 0b111 << (3 * column);
        out.hit[foot_idx(foot)] = column as i8;
        out.feet |= mask;
        if mask & LEFT_FOOT_MASK != 0 {
            out.left_cols |= 1 << column;
        } else {
            out.right_cols |= 1 << column;
        }
    }
    out.hit_word = feet_word(out.hit);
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
    fn get(&self, mask: u8) -> &[Placement] {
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

// Row costs that no edge changes.
struct RowCosts<const COLS: usize> {
    movement: [[f32; COLS]; COLS],
    footswitch: f32,
    slow_bracket: f32,
    jack: f32,
    bracket_tap: f32,
}

fn row_costs<const COLS: usize>(
    layout: &StageLayout,
    row: &Row,
    ctx: RowCostCtx,
    elapsed: f32,
) -> RowCosts<COLS> {
    let mut movement = [[0.0; COLS]; COLS];
    let mut mask = ctx.active_mask;
    while mask != 0 {
        let to = mask.trailing_zeros() as usize % COLS;
        mask &= mask - 1;
        // Distances are symmetric, so this reads one contiguous table row.
        for (from, cost) in movement[to].iter_mut().enumerate() {
            *cost = layout_movement_cost(layout, to, from) / elapsed;
        }
    }
    let scaled = elapsed - SLOW_FOOTSWITCH_THRESHOLD;
    let slow_window = SLOW_FOOTSWITCH_THRESHOLD..SLOW_FOOTSWITCH_IGNORE;
    RowCosts {
        movement,
        footswitch: if ctx.mine_mask == 0 && slow_window.contains(&elapsed) {
            (scaled / (SLOW_FOOTSWITCH_THRESHOLD + scaled)) * FOOTSWITCH_WEIGHT
        } else {
            0.0
        },
        slow_bracket: if elapsed > SLOW_BRACKET_THRESHOLD && row.note_count >= 2 {
            (elapsed - SLOW_BRACKET_THRESHOLD) * SLOW_BRACKET_WEIGHT
        } else {
            0.0
        },
        jack: tap_jack_cost(elapsed),
        bracket_tap: 1.0 / elapsed,
    }
}

// Facts shared by every edge leaving one initial state.
struct Initial {
    columns: u32,
    feet_at: [i8; NUM_FEET],
    // Feet by column, with nothing placed in the synthetic starting state.
    placed_at: u32,
    // Key bits given up when the heel, toe, or both feet of a side move.
    left_clear: [u32; 4],
    right_clear: [u32; 4],
    left_cols: u8,
    right_cols: u8,
    // Pairs that moved at all, then pairs that moved without holding.
    pair_moved: [bool; 2],
    left_free: bool,
    right_free: bool,
    spin: u8,
}

const fn feet_word(feet: [i8; NUM_FEET]) -> u32 {
    u32::from_le_bytes([feet[1] as u8, feet[2] as u8, feet[3] as u8, feet[4] as u8])
}

#[inline(always)]
fn initial_new<const COLS: usize>(
    g: &StepParityGenerator,
    key: u32,
    is_start: bool,
    spin_class4: &[u8],
) -> Initial {
    let state = if is_start {
        state_new()
    } else {
        state_from_key::<COLS>(key)
    };
    let placed = if is_start {
        [INVALID_COLUMN; NUM_FEET]
    } else {
        state.where_the_feet_are
    };
    let clear = |heel: usize| {
        let (heel, toe) = (column_field(placed[heel]), column_field(placed[heel + 1]));
        [0, heel | toe, toe, heel | toe]
    };
    let free = state.moved_mask & !state.holding_mask;
    Initial {
        columns: key & if COLS == 4 { 0x0fff } else { COLUMN_BITS },
        feet_at: state.where_the_feet_are,
        placed_at: feet_word(placed),
        left_clear: clear(1),
        right_clear: clear(3),
        left_cols: column_bit(placed[1]) | column_bit(placed[2]),
        right_cols: column_bit(placed[3]) | column_bit(placed[4]),
        pair_moved: [
            state.moved_mask & LEFT_FOOT_MASK != 0,
            state.moved_mask & RIGHT_FOOT_MASK != 0,
        ],
        left_free: free & LEFT_FOOT_MASK != 0,
        right_free: free & RIGHT_FOOT_MASK != 0,
        spin: if COLS == 4 {
            spin_class4[key as usize & 0x0fff] & 0b11
        } else {
            spin_class(g.layout, &state, false)
        },
    }
}

// Mask of feet whose byte is equal in both words.
#[inline(always)]
const fn equal_feet(a: u32, b: u32) -> u8 {
    let diff = a ^ b;
    let nonzero = ((diff & 0x7f7f_7f7f) + 0x7f7f_7f7f) | diff;
    let equal = (!nonzero & 0x8080_8080) >> 7;
    (equal.wrapping_mul(0x0102_0408) >> 24) as u8 & 0x0f
}

#[inline(always)]
fn hold_costs(
    layout: &StageLayout,
    initial: &Initial,
    placement: &Placement,
    row: &Row,
    held: u8,
    bracket_tap: f32,
) -> (f32, f32) {
    let mut switch = 0.0;
    let held_cols = row.hold_mask & (placement.left_cols | placement.right_cols);
    let same_side =
        initial.left_cols & placement.left_cols | initial.right_cols & placement.right_cols;
    let mut mask = held_cols & !same_side;
    while mask != 0 {
        let column = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        let foot = (placement.key >> (3 * column)) as usize & 0b111;
        let from = initial.feet_at[foot];
        switch += if from == INVALID_COLUMN {
            HOLDSWITCH_WEIGHT
        } else {
            layout_hold_switch_cost(layout, column, from as usize)
        };
    }
    let mut bracket = 0.0;
    for (pair, moved) in [LEFT_FOOT_MASK, RIGHT_FOOT_MASK]
        .into_iter()
        .zip(initial.pair_moved)
    {
        let one_held = placement.feet & pair == pair && (held & pair).is_power_of_two();
        if one_held {
            bracket += BRACKETTAP_WEIGHT * if moved { bracket_tap } else { 1.0 };
        }
    }
    (switch, bracket)
}

#[inline(always)]
fn movement_cost<const COLS: usize>(
    costs: &RowCosts<COLS>,
    initial: &Initial,
    placement: &Placement,
    moved: u8,
) -> f32 {
    let mut total = 0.0;
    let mut mask = moved;
    while mask != 0 {
        let foot = mask.trailing_zeros() as usize + 1;
        mask &= mask - 1;
        let from = initial.feet_at[foot];
        if from == INVALID_COLUMN {
            continue;
        }
        let to = placement.hit[foot] as usize % COLS;
        let mut cost = costs.movement[to][from as usize % COLS];
        let other = placement.hit[OTHER_FOOT_IDXS[foot]];
        if other != INVALID_COLUMN {
            if other == from {
                continue;
            }
            cost *= 0.2;
        }
        total += cost;
    }
    total
}

/// Relaxes every edge from the previous layer into `next_links`. The map, prune,
/// cost, and update steps stay in one loop so no edge crosses a call boundary.
/// `TAP` rows hold one plain tap, whose heel moves alone, so they compile without
/// the hold, mine, and bracket terms.
#[allow(clippy::too_many_lines)]
pub(super) fn solve_row<const COLS: usize, const TAP: bool>(
    g: &mut StepParityGenerator,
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
    let has_hold = !TAP && ctx.has_hold;
    let mine_mask = if TAP { 0 } else { ctx.mine_mask };
    let facing_cost4 = g.facing_cost4.map_or(&[][..], |costs| &costs[..]);
    let spin_class4 = g.spin_class4.map_or(&[][..], |classes| &classes[..]);
    let costs = row_costs::<COLS>(layout, row, ctx, elapsed);
    let costs_nonnegative = elapsed >= 0.0;
    let doublestep = if prev_row_has_live_hold {
        0.0
    } else {
        DOUBLESTEP_WEIGHT
    };

    let mut held_feet = [0u8; MAX_PLACEMENTS];
    if has_hold {
        for (held, placement) in held_feet.iter_mut().zip(placements) {
            for foot in 1..NUM_FEET {
                let on_hold = row.hold_mask & column_bit(placement.hit[foot]) != 0;
                *held |= FOOT_MASKS[foot] * u8::from(on_hold);
            }
        }
    }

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
        let did_jump = initial.left_free && initial.right_free;

        for (placement, &held) in placements.iter().zip(&held_feet) {
            let held = if TAP { 0 } else { held };
            let in_place = equal_feet(placement.hit_word, initial.placed_at) & placement.feet;
            let moved = placement.feet & !(held & in_place);
            let clear = initial.left_clear[usize::from(moved & 3)]
                | initial.right_clear[usize::from(moved >> 2 & 3)];
            let key = initial.columns & !(clear | placement.fields)
                | placement.key
                | u32::from(moved) << 24
                | u32::from(held) << 28;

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
            let best_cost = g.next_links[index].cost;
            // With nonnegative elapsed time, action costs cannot lower the path cost.
            if costs_nonnegative && init_cost >= best_cost {
                continue;
            }

            let (moved_left, moved_right) =
                (moved & LEFT_FOOT_MASK != 0, moved & RIGHT_FOOT_MASK != 0);
            let one_side = TAP || moved_left != moved_right;
            let repeated = if did_jump { 0 } else { in_place & !held };
            let jacked_left = initial.left_free && repeated & LEFT_FOOT_MASK != 0;
            let jacked_right = initial.right_free && repeated & RIGHT_FOOT_MASK != 0;
            let jacked = jacked_left || jacked_right;

            let mut cost = 0.0;
            let (facing, result_spin) = if COLS == 4 {
                let columns = key as usize & 0x0fff;
                (facing_cost4[columns], spin_class4[columns] >> 2)
            } else {
                let result = state_from_key::<COLS>(key);
                (
                    calc_facing_cost(layout, &result),
                    spin_class(layout, &result, true),
                )
            };
            if mine_mask != 0 {
                let occupied = state_from_key::<COLS>(key).occupied_mask;
                cost += f32::from(u8::from(occupied & mine_mask != 0)) * MINE_WEIGHT;
            }
            if has_hold {
                let (switch, bracket) =
                    hold_costs(layout, &initial, placement, row, held, costs.bracket_tap);
                cost += switch;
                cost += bracket;
            }
            if one_side && !did_jump && held == 0 {
                let side = if moved_left {
                    LEFT_FOOT_MASK
                } else {
                    RIGHT_FOOT_MASK
                };
                let was_free = [initial.right_free, initial.left_free][usize::from(moved_left)];
                if !TAP && jacked && moved == side {
                    cost += BRACKETJACK_WEIGHT;
                }
                if was_free && !jacked {
                    cost += doublestep;
                }
            }
            if !TAP {
                if one_side {
                    cost += costs.slow_bracket;
                }
                cost += placement.twisted;
            }
            cost += facing;
            if initial.spin + result_spin == 3 {
                cost += SPIN_WEIGHT;
            }
            let switched =
                initial.left_cols & placement.right_cols | initial.right_cols & placement.left_cols;
            if switched != 0 {
                cost += costs.footswitch;
            }
            if ctx.side_mask != 0 {
                let mut count = 0u8;
                let mut mask = ctx.side_mask
                    & (initial.left_cols | initial.right_cols)
                    & (placement.left_cols | placement.right_cols);
                while mask != 0 {
                    let shift = mask.trailing_zeros() * 3;
                    mask &= mask - 1;
                    let foot = (initial.columns >> shift) as usize & 0b111;
                    let same = foot as u32 == placement.key >> shift & 0b111;
                    count += u8::from(!same && moved & FOOT_MASKS[foot] == 0);
                }
                cost += f32::from(count) * SIDESWITCH_WEIGHT;
            }
            if mine_mask != 0 && jacked {
                cost += MISSED_FOOTSWITCH_WEIGHT;
            }
            if one_side && jacked {
                cost += costs.jack;
            }
            cost += if TAP {
                let foot = if moved_left { 1 } else { 3 };
                let from = initial.feet_at[foot];
                if from == INVALID_COLUMN {
                    0.0
                } else {
                    costs.movement[placement.hit[foot] as usize % COLS][from as usize % COLS]
                }
            } else {
                movement_cost(&costs, &initial, placement, moved)
            };

            let total = init_cost + cost;
            if total < best_cost {
                g.next_links[index].cost = total;
                parity_set_pred::<COLS>(g, next_start + index, init_id as u32);
            }
        }
    }
}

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
        let row = Row {
            second: 0.0,
            beat: 0.0,
            note_count: 1,
            note_mask: 1 << COLUMN,
            tech_mask: 0,
            hold_mask: 1 << COLUMN,
            mine_mask: 0,
            mine_i32_mask: 0,
            fake_mine_mask: 0,
            has_live_hold: true,
        };
        let is_left = |foot| matches!(foot, Foot::LeftHeel | Foot::LeftToe);
        for foot in FEET {
            let mut feet = [Foot::None; MAX_COLUMNS];
            feet[COLUMN] = foot;
            let placement = placement_new(layout, &feet);
            for from in [Foot::None].into_iter().chain(FEET) {
                let on = |side: bool| u8::from(from != Foot::None && side) << COLUMN;
                let initial = Initial {
                    columns: (from as u32) << (3 * COLUMN),
                    // The switching foot comes from nowhere.
                    feet_at: [INVALID_COLUMN; NUM_FEET],
                    placed_at: feet_word([INVALID_COLUMN; NUM_FEET]),
                    left_clear: [0; 4],
                    right_clear: [0; 4],
                    left_cols: on(is_left(from)),
                    right_cols: on(!is_left(from)),
                    pair_moved: [false; 2],
                    left_free: false,
                    right_free: false,
                    spin: 0,
                };
                let switched = from == Foot::None || is_left(from) != is_left(foot);
                let (cost, _) = hold_costs(layout, &initial, &placement, &row, 0, 1.0);
                assert_eq!(cost, f32::from(u8::from(switched)) * HOLDSWITCH_WEIGHT);
            }
        }
    }
}
