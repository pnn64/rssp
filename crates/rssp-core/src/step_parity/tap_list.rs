// Plain-tap rows on dance-double over layers without toes or holds.
//
// After a tap, one foot rests on the tapped column and the other is on a
// remaining column or unplaced, so a layer has at most 16 states. Each is named
// by a slot: `foot * 8 + other`, where `other` repeats the tapped column when the
// other foot is unplaced. A layer is then two vectors, one for each foot that can
// have tapped. If the same foot taps again, states stay in their slots, but for
// those that the previous and the tapped column stand for. If the other foot does,
// all states of a vector end in the one slot that leaves the first foot behind.
//
// The general loop breaks ties by insertion order, so each state carries a tag that
// orders the layer the same way: those of the edges out of a state are twice its own,
// plus one for the right foot, and a new state has the lowest of the edges into it.
// Costs are added in the general loop's order, so rounding stays identical too. A
// solved row needs one word, for which edges won their merge, and keeps it where
// backtracking stores the row's key. Only the last layer is written out as nodes.
//
// The table lives in its layout's process-lifetime cache: under 9 KiB, built once,
// immutable, and read without locks.
use super::lanes;
use super::lanes::{LANES, Lanes, Words};
use super::tap_run::{FOOTSWITCH_COSTS_FROM, charge_lanes};
use super::{
    DOUBLESTEP_WEIGHT, FOOT_MASKS, INVALID_COLUMN, LayerLink, MAX_COLUMNS, NUM_FEET, Row,
    SIDESWITCH_WEIGHT, SLOW_FOOTSWITCH_IGNORE, SPIN_WEIGHT, StageLayout, StepParityGenerator,
    StepParityNode, TAP_FEET, calc_facing_cost, foot_idx, is_within, layout_movement_cost,
    spin_class, state_new, tap_footswitch_cost, tap_jack_cost,
};

const TAP_SLOTS: usize = 2 * MAX_COLUMNS;
// Shorter gaps could overflow the movement cost. They take the general loop.
const MIN_ELAPSED: f32 = 1.0e-6;
// Far above any reachable path cost, and low enough that sums stay finite.
pub(super) const MAX_ENTRY_COST: f32 = 1.0e30;

// Nodes written out after a run have this in place of a predecessor, above their rank
// and slot. The node before them holds the length of the run and the layer before it.
pub(super) const TAPS_EXIT: u32 = 1 << 31;
// Tags double with every row. For this many they stay apart from those of states that
// are not there, which begin with all bits set.
const MAX_AGE: usize = 24;

const ALL: u32 = u32::MAX;

/// Fixed costs of tapping one column after another, by the foot that tapped last and
/// the column of the other: with that other foot, or with the same one again.
#[derive(Clone, Copy)]
#[repr(C, align(32))]
struct Move {
    cross: [Words; 2],
    same: [Words; 2],
}

pub(super) struct DoubleTaps {
    // By the last and the tapped column.
    moves: [[Move; MAX_COLUMNS]; MAX_COLUMNS],
    // Movement onto each column by the one it starts from.
    reach: [Words; MAX_COLUMNS],
}

/// Doublestep, facing, spin, and sideswitch costs.
fn fixed_cost(layout: &StageLayout, last: usize, col: usize, slot: usize, foot: usize) -> f32 {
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

    let mut cost = 0.0;
    if repeats && last != col {
        cost += DOUBLESTEP_WEIGHT;
    }
    cost += calc_facing_cost(layout, &to);
    if spin_class(layout, &from, false) + spin_class(layout, &to, true) == 3 {
        cost += SPIN_WEIGHT;
    }
    if is_switch(last, col, other, repeats) && layout.side_mask & 1 << col != 0 {
        cost += SIDESWITCH_WEIGHT;
    }
    cost
}

/// Whether the foot replaces the other foot on the tapped column.
const fn is_switch(last: usize, col: usize, other: usize, repeats: bool) -> bool {
    if repeats {
        other == col && last != col
    } else {
        last == col
    }
}

pub(super) fn double_taps(layout: &StageLayout) -> DoubleTaps {
    let costs = |last: usize, col: usize, swap: usize| {
        std::array::from_fn(|resting| {
            std::array::from_fn(|other| {
                let slot = resting * MAX_COLUMNS + other;
                fixed_cost(layout, last, col, slot, resting ^ swap).to_bits()
            })
        })
    };
    DoubleTaps {
        moves: std::array::from_fn(|last| {
            std::array::from_fn(|col| Move {
                cross: costs(last, col, 1),
                same: costs(last, col, 0),
            })
        }),
        reach: std::array::from_fn(|col| {
            std::array::from_fn(|from| layout_movement_cost(layout, col, from).to_bits())
        }),
    }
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
static SLOT_KEYS: [[u32; TAP_SLOTS]; MAX_COLUMNS] = {
    let mut keys = [[0; TAP_SLOTS]; MAX_COLUMNS];
    let mut index = 0;
    while index < MAX_COLUMNS * TAP_SLOTS {
        keys[index / TAP_SLOTS][index % TAP_SLOTS] = slot_key(index / TAP_SLOTS, index % TAP_SLOTS);
        index += 1;
    }
    keys
};

/// The lane of each column. Aligned so that none spans two cache lines.
#[repr(align(64))]
struct On([Words; MAX_COLUMNS]);
static ON: On = {
    let mut on = [[0; LANES]; MAX_COLUMNS];
    let mut col = 0;
    while col < MAX_COLUMNS {
        on[col][col] = ALL;
        col += 1;
    }
    On(on)
};

#[inline(always)]
pub(super) fn is_plain_tap(row: &Row) -> bool {
    const _: () = assert!(size_of::<Row>() == 16);
    const _: () = assert!(std::mem::offset_of!(Row, note_count) == 8);
    const _: () = assert!(std::mem::offset_of!(Row, note_mask) == 9);
    const _: () = assert!(std::mem::offset_of!(Row, hold_mask) == 10);
    const _: () = assert!(std::mem::offset_of!(Row, mine_mask) == 12);
    const _: () = assert!(std::mem::offset_of!(Row, fake_mine_mask) == 14);
    // Require `note_count < 2` (bits 1..8 zero) and `hold_mask | mine_mask | fake_mine_mask == 0`.
    const FORBIDDEN: u64 = 0x00ff_00ff_00ff_00fe;
    // SAFETY: `Row` is 16 bytes `#[repr(C)]` and `note_count` sits at offset 8, so
    // reading 8 bytes from `&row.note_count` stays strictly within `row`.
    let meta = unsafe { std::ptr::from_ref(&row.note_count).cast::<u64>().read_unaligned() };
    let note_mask = (meta >> 8) as u8;
    (meta & FORBIDDEN == 0) && note_mask.is_power_of_two()
}

/// Whether movement over this time has a finite, nonnegative cost.
#[inline(always)]
pub(super) const fn solvable_gap(elapsed: f32) -> bool {
    is_within(elapsed, MIN_ELAPSED, f32::INFINITY)
}

/// Whether tabulated edges cover the tap on `row` after `last`.
#[inline(always)]
pub(super) fn continues_run(row: &Row, last: &Row) -> bool {
    is_plain_tap(row) && !last.has_live_hold && solvable_gap(row.second - last.second)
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

#[inline(always)]
const fn tapped_column(row: &Row) -> usize {
    row.note_mask.trailing_zeros() as usize % MAX_COLUMNS
}

/// A layer by the foot that tapped. States that are not there cost infinitely much.
#[derive(Clone, Copy)]
struct Layer<V> {
    costs: [V; 2],
    tags: [V; 2],
}

/// Reads the last solved layer, unless one of its states needs the general loop.
#[inline(always)]
fn read_layer<V: Lanes>(
    g: &StepParityGenerator,
    prev_start: usize,
    last: usize,
) -> Option<Layer<V>> {
    let mut costs = [[f32::INFINITY.to_bits(); LANES]; 2];
    let mut tags = [[ALL; LANES]; 2];
    if g.prev_links.len() > TAP_SLOTS {
        return None;
    }
    let states = g.double_nodes[prev_start..].iter().zip(&g.prev_links);
    for (rank, (node, link)) in states.enumerate() {
        let key = node.state_key;
        let foot = usize::from(key >> 24 != 1);
        let others = key & 0x00ff_ffff & !(0b111 << (3 * last));
        let other = if others == 0 {
            last
        } else {
            others.trailing_zeros() as usize / 3 % MAX_COLUMNS
        };
        let is_known = SLOT_KEYS[last][foot * MAX_COLUMNS + other] == key;
        if !is_known || !(0.0..MAX_ENTRY_COST).contains(&link.cost) {
            return None;
        }
        costs[foot][other] = link.cost.to_bits();
        tags[foot][other] = rank as u32;
    }
    Some(Layer {
        costs: [V::load(&costs[0]), V::load(&costs[1])],
        tags: [V::load(&tags[0]), V::load(&tags[1])],
    })
}

#[inline(always)]
fn lowest_cost<V: Lanes>(costs: V) -> V {
    let lowest = costs.lowest();
    lowest.min(lowest.swap_halves())
}

#[inline(always)]
fn lowest_tag<V: Lanes>(tags: V) -> V {
    let lowest = tags.least_of_half();
    lowest.least(lowest.swap_halves())
}

/// The tags in the lanes of `mask`, and all bits elsewhere.
#[inline(always)]
fn tags_in<V: Lanes>(mask: V, tags: V) -> V {
    V::splat(ALL).without(mask).or(tags)
}

/// Costs and tags of edges by the slot they leave.
type Edges<V> = (V, V);

/// The states in which `foot` tapped, from the edges of that foot after it tapped last
/// too and of the other one after that did. Also returns a bit for each edge that won
/// its merge: those of the first kind in the second byte, and of the other in the first.
#[inline(always)]
fn merge_edges<V: Lanes>(
    foot: u32,
    (same, same_tags): Edges<V>,
    (cross, cross_tags): Edges<V>,
    (on_last, on_col): (V, V),
    repeats: bool,
) -> (V, V, u32) {
    // The other foot leaves this one alone on its column, or unplaced.
    let mut crossed = lowest_cost(cross);
    let from = lowest_tag(tags_in(cross.equals(crossed), cross_tags));
    let mut first_crossed = lowest_tag(cross_tags);
    let mut won = cross_tags.equals(from).mask_bits();

    // A foot on the tapped column is replaced, and then on none like those that the
    // previous column stood for.
    let merging = on_last.or(on_col);
    let costs = V::splat_cost(f32::INFINITY).or_else(merging, same);
    let mut stayed = lowest_cost(costs);
    let mut stayed_from = lowest_tag(tags_in(costs.equals(stayed), same_tags));
    let mut first_stayed = lowest_tag(tags_in(merging, same_tags));

    // On a repeated column both kinds end in one slot.
    if repeats {
        let lower = crossed.min(stayed);
        stayed_from =
            tags_in(crossed.equals(lower), from).least(tags_in(stayed.equals(lower), stayed_from));
        first_stayed = first_stayed.least(first_crossed);
        (crossed, stayed, first_crossed) = (lower, lower, first_stayed);
    }
    won |= same_tags.equals(stayed_from).mask_bits() << LANES;

    let costs = same.or_else(on_col, stayed).or_else(on_last, crossed);
    let tags = same_tags.or_else(on_col, first_stayed);
    let tags = tags.or_else(on_last, first_crossed);
    (costs, tags.shift_up::<1>().or(V::splat(foot)), won)
}

/// The layer after a tap on `col` with the last one on `last`, and the edges that won,
/// by foot as from `merge_edges`.
#[inline(always)]
fn solve_tap<V: Lanes>(
    table: &DoubleTaps,
    layer: Layer<V>,
    (last, col): (usize, usize),
    side: f32,
    elapsed: f32,
) -> (Layer<V>, u32) {
    let Move { cross, same } = &table.moves[last][col];
    let (on_last, on_col) = (V::load(&ON.0[last]), V::load(&ON.0[col]));
    let repeats = last == col;
    let reach = &table.reach[col];
    let quot = V::load(reach).div(V::splat_cost(elapsed));
    // Coming from nowhere costs nothing.
    let cross_step = quot.without(on_last);
    let same_step = if repeats {
        V::splat_cost(tap_jack_cost(elapsed))
    } else {
        quot.splat_lane8(last)
    };

    let (cross_fixed, same_fixed) =
        if is_within(elapsed, FOOTSWITCH_COSTS_FROM, SLOW_FOOTSWITCH_IGNORE) {
            let footswitch = tap_footswitch_cost(elapsed);
            let mut cf = [V::load(&cross[0]), V::load(&cross[1])];
            let mut sf = [V::load(&same[0]), V::load(&same[1])];
            let (switches, on) = if repeats {
                (&mut cf, V::splat(ALL))
            } else {
                (&mut sf, on_col)
            };
            *switches = [
                charge_lanes(switches[0], footswitch, side, on),
                charge_lanes(switches[1], footswitch, side, on),
            ];
            (cf, sf)
        } else {
            (
                [V::load(&cross[0]), V::load(&cross[1])],
                [V::load(&same[0]), V::load(&same[1])],
            )
        };

    let Layer { costs, tags } = layer;
    let cross = [
        costs[0].add(cross_fixed[0].add(cross_step)),
        costs[1].add(cross_fixed[1].add(cross_step)),
    ];
    let same = [
        costs[0].add(same_fixed[0].add(same_step)),
        costs[1].add(same_fixed[1].add(same_step)),
    ];
    let on = (on_last, on_col);
    let left = merge_edges(0, (same[0], tags[0]), (cross[1], tags[1]), on, repeats);
    let right = merge_edges(1, (same[1], tags[1]), (cross[0], tags[0]), on, repeats);
    let layer = Layer {
        costs: [left.0, right.0],
        tags: [left.1, right.1],
    };
    (layer, left.2 | right.2 << (2 * LANES))
}

/// Numbers the states of a layer in insertion order. Others have all bits set.
#[inline(always)]
fn ranks<V: Lanes>(layer: &Layer<V>) -> [V; 2] {
    let [left, right] = layer.tags;
    // Each state comes after those with tags up to its own, itself among them. They are
    // counted down, as masks are minus one.
    let (mut ranks, all) = ([V::splat(0); 2], V::splat(ALL));
    for tags in [left.store(), right.store()] {
        for tag in tags {
            let tag = V::splat(tag);
            ranks[0] = ranks[0].plus(tag.least(left).equals(tag));
            ranks[1] = ranks[1].plus(tag.least(right).equals(tag));
        }
    }
    let absent = V::splat_cost(f32::INFINITY);
    [
        ranks[0].xor(all).or(layer.costs[0].equals(absent)),
        ranks[1].xor(all).or(layer.costs[1].equals(absent)),
    ]
}

#[inline(always)]
fn solve_taps_in<V: Lanes>(
    g: &mut StepParityGenerator,
    table: &DoubleTaps,
    start: usize,
    prev_start: usize,
) -> Option<(usize, usize)> {
    let mut last = &g.rows[start - 1];
    let mut last_col = tapped_column(last);
    let mut layer = read_layer::<V>(g, prev_start, last_col)?;
    let mut age = 0;
    let mut solved = start;
    for (row, word) in g.rows[start..].iter().zip(&mut g.single_nodes[start..]) {
        if !continues_run(row, last) {
            break;
        }
        if age == MAX_AGE {
            layer.tags = ranks(&layer);
            age = 0;
        }
        let col = tapped_column(row);
        let is_side = g.layout.side_mask & row.note_mask != 0;
        let side = f32::from(u8::from(is_side)) * SIDESWITCH_WEIGHT;
        let elapsed = row.second - last.second;
        (layer, *word) = solve_tap(table, layer, (last_col, col), side, elapsed);
        (last, last_col) = (row, col);
        age += 1;
        solved += 1;
    }

    let [left, right] = ranks(&layer);
    let ranks = [left.store(), right.store()];
    let (mut slots, mut len) = ([0; TAP_SLOTS], 0);
    for (slot, &rank) in ranks.as_flattened().iter().enumerate() {
        if rank != ALL {
            slots[rank as usize % TAP_SLOTS] = slot;
            len += 1;
        }
    }
    let costs = [layer.costs[0].store(), layer.costs[1].store()];
    g.prev_links.clear();
    g.prev_links
        .extend(slots[..len].iter().map(|slot| LayerLink {
            cost: f32::from_bits(costs[slot / LANES][slot % LANES]),
        }));
    g.double_nodes.reserve(1 + len);
    g.double_nodes.push(StepParityNode {
        state_key: (solved - start) as u32,
        pred: prev_start as u32,
    });
    let layer_start = g.double_nodes.len();
    let nodes = slots[..len].iter().enumerate();
    g.double_nodes
        .extend(nodes.map(|(rank, slot)| StepParityNode {
            state_key: SLOT_KEYS[last_col][*slot],
            pred: TAPS_EXIT | (rank * TAP_SLOTS + slot) as u32,
        }));
    Some((solved, layer_start))
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
#[inline(never)]
pub(super) fn solve_taps_wide(
    g: &mut StepParityGenerator,
    start: usize,
    prev_start: usize,
) -> Option<(usize, usize)> {
    solve_taps_with::<lanes::Wide>(g, start, prev_start)
}

/// Solves consecutive plain taps from row `start` on if they continue a plain tap
/// solved into the layer at `prev_start`, using lane vector `V`.
#[inline(always)]
pub(super) fn solve_taps_with<V: Lanes>(
    g: &mut StepParityGenerator,
    start: usize,
    prev_start: usize,
) -> Option<(usize, usize)> {
    let table = g.double_taps?;
    let last = &g.rows[start.checked_sub(1)?];
    if !is_plain_tap(last) || !continues_run(&g.rows[start], last) {
        return None;
    }
    solve_taps_in::<V>(g, table, start, prev_start)
}

/// Solves consecutive plain taps from row `start` on if they continue a plain tap
/// solved into the layer at `prev_start`. Returns the first unsolved row and the
/// start of the last layer. The words of these rows are in the single arena, which
/// must have one for each row of the chart.
#[cfg(test)]
pub(super) fn solve_taps(
    g: &mut StepParityGenerator,
    start: usize,
    prev_start: usize,
) -> Option<(usize, usize)> {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 was just detected.
        return unsafe { solve_taps_wide(g, start, prev_start) };
    }
    solve_taps_with::<lanes::Baseline>(g, start, prev_start)
}

/// Follows the solved path back from the written-out node `cur` for row `end - 1`,
/// replacing the word of each row by its key. Returns the first of the rows and the
/// node solved before it.
#[allow(clippy::needless_bitwise_bool)] // Which edges won is close to random.
pub(super) fn backtrack_taps(
    g: &mut StepParityGenerator,
    cur: usize,
    end: usize,
) -> (usize, usize) {
    const HALF: u32 = (1 << LANES) - 1;
    let exit = (g.double_nodes[cur].pred & !TAPS_EXIT) as usize;
    let (rank, mut slot) = (exit / TAP_SLOTS, exit % TAP_SLOTS);
    let head = cur - rank - 1;
    let StepParityNode { state_key, pred } = g.double_nodes[head];
    let (start, before) = (end - state_key as usize, pred as usize);
    let mut col = tapped_column(&g.rows[end - 1]);
    for row in (start..end).rev() {
        let last = tapped_column(&g.rows[row - 1]);
        let (foot, other) = (slot / LANES, slot % LANES);
        let won = g.single_nodes[row] >> (2 * LANES * foot);
        g.single_nodes[row] = SLOT_KEYS[col][slot];
        // Edges merge into the slots of two columns, and those that cross only win a slot
        // if none that stayed did. A state in another slot was there before.
        let stayed = (won >> LANES & HALF) * u32::from(other == col);
        let crossed = (won & HALF) * u32::from((other == last) & (stayed == 0));
        let from = stayed << (LANES * foot) | crossed << (LANES * (1 - foot));
        let from = from | u32::from(from == 0) << slot;
        slot = from.trailing_zeros() as usize % TAP_SLOTS;
        col = last;
    }
    let key = SLOT_KEYS[col][slot];
    let mut nodes = g.double_nodes[before..head].iter();
    let rank = nodes.position(|node| node.state_key == key);
    (start, before + rank.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::super::{chosen_keys, dance_double_cache, parity_finish, parity_gen, row_new};
    use super::*;

    #[test]
    fn switch_costs_split_exactly() {
        let layout = &dance_double_cache().layout;
        for index in 0..MAX_COLUMNS * MAX_COLUMNS * TAP_SLOTS * 2 {
            let (foot, slot) = (index % 2, index / 2 % TAP_SLOTS);
            let columns = index / 2 / TAP_SLOTS;
            let (last, col) = (columns / MAX_COLUMNS, columns % MAX_COLUMNS);
            let repeats = foot == slot / MAX_COLUMNS;
            if is_switch(last, col, slot % MAX_COLUMNS, repeats) {
                let cost = fixed_cost(layout, last, col, slot, foot);
                assert_eq!(cost.fract(), 0.0);
                assert!(cost < 4096.0);
            }
        }
    }

    #[test]
    fn double_table_stays_compact() {
        assert!(size_of::<DoubleTaps>() <= 9 * 1024);
    }

    // Mostly taps on nearby columns, with other rows before some, and gaps on both sides
    // of every cutoff.
    fn random_rows(seed: u32) -> Vec<Row> {
        const GAPS: [f32; 8] = [0.125, 0.25, 0.0625, 0.2, 0.05, 0.1, 0.3125, 0.5];
        let mut random = seed.wrapping_mul(0x9e37_79b9) | 1;
        let mut next = |below: usize| {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            random as usize % below
        };
        let gaps = 1 + seed as usize % GAPS.len();
        let spacing = 4 + seed as usize / 8 % 16 * 6;
        let reach = 2 + seed as usize / 3 % 7;
        let (mut second, mut col) = (0.0, 0);
        let mut row = |_| {
            second += GAPS[next(gaps)];
            col = (col + next(reach)) % MAX_COLUMNS;
            let mut row = row_new();
            row.second = second;
            row.note_mask = 1 << col;
            if next(spacing) == 0 {
                row.note_mask |= 1 << next(MAX_COLUMNS);
                if next(3) == 0 {
                    row.hold_mask = 1 << next(MAX_COLUMNS) & !row.note_mask;
                    row.has_live_hold = row.hold_mask != 0 && next(2) == 0;
                    row.mine_mask = 1 << next(MAX_COLUMNS) & !row.note_mask;
                }
            }
            row.note_count = row.note_mask.count_ones() as u8;
            row
        };
        (0..300).map(&mut row).collect()
    }

    fn solve(seed: u32, tabulated: bool) -> (Vec<u32>, Vec<u32>) {
        let mut g = parity_gen(dance_double_cache(), true);
        if !tabulated {
            g.double_taps = None;
        }
        g.rows = random_rows(seed);
        assert!(parity_finish(&mut g));
        let costs = g.prev_links.iter().map(|link| link.cost.to_bits());
        (chosen_keys(&g).to_vec(), costs.collect())
    }

    #[test]
    fn double_charts_match_general_solver() {
        for seed in 0..192 {
            assert_eq!(solve(seed, true), solve(seed, false), "seed {seed}");
        }
    }

    type Solve = fn(&mut StepParityGenerator, &DoubleTaps, usize, usize) -> Option<(usize, usize)>;

    #[test]
    fn kernels_agree() {
        for seed in 0..192 {
            let run = |solve: Solve| {
                let mut g = parity_gen(dance_double_cache(), false);
                g.rows = random_rows(seed);
                for row in &mut g.rows {
                    let col = tapped_column(row);
                    *row = Row {
                        second: row.second,
                        note_mask: 1 << col,
                        note_count: 1,
                        ..row_new()
                    };
                }
                g.single_nodes.resize(g.rows.len(), 0);
                // Some of the slots, at costs that sometimes tie.
                for (index, key) in SLOT_KEYS[tapped_column(&g.rows[0])].into_iter().enumerate() {
                    let index = index * 7 + seed as usize;
                    if index % 5 < 3 {
                        let cost = (index % 7) as f32 * 40.0;
                        g.prev_links.push(LayerLink { cost });
                        g.double_nodes.push(StepParityNode {
                            state_key: key,
                            pred: 0,
                        });
                    }
                }
                let table = g.double_taps.unwrap();
                let solved = solve(&mut g, table, 1, 0);
                let costs = g.prev_links.iter().map(|link| link.cost.to_bits());
                let costs: Vec<_> = costs.collect();
                let nodes = g
                    .double_nodes
                    .iter()
                    .map(|node| (node.state_key, node.pred));
                (solved, costs, nodes.collect::<Vec<_>>(), g.single_nodes)
            };
            let detected = run(|g, _, start, prev_start| solve_taps(g, start, prev_start));
            assert_eq!(detected.0.map(|(solved, _)| solved), Some(300));
            assert_eq!(
                run(solve_taps_in::<lanes::Baseline>),
                detected,
                "seed {seed}"
            );
            assert_eq!(run(solve_taps_in::<lanes::Arrays>), detected, "seed {seed}");
        }
    }
}
