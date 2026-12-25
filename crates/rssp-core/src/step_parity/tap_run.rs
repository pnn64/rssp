// Precomputed runs of dance-single taps.
//
// After a few plain taps a layer holds exactly eight states: either foot on the
// tapped column, with the other foot on one of the three remaining columns or
// unplaced. Tapping again always yields another such layer, and which states
// merge depends only on the previous and tapped columns.
//
// Inside a run, states live in fixed slots: `foot * 4 + other`, where `other` is
// the other foot's column, or the tapped column if that foot is unplaced. A foot
// that stays behind then keeps its slot, so a row only rewrites the slots of the
// previous and the tapped column. The general loop breaks equal-cost ties by
// insertion order, so each reachable order is a numbered shape that ranks the
// slots.
//
// Slots have fixed predecessors except where edges merge. A solved row therefore
// needs one arena word instead of eight nodes: the edges that tie for the lowest
// cost of each merge, and the shape to rank them by, which only the rows of the
// chosen path need. A run ends with its last layer written out as nodes for the
// general loop.
//
// Cache contract: process lifetime, shared by all threads through a OnceLock and
// immutable once built. Creating parity scratch warms it without allocating.
// Capacity is fixed at TAP_SHAPES orders (under 4 KiB inline). Layers outside
// the set use the slower loops, so lookups never insert, evict, or allocate, and
// every row does the same bounded amount of work.
use super::lanes;
use super::lanes::{LANES, Lanes, Words};
use super::tap_list::{is_plain_tap, solvable_gap};
use super::tap_row::{FOOT_SLOTS, TapStates};
use super::{
    FOOT_MASKS, JACK_THRESHOLD, SIDESWITCH_WEIGHT, SINGLE_COLS, SINGLE_PRED_SHIFT,
    SLOW_FOOTSWITCH_IGNORE, SLOW_FOOTSWITCH_THRESHOLD, StageLayout, StepParityGenerator, TAP_FEET,
    foot_idx, is_within, layout_movement_cost, quick_jack_cost, tap_footswitch_cost,
};
use std::sync::OnceLock;

// One slot per lane.
pub(super) const TAP_LAYER: usize = 2 * SINGLE_COLS;
const _: () = assert!(TAP_LAYER == LANES);
const TAP_SHAPES: usize = 132;
// Every layer reachable from the seeds, including the short ones before a run.
const SEEN_LAYERS: usize = 258;

// Written-out run layers keep their rank and slot in the predecessor field,
// above every distance the general loop can store.
pub(super) const RUN_EXIT: u32 = 0xfc0;
// Run words hold the edges that tie for the lowest cost of a merge, by the foot that
// taps and the column of the slot they leave: those from the slots of the other foot,
// then those from its own.
const SAME_SHIFT: usize = TAP_LAYER;
// Above them is the shape of the layer before, and whether that begins the run.
const SHAPE_SHIFT: usize = 2 * TAP_LAYER;
const RUN_ENTRY: u32 = 1 << 24;

// One tap on a column from a layer whose last tap was on a given one.
#[derive(Clone, Copy)]
#[repr(C, align(32))]
pub(super) struct TapMove {
    // Fixed costs by source slot, for tapping with the other foot (`cross`) or
    // with the foot that tapped last (`same`).
    cross: Words,
    same: Words,
    // Undivided movement costs by the column moved from. Lane `last` holds the
    // cost of moving the foot on `last` to `col`, and is masked out for `cross`.
    pub(super) reach: [f32; SINGLE_COLS],
    // The sideswitch cost included in `cross` or `same`.
    pub(super) side: f32,
    // Whether the last column is tapped again.
    pub(super) repeats: bool,
}

impl TapMove {
    /// Movement steps from one vector divide: `cross_step` (lane `last` cleared)
    /// and `same_step` (lane `last` broadcast, or fast jack cost when repeating).
    #[inline(always)]
    pub(super) fn steps<V: Lanes>(
        &self,
        last: usize,
        on_last: V,
        elapsed: f32,
    ) -> (V, V) {
        let quot = V::quotients(&self.reach, elapsed);
        let cross_step = quot.without(on_last);
        let same_step = if self.repeats && elapsed.to_bits() < JACK_THRESHOLD.to_bits() {
            V::splat_cost(quick_jack_cost(elapsed))
        } else {
            quot.splat_lane(last)
        };
        (cross_step, same_step)
    }
}

pub(super) struct TapTable {
    moves: [[TapMove; SINGLE_COLS]; SINGLE_COLS],
    // Tapped column and slot order of each shape, sorted for lookup.
    codes: [u32; TAP_SHAPES],
    // Insertion rank above the slot number, so the lower tag wins a tie.
    tags: [[u8; TAP_LAYER]; TAP_SHAPES],
    next: [[u8; SINGLE_COLS]; TAP_SHAPES],
}

impl TapTable {
    #[inline(always)]
    pub(super) fn tap(&self, last: usize, col: usize) -> &TapMove {
        &self.moves[last][col]
    }
}

const SLOT_KEYS: [[u32; TAP_LAYER]; SINGLE_COLS] = {
    let mut keys = [[0; TAP_LAYER]; SINGLE_COLS];
    let mut index = 0;
    while index < SINGLE_COLS * TAP_LAYER {
        let (col, slot) = (index / TAP_LAYER, index % TAP_LAYER);
        let (resting, other) = (slot / SINGLE_COLS, slot % SINGLE_COLS);
        let (foot, moved) = (TAP_FEET[resting], TAP_FEET[1 - resting]);
        let mut key = (foot as u32) << (col * 3) | (FOOT_MASKS[foot_idx(foot)] as u32) << 24;
        if other != col {
            key |= (moved as u32) << (other * 3);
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

// The slot named as in `tap_row`, which leaves room for toes.
const fn wide_slot(slot: usize) -> usize {
    slot / SINGLE_COLS * FOOT_SLOTS + slot % SINGLE_COLS
}

// Packs the tapped column and each rank's slot.
#[inline(always)]
fn layer_code(col: usize, slots: &[u8; TAP_LAYER]) -> u32 {
    slots.iter().fold(col as u32, |code, &slot| {
        let (foot, other) = (
            usize::from(slot) / FOOT_SLOTS,
            usize::from(slot) % FOOT_SLOTS,
        );
        code << 3 | (foot * SINGLE_COLS + other) as u32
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
    let costs = |swap: usize| -> Words {
        std::array::from_fn(|slot| {
            let foot = (slot / SINGLE_COLS) ^ swap;
            let cost = states.fixed_cost((last, wide_slot(slot)), col, foot, side);
            cost.to_bits()
        })
    };
    TapMove {
        cross: costs(1),
        same: costs(0),
        reach: std::array::from_fn(|from| layout_movement_cost(layout, from, col)),
        side,
        repeats: last == col,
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

/// Finds the shape of a full layer from its slots in insertion order, modulo their
/// number.
#[inline(always)]
pub(super) fn find_order(table: &TapTable, col: usize, slots: &[u8]) -> Option<usize> {
    let slots = slots.iter().take(TAP_LAYER);
    let code = slots.fold(col as u32, |code, &slot| {
        code << 3 | (u32::from(slot) % TAP_LAYER as u32)
    });
    table.codes.binary_search(&code).ok()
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

/// The rows of a chart that are likely to need whole layers, counted as they open.
#[derive(Clone, Copy, Default)]
pub(super) struct WideRows {
    rows: usize,
    // Those that end a stretch of single taps.
    breaks: usize,
    is_last: bool,
}

impl WideRows {
    #[inline(always)]
    pub(super) fn count(&mut self, is_wide: bool) {
        self.count_block(u32::from(is_wide), 1);
    }

    /// Counts up to 31 rows by a bit for each, the last one lowest.
    #[inline(always)]
    pub(super) const fn count_block(&mut self, wide: u32, len: usize) {
        if wide != 0 {
            let before = ((self.is_last as u32) << len | wide) >> 1;
            self.rows += wide.count_ones() as usize;
            self.breaks += (wide & !before).count_ones() as usize;
        }
        self.is_last = wide & 1 != 0;
    }

    /// Estimates how many nodes a chart takes apart from the words of single taps, by
    /// typical numbers for a wide row and for the taps that settle after some and start a
    /// run. Few charts in a hundred need more, and those regrow once.
    pub(super) const fn estimate_nodes(&self, wide: usize, settling: usize) -> usize {
        self.rows * wide + (1 + self.breaks) * settling
    }
}

/// Lanes on each column, by half. Aligned so that none spans two cache lines.
#[repr(align(64))]
pub(super) struct On(pub(super) [Words; SINGLE_COLS]);
pub(super) static ON: On = {
    let mut on = [[0; TAP_LAYER]; SINGLE_COLS];
    let mut slot = 0;
    while slot < TAP_LAYER {
        on[slot % SINGLE_COLS][slot] = u32::MAX;
        slot += 1;
    }
    On(on)
};

/// Charges a footswitch in the lanes of `on` between the fixed costs and the sideswitch,
/// adding nothing in the others. Fixed costs on switch edges are small whole numbers,
/// because the replaced foot leaves no facing cost, so taking the sideswitch out again
/// is exact.
#[inline(always)]
pub(super) fn charge_lanes<V: Lanes>(costs: V, footswitch: f32, side: f32, on: V) -> V {
    let side = V::splat_cost(side).and(on);
    let footswitch = V::splat_cost(footswitch).and(on);
    costs.sub(side).add(footswitch).add(side)
}

// Right at the threshold a footswitch costs nothing, yet charging that would still round.
pub(super) const FOOTSWITCH_COSTS_FROM: f32 = SLOW_FOOTSWITCH_THRESHOLD.next_up();

/// Costs by slot after a tap on `col` with the last one on `last`, and the tied edges as
/// run words hold them. Constants and masks are kept out of registers for long, so that
/// all vectors fit. Spilling one would stall the loads of `ON` in runs where both lie at
/// the same place in a page.
#[inline(always)]
fn solve_tap<V: Lanes>(
    costs: V,
    (last, col): (usize, usize),
    tap: &TapMove,
    elapsed: f32,
) -> (V, u32) {
    let (on_last, on_col) = (V::load(&ON.0[last]), V::load(&ON.0[col]));
    let (mut cross, mut same) = (V::load(&tap.cross), V::load(&tap.same));
    if is_within(elapsed, FOOTSWITCH_COSTS_FROM, SLOW_FOOTSWITCH_IGNORE) {
        let footswitch = tap_footswitch_cost(elapsed);
        if tap.repeats {
            cross = charge_lanes(cross, footswitch, tap.side, V::splat(u32::MAX));
        } else {
            same = charge_lanes(same, footswitch, tap.side, on_col);
        }
    }
    let (cross_step, same_step) = tap.steps(last, on_last, elapsed);
    // Edges that cross end in the half they do not come from.
    let cross = costs.add(cross.add(cross_step)).swap_halves();
    let same = costs.add(same.add(same_step));

    let merging = V::splat_cost(f32::INFINITY).or_else(on_last.or(on_col), same);
    let (mut crossed, mut unplaced) = (cross.lowest(), merging.lowest());
    // A repeated column merges both groups into one slot.
    if tap.repeats {
        crossed = crossed.min(unplaced);
        unplaced = crossed;
    }
    let ties =
        cross.equals(crossed).mask_bits() | merging.equals(unplaced).mask_bits() << SAME_SHIFT;
    // `on_col` and `on_last` are disjoint unless `tap.repeats`, in which case
    // `crossed == unplaced`, so blending `unplaced` first is identical.
    let costs = same.or_else(on_col, unplaced).or_else(on_last, crossed);
    (costs, ties)
}

/// Solves consecutive plain taps from `start` on, beginning at a precomputed
/// layer. Returns the first unsolved row.
#[inline(always)]
pub(super) fn solve_run_in<V: Lanes>(
    g: &mut StepParityGenerator,
    table: &TapTable,
    mut shape: usize,
    start: usize,
) -> usize {
    let before = &g.rows[start - 1];
    if before.has_live_hold {
        return start;
    }
    assert!(shape < TAP_SHAPES);
    let code = table.codes[shape];
    let mut costs = [0; TAP_LAYER];
    for (rank, link) in g.prev_links.iter().enumerate() {
        costs[code_slot(code, rank)] = link.cost.to_bits();
    }

    let mut costs = V::load(&costs);
    let mut last = (code >> (3 * TAP_LAYER)) as usize % SINGLE_COLS;
    let mut last_second = before.second;
    let mut solved = start;
    let nodes = &mut g.single_nodes;
    let entry = nodes.len();
    // Room for the words is made outside the loop over the rows, as a call within it would
    // have vectors spilled for every row.
    loop {
        if nodes.len() == nodes.capacity() {
            nodes.reserve(1);
        }
        let first = solved;
        for (row, node) in g.rows[first..].iter().zip(nodes.spare_capacity_mut()) {
            let elapsed = row.second - last_second;
            if !is_plain_tap(row) || !solvable_gap(elapsed) {
                break;
            }
            let col = row.note_mask.trailing_zeros() as usize % SINGLE_COLS;
            let ties;
            (costs, ties) = solve_tap(costs, (last, col), &table.moves[last][col], elapsed);
            node.write(ties | (shape as u32) << SHAPE_SHIFT);
            // SAFETY: `shape < TAP_SHAPES` at entry and `build_table` only stores
            // indices strictly below `TAP_SHAPES` in `table.next`.
            shape = usize::from(unsafe { table.next.get_unchecked(shape)[col] });
            (last, last_second) = (col, row.second);
            solved += 1;
        }
        // SAFETY: Every row solved wrote the next word of the spare capacity.
        unsafe { nodes.set_len(nodes.len() + (solved - first)) };
        if nodes.len() < nodes.capacity() || solved == g.rows.len() {
            break;
        }
    }

    if solved == start {
        return solved;
    }
    // Only the first word of a run is marked as its entry, which tells
    // backtracking how to leave the run.
    nodes[entry] |= RUN_ENTRY;
    let costs = costs.store();
    assert!(shape < TAP_SHAPES);
    let code = table.codes[shape];
    for (rank, link) in g.prev_links.iter_mut().enumerate() {
        let slot = code_slot(code, rank);
        link.cost = f32::from_bits(costs[slot]);
        let exit = RUN_EXIT + (rank * TAP_LAYER + slot) as u32;
        g.single_nodes
            .push(SLOT_KEYS[last][slot] | exit << SINGLE_PRED_SHIFT);
    }
    solved
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
#[inline(never)]
pub(super) fn solve_run_wide(
    g: &mut StepParityGenerator,
    table: &TapTable,
    shape: usize,
    start: usize,
) -> usize {
    solve_run_in::<lanes::Wide>(g, table, shape, start)
}

#[inline(never)]
pub(super) fn solve_run_baseline(
    g: &mut StepParityGenerator,
    table: &TapTable,
    shape: usize,
    start: usize,
) -> usize {
    solve_run_in::<lanes::Baseline>(g, table, shape, start)
}

/// Solves consecutive plain taps from `start` on, beginning at a precomputed
/// layer. Returns the first unsolved row.
#[cfg(test)]
pub(super) fn solve_tap_run(
    g: &mut StepParityGenerator,
    table: &TapTable,
    shape: usize,
    start: usize,
) -> usize {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 was just detected.
        return unsafe { solve_run_wide(g, table, shape, start) };
    }
    solve_run_baseline(g, table, shape, start)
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
    let orig_index = cur - exit / TAP_LAYER;
    let mut col = g.rows[end - 1].note_mask.trailing_zeros() as usize % SINGLE_COLS;
    let nodes = g.single_nodes.as_mut_slice();
    assert!(keys_at + end > orig_index && keys_at + end <= nodes.len());
    let write_off = keys_at + end - orig_index;
    let min_index = orig_index.saturating_sub(end);
    let mut index = orig_index;
    let ptr = nodes.as_mut_ptr();
    while index > min_index {
        index -= 1;
        // SAFETY: `index < orig_index < keys_at + end <= nodes.len()` and
        // `index + write_off < keys_at + end <= nodes.len()` with `write_off > 0`.
        let word = unsafe {
            *ptr.add(index + write_off) = SLOT_KEYS[col][slot];
            *ptr.add(index)
        };
        let shape = (word >> SHAPE_SHIFT) as usize & 0xff;
        debug_assert!(shape < TAP_SHAPES);
        // SAFETY: `solve_run` only writes shapes strictly below `TAP_SHAPES`.
        let last = (unsafe { *table.codes.get_unchecked(shape) } >> (3 * TAP_LAYER)) as usize
            % SINGLE_COLS;
        // Build all 8 slots' tied-edge masks off the `slot` critical path.
        let cross_bytes =
            u64::from((word & 0xf) << 4) | (u64::from((word >> 4) & 0xf) << 32);
        let same_bytes =
            u64::from((word >> 8) & 0xf) | (u64::from((word >> 12) & 0xf) << 36);
        let tied_map = (cross_bytes << (last << 3)) | (same_bytes << (col << 3));
        let tied = ((tied_map >> (slot << 3)) & 0xff) as u32;
        if tied & tied.wrapping_sub(1) == 0 {
            // Covers both `tied == 0` (~50% of rows) and single-winner edges without a
            // hard-to-predict branch; lowers to `bsf` + `cmovne`.
            let next_slot = tied.trailing_zeros() as usize % TAP_LAYER;
            slot = if tied != 0 { next_slot } else { slot };
        } else {
            // SAFETY: `shape < TAP_SHAPES` as above.
            let tags = unsafe { table.tags.get_unchecked(shape) };
            let mut mask = tied;
            let mut best_slot = mask.trailing_zeros() as usize % TAP_LAYER;
            let mut best_tag = tags[best_slot];
            mask &= mask - 1;
            while mask != 0 {
                let cand = mask.trailing_zeros() as usize % TAP_LAYER;
                let tag = tags[cand];
                if tag < best_tag {
                    best_tag = tag;
                    best_slot = cand;
                }
                mask &= mask - 1;
            }
            slot = best_slot;
        }
        col = last;
        if word & RUN_ENTRY != 0 {
            let row = end - (orig_index - index);
            // SAFETY: `shape < TAP_SHAPES` as above.
            let rank = usize::from(unsafe { table.tags.get_unchecked(shape) }[slot]) / TAP_LAYER;
            return (row, index - TAP_LAYER + rank);
        }
    }
    unreachable!("tap run missing entry marker")
}

#[cfg(test)]
mod tests {
    use super::super::{
        LayerLink, Row, chosen_keys, dance_single_cache, parity_finish, parity_gen, row_new,
    };
    use super::*;

    #[test]
    fn tap_tables_stay_compact() {
        let g = parity_gen(dance_single_cache(), false);
        let table = g.tap_table.expect("dance-single has a tap table");
        assert_eq!(size_of::<TapMove>(), 96);
        assert!(size_of::<TapTable>() <= 4_096);
        assert!(table.codes.is_sorted_by(|a, b| a < b));
    }

    // Random taps whose gaps lie on both sides of every timing cutoff.
    fn random_taps(seed: u32) -> Vec<Row> {
        const GAPS: [f32; 8] = [0.05, 0.0625, 0.1, 0.125, 0.2, 0.25, 0.3125, 0.5];
        let mut random = seed.wrapping_mul(0x9e37_79b9) | 1;
        let mut next = |below: usize| {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            random as usize % below
        };
        let gaps = 1 + seed as usize % GAPS.len();
        let mut second = 0.0;
        let mut tap = |_| {
            second += GAPS[next(gaps)];
            let mut row = row_new();
            row.second = second;
            row.note_count = 1;
            row.note_mask = 1 << next(SINGLE_COLS);
            row
        };
        (0..300).map(&mut tap).collect()
    }

    type Solve = fn(&mut StepParityGenerator, &TapTable, usize, usize) -> usize;

    #[test]
    fn kernels_agree() {
        for shape in 0..TAP_SHAPES {
            let run = |solve: Solve| {
                let mut g = parity_gen(dance_single_cache(), false);
                let table = g.tap_table.expect("dance-single has a tap table");
                g.rows = random_taps(shape as u32);
                let cost = |rank| (rank * 5 % 7) as f32 * 40.0;
                let links = (0..TAP_LAYER).map(|rank| LayerLink { cost: cost(rank) });
                g.prev_links = links.collect();
                let solved = solve(&mut g, table, shape, 1);
                assert_eq!(solved, g.rows.len());
                let costs = g.prev_links.iter().map(|link| link.cost.to_bits());
                (costs.collect::<Vec<_>>(), g.single_nodes)
            };
            let detected = run(solve_tap_run);
            assert_eq!(run(solve_run_in::<lanes::Baseline>), detected, "shape {shape}");
            assert_eq!(run(solve_run_in::<lanes::Arrays>), detected, "shape {shape}");
        }
    }

    #[test]
    fn runs_match_general_solver() {
        for seed in 0..64 {
            let solve = |tabulated: bool| {
                let mut g = parity_gen(dance_single_cache(), true);
                if !tabulated {
                    (g.tap_states, g.tap_table) = (None, None);
                }
                g.rows = random_taps(seed);
                assert!(parity_finish(&mut g));
                chosen_keys(&g).to_vec()
            };
            assert_eq!(solve(true), solve(false), "seed {seed}");
        }
    }
}
