// Plain-tap rows on dance-single, after any row.
//
// Four feet on four columns allow only 209 arrangements, so where a tap on each
// column leads, and its costs apart from timing, fit in one table. After a tap,
// one heel is on the tapped column and the other foot's heel and toe are on
// remaining columns or unplaced, so a layer has at most 26 states. Each is named
// by a slot, which replaces key building and hashing. States keep the general
// loop's insertion order and costs are added in its order, so path ties and
// rounding stay identical.
//
// Cache contract: process lifetime, shared by all threads through a OnceLock and
// immutable once built. Creating parity scratch warms it without allocating. It
// has a fixed 20 KiB with every arrangement present, so lookups never miss,
// evict, or allocate, and a row does at most two edges per state.
use super::row_step::{key_clears, repeatable_feet};
use super::tap_list::{
    MAX_ENTRY_COST, continues_run, is_plain_tap, rank_cost, ranked_cost, solvable_gap,
};
use super::tap_run::{self, TapTable};
use super::tap_settle::{self, Settled};
use super::{
    DOUBLESTEP_WEIGHT, FOOT_MASKS, INVALID_COLUMN, LEFT_FOOT_MASK, LayerLink, NO_ARRANGEMENT,
    RIGHT_FOOT_MASK, SIDESWITCH_WEIGHT, SINGLE_COLS, SINGLE_PRED_SHIFT, SINGLE_STATE_COUNT,
    SPIN_WEIGHT, START_BASE4, STATE_BASE4, StageLayout, StateBase4, StepParityGenerator, TAP_FEET,
    foot_idx, tap_footswitch_cost, tap_jack_cost,
};
#[cfg(not(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    target_feature = "sse2"
)))]
use super::layout_movement_cost;
use std::mem::MaybeUninit;
use std::sync::OnceLock;

// Slots of the left foot on the tapped column, then of the right foot. In each
// half, slots below the column count have the other heel alone on that column,
// or unplaced for the tapped column itself. The rest have the other toe down.
const SLOTS: usize = 32;
pub(super) const FOOT_SLOTS: usize = SLOTS / 2;

/// The number of ways to place up to four feet on four columns.
pub(super) const ARRANGEMENTS: usize = 209;
// The start of a chart places no foot, yet counts both as coming from the first
// column.
pub(super) const START: u8 = ARRANGEMENTS as u8;

// Step codes below the column count name the heel's previous column.
const CODE_UNPLACED: u8 = 4;
const CODE_JACK: usize = 8;
const STEP_CODES: usize = 16;

/// One heel tapping one column from one arrangement.
#[derive(Clone, Copy)]
pub(super) struct TapEdge {
    // Facing and spin costs, alone and on top of a doublestep.
    costs: [f32; 2],
    pub(super) slot: u8,
    source: u8,
    // Whether the heel already stands on the column.
    in_place: bool,
    // Index in the costs of replacing a foot: bit zero for one of the other
    // side, bit one for any but the heel itself on a side column.
    replaces: u8,
}

#[derive(Clone, Copy)]
pub(super) struct TapSlot {
    pub(super) key: u32,
    state: u8,
}

pub(super) static TAP_SLOTS: [[TapSlot; SLOTS]; SINGLE_COLS] = {
    let mut slots = [[TapSlot {
        key: u32::MAX,
        state: 0,
    }; SLOTS]; SINGLE_COLS];
    let mut index = 0;
    while index < 2 * SINGLE_COLS {
        let (foot, col) = (index % 2, index / 2);
        let heel = foot_idx(TAP_FEET[foot]);
        let other = foot_idx(TAP_FEET[1 - foot]) as u32;
        let tapped = (heel as u32) << (3 * col) | (FOOT_MASKS[heel] as u32) << 24;
        let mut len = foot * FOOT_SLOTS;
        // The toe's column, or the column count for no toe, then the heel's
        // column, or the tapped column for no heel.
        let mut place = 0;
        while place < SINGLE_COLS * (SINGLE_COLS + 1) {
            let toe = (place / SINGLE_COLS + SINGLE_COLS) % (SINGLE_COLS + 1);
            let heel = place % SINGLE_COLS;
            place += 1;
            if toe == col || toe == heel {
                continue;
            }
            let mut key = tapped;
            if toe < SINGLE_COLS {
                key |= (other + 1) << (3 * toe);
            }
            if heel != col {
                key |= other << (3 * heel);
            }
            let state = STATE_BASE4[key as usize & (SINGLE_STATE_COUNT - 1)].id;
            slots[col][len] = TapSlot { key, state };
            len += 1;
        }
        index += 1;
    }
    slots
};

const _: () = {
    let mut c = 0;
    while c < SINGLE_COLS {
        let mut s = 0;
        while s < SLOTS {
            assert!((TAP_SLOTS[c][s].state as usize) < ARRANGEMENTS);
            s += 1;
        }
        c += 1;
    }
};

pub(super) struct TapStates {
    edges: [[[TapEdge; 2]; SINGLE_COLS]; ARRANGEMENTS + 1],
}

fn tap_edge(
    layout: &StageLayout,
    facing: &[f32; SINGLE_STATE_COUNT],
    spin: &[u8; SINGLE_STATE_COUNT],
    columns: usize,
    from: &StateBase4,
    col: usize,
    foot: usize,
) -> TapEdge {
    let heel = foot_idx(TAP_FEET[foot]);
    let clears = <[_; 2]>::from(key_clears(columns as u32));
    let clear = clears[foot][1] as usize;
    let result = columns & !(clear | 0b111 << (3 * col)) | heel << (3 * col);
    let key = result as u32 | u32::from(FOOT_MASKS[heel]) << 24;
    let slot = TAP_SLOTS[col].iter().position(|slot| slot.key == key);

    let hit = columns >> (3 * col) & 0b111;
    let other_side = hit != 0 && hit != heel && hit != heel + 1;
    let switches_side = hit != 0 && hit != heel && layout.side_mask & 1 << col != 0;
    let source = from.where_the_feet_are[heel];
    let spins = (spin[columns] & 0b11) + (spin[result] >> 2) == 3;
    TapEdge {
        costs: [0.0, DOUBLESTEP_WEIGHT]
            .map(|cost| cost + facing[result] + if spins { SPIN_WEIGHT } else { 0.0 }),
        slot: slot.expect("every tap result has a slot") as u8,
        source: if source == INVALID_COLUMN {
            CODE_UNPLACED
        } else {
            source as u8
        },
        in_place: hit == heel,
        replaces: u8::from(other_side) | u8::from(switches_side) << 1,
    }
}

pub(super) fn tap_states(
    layout: &StageLayout,
    facing: &[f32; SINGLE_STATE_COUNT],
    spin: &[u8; SINGLE_STATE_COUNT],
) -> &'static TapStates {
    static STATES: OnceLock<TapStates> = OnceLock::new();
    STATES.get_or_init(|| {
        let edges = |columns: usize, from: &StateBase4| {
            std::array::from_fn(|col| {
                [0, 1].map(|foot| tap_edge(layout, facing, spin, columns, from, col, foot))
            })
        };
        // The start comes last. The other entries are filled in below.
        #[allow(clippy::large_stack_arrays)] // Built once, on its way into the static.
        let mut states = TapStates {
            edges: [edges(0, &START_BASE4); ARRANGEMENTS + 1],
        };
        for (columns, from) in STATE_BASE4.iter().enumerate() {
            if from.id != NO_ARRANGEMENT {
                states.edges[usize::from(from.id)] = edges(columns, from);
            }
        }
        states
    })
}

impl TapStates {
    /// Edges for a tap on `col` from a slot of a tap on `last`.
    pub(super) fn edges_after(&self, last: usize, slot: usize, col: usize) -> &[TapEdge; 2] {
        &self.edges[usize::from(TAP_SLOTS[last][slot].state)][col]
    }

    /// All costs apart from timing of the edge for `foot`, with `side` charged
    /// for sideswitches.
    pub(super) fn fixed_cost(
        &self,
        (last, slot): (usize, usize),
        col: usize,
        foot: usize,
        side: f32,
    ) -> f32 {
        let edge = &self.edges_after(last, slot, col)[foot];
        let doublesteps = foot == slot / FOOT_SLOTS && !edge.in_place;
        edge.costs[usize::from(doublesteps)] + if edge.replaces >= 2 { side } else { 0.0 }
    }

    /// All costs apart from timing of a tap from the state with some key, after a tap with
    /// the same foot if it `repeats`. The sideswitch cost is optional.
    pub(super) fn cost_after(
        &self,
        key: u32,
        col: usize,
        foot: usize,
        repeats: bool,
        with_side: bool,
    ) -> f32 {
        let state = STATE_BASE4[key as usize % SINGLE_STATE_COUNT].id;
        let edge = &self.edges[usize::from(state)][col][foot];
        let doublesteps = repeats && !edge.in_place;
        let switches = with_side && edge.replaces >= 2;
        edge.costs[usize::from(doublesteps)] + if switches { SIDESWITCH_WEIGHT } else { 0.0 }
    }
}

// Costs of one row's timing.
struct TapCosts {
    // By step code: movement from a column, or a jack on the tapped one.
    step: [f32; STEP_CODES],
    // By `TapEdge::replaces`.
    footswitch: [f32; 4],
    sideswitch: [f32; 4],
    has_footswitch: bool,
    // Doublesteps are free while a hold lives.
    has_doublestep: bool,
}

#[inline(always)]
fn fill_tap_costs(
    out: &mut TapCosts,
    layout: &StageLayout,
    col: usize,
    elapsed: f32,
    after_live_hold: bool,
) {
    out.step = [0.0; STEP_CODES];
    #[cfg(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    ))]
    {
        #[cfg(target_arch = "x86")]
        use std::arch::x86::{_mm_div_ps, _mm_loadu_ps, _mm_set1_ps, _mm_storeu_ps};
        #[cfg(target_arch = "x86_64")]
        use std::arch::x86_64::{_mm_div_ps, _mm_loadu_ps, _mm_set1_ps, _mm_storeu_ps};
        let base = col * super::MAX_COLUMNS;
        // SAFETY: SSE2 is enabled for the build; `col < SINGLE_COLS` so
        // `base + SINGLE_COLS <= DIST_LEN` and `out.step` has 16 elements.
        unsafe {
            let dist = _mm_loadu_ps(layout.movement_costs.as_ptr().add(base));
            let quot = _mm_div_ps(dist, _mm_set1_ps(elapsed));
            _mm_storeu_ps(out.step.as_mut_ptr(), quot);
        }
    }
    #[cfg(not(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_feature = "sse2"
    )))]
    for (from, cost) in out.step.iter_mut().enumerate().take(SINGLE_COLS) {
        *cost = layout_movement_cost(layout, col, from) / elapsed;
    }
    out.step[CODE_JACK + col] = tap_jack_cost(elapsed);
    let footswitch = tap_footswitch_cost(elapsed);
    out.footswitch = [0.0, footswitch, 0.0, footswitch];
    out.sideswitch = [0.0, 0.0, SIDESWITCH_WEIGHT, SIDESWITCH_WEIGHT];
    out.has_footswitch = footswitch != 0.0;
    out.has_doublestep = !after_live_hold;
}

pub(super) struct TapLayer {
    // Solving writes each edge's slot before knowing whether it is new. A layer
    // has at most 26, so the write past its end stays within the array.
    slots: [MaybeUninit<u8>; SLOTS],
    costs: [MaybeUninit<f32>; SLOTS],
    // Position of each state's best predecessor in the layer before.
    preds: [MaybeUninit<u32>; SLOTS],
    len: usize,
}

#[cfg(test)]
impl Default for TapLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl TapLayer {
    #[cfg(test)]
    #[inline(always)]
    const fn new() -> Self {
        Self {
            slots: [MaybeUninit::uninit(); SLOTS],
            costs: [MaybeUninit::uninit(); SLOTS],
            preds: [MaybeUninit::uninit(); SLOTS],
            len: 0,
        }
    }

    #[cfg(test)]
    pub(super) fn push(&mut self, slot: usize, cost: f32) {
        self.slots[self.len].write(slot as u8);
        self.costs[self.len].write(cost);
        self.len += 1;
    }

    #[inline(always)]
    fn slots(&self) -> &[u8] {
        // SAFETY: `self.slots[..self.len]` are always initialized.
        unsafe { std::slice::from_raw_parts(self.slots.as_ptr().cast(), self.len) }
    }

    #[inline(always)]
    fn costs(&self) -> &[f32] {
        // SAFETY: `self.costs[..self.len]` are always initialized.
        unsafe { std::slice::from_raw_parts(self.costs.as_ptr().cast(), self.len) }
    }

    #[inline(always)]
    fn preds(&self) -> &[u32] {
        // SAFETY: `self.preds[..self.len]` are always initialized.
        unsafe { std::slice::from_raw_parts(self.preds.as_ptr().cast(), self.len) }
    }

    /// The slots and costs of its states in insertion order.
    pub(super) fn states(&self) -> impl Iterator<Item = (usize, f32)> {
        let states = self.slots().iter().zip(self.costs());
        states.map(|(&slot, &cost)| (usize::from(slot) % SLOTS, cost))
    }
}

/// Solves one row from the arrangement, repeatable feet, and cost of each state
/// before it.
#[allow(clippy::needless_bitwise_bool)] // Whether a cost applies is close to random.
#[inline(always)]
fn solve_layer<'a>(
    states: &TapStates,
    costs: &TapCosts,
    col: usize,
    from: impl Iterator<Item = (u8, u8, f32)>,
    out: &'a mut MaybeUninit<TapLayer>,
) -> &'a mut TapLayer {
    let mut best = [u64::MAX; SLOTS];
    let ptr = out.as_mut_ptr();
    // SAFETY: `ptr` points to valid aligned storage for `TapLayer`.
    let slots = unsafe { &mut (*ptr).slots };
    let mut len = 0usize;
    let mut seen = 0u32;
    for (index, (state, repeatable, cost)) in from.enumerate() {
        debug_assert!(usize::from(state) <= ARRANGEMENTS);
        // SAFETY: callers pass `START` (`ARRANGEMENTS`), `SingleTable::arrangement`
        // (`< ARRANGEMENTS`), or `TAP_SLOTS::state` (`< ARRANGEMENTS`).
        let edges = &unsafe { states.edges.get_unchecked(usize::from(state)) }[col];
        for (edge, side) in edges.iter().zip([LEFT_FOOT_MASK, RIGHT_FOOT_MASK]) {
            let repeats = repeatable & side != 0;
            let doublesteps = repeats & !edge.in_place & costs.has_doublestep;
            let replaces = usize::from(edge.replaces) % 4;
            let mut fixed = edge.costs[usize::from(doublesteps)];
            if costs.has_footswitch {
                fixed += costs.footswitch[replaces];
            }
            fixed += costs.sideswitch[replaces];
            let jacks = usize::from(repeats & edge.in_place);
            let code = usize::from(edge.source) + CODE_JACK * jacks;
            let total = cost + (fixed + costs.step[code % STEP_CODES]);
            let slot = usize::from(edge.slot) % SLOTS;
            best[slot] = best[slot].min(rank_cost(total, index as u32));
            // Record the slot, and keep it only on its first appearance.
            slots[len % SLOTS].write(edge.slot);
            len += usize::from(seen & 1 << slot == 0);
            seen |= 1 << slot;
        }
    }
    let len = len % SLOTS;
    // SAFETY: `ptr` points to valid aligned storage for `TapLayer`, and the loop
    // writes `costs[..len]`, `preds[..len]`, and `len`; `slots[..len]` was written above.
    unsafe {
        (*ptr).len = len;
        let out_costs = &mut (*ptr).costs;
        let out_preds = &mut (*ptr).preds;
        for index in 0..len {
            let slot = usize::from(slots[index].assume_init()) % SLOTS;
            let ranked = best[slot];
            out_costs[index].write(ranked_cost(ranked));
            out_preds[index].write(ranked as u32);
        }
        out.assume_init_mut()
    }
}

fn push_layer(nodes: &mut Vec<u32>, col: usize, layer: &TapLayer, prev_len: usize) {
    let links = layer.slots().iter().zip(layer.preds());
    nodes.extend(links.enumerate().map(|(index, (&slot, &pred))| {
        let delta = (prev_len + index) as u32 - pred;
        TAP_SLOTS[col][usize::from(slot) % SLOTS].key | delta << SINGLE_PRED_SHIFT
    }));
}

fn store_costs(g: &mut StepParityGenerator, layer: &TapLayer) {
    g.prev_links.clear();
    g.prev_links
        .extend(layer.costs().iter().map(|&cost| LayerLink { cost }));
}

/// As `tap_settle` from the layer after a tap on `col`, but one state after the other.
// Kept apart from the caller, as processors with wide vectors never get here.
#[inline(never)]
fn settle_by_state(
    g: &mut StepParityGenerator,
    states: &TapStates,
    table: &TapTable,
    mut settled: Settled,
    (layer, mut col): (&mut TapLayer, usize),
) -> Settled {
    let mut last = &g.rows[settled.solved - 1];
    let mut scratch = MaybeUninit::<TapLayer>::uninit();
    let mut costs = TapCosts {
        step: [0.0; STEP_CODES],
        footswitch: [0.0; 4],
        sideswitch: [0.0; 4],
        has_footswitch: false,
        has_doublestep: true,
    };
    let cur = layer;
    for row in &g.rows[settled.solved..] {
        if settled.shape.is_some() || !continues_run(row, last) {
            break;
        }
        let next_col = row.note_mask.trailing_zeros() as usize % SINGLE_COLS;
        fill_tap_costs(&mut costs, g.layout, next_col, row.second - last.second, false);
        let entry = cur.slots().iter().zip(cur.costs());
        let from = entry.map(|(&slot, &cost)| {
            let slot = usize::from(slot) % SLOTS;
            let side = [LEFT_FOOT_MASK, RIGHT_FOOT_MASK][slot / FOOT_SLOTS];
            (TAP_SLOTS[col][slot].state, side, cost)
        });
        let next = solve_layer(states, &costs, next_col, from, &mut scratch);
        settled.start = g.single_nodes.len();
        push_layer(&mut g.single_nodes, next_col, next, cur.len);
        std::mem::swap(cur, next);
        (last, col) = (row, next_col);
        settled.shape = tap_run::find_shape(table, col, cur.slots());
        settled.solved += 1;
    }
    store_costs(g, cur);
    settled
}

/// Solves consecutive plain taps from row `start` on, `elapsed` after the layer
/// at `prev_start`, handing over to a precomputed run where one begins. Returns
/// the first unsolved row and the start of the last layer.
#[inline(always)]
fn solve_taps_dispatch<const WIDE: bool>(
    g: &mut StepParityGenerator,
    start: usize,
    prev_start: usize,
    elapsed: f32,
) -> Option<(usize, usize)> {
    let row = &g.rows[start];
    let valid_cost = |link: &LayerLink| (0.0..MAX_ENTRY_COST).contains(&link.cost);
    if !is_plain_tap(row) || !solvable_gap(elapsed) || !g.prev_links.iter().all(valid_cost) {
        return None;
    }
    let (states, table) = (g.tap_states?, g.tap_table?);
    // The layer before was solved with this table, so it is close at hand.
    let numbers = g.single_table?;
    let after_live_hold = start > 0 && g.rows[start - 1].has_live_hold;
    let col = row.note_mask.trailing_zeros() as usize % SINGLE_COLS;
    let mut costs = TapCosts {
        step: [0.0; STEP_CODES],
        footswitch: [0.0; 4],
        sideswitch: [0.0; 4],
        has_footswitch: false,
        has_doublestep: true,
    };
    fill_tap_costs(&mut costs, g.layout, col, elapsed, after_live_hold);
    let mut layer_buf = MaybeUninit::<TapLayer>::uninit();
    let entry = g.single_nodes[prev_start..].iter().zip(&g.prev_links);
    let layer = if start == 0 {
        let from = entry.map(|(&key, link)| (START, repeatable_feet(key), link.cost));
        solve_layer(states, &costs, col, from, &mut layer_buf)
    } else {
        let from =
            entry.map(|(&key, link)| (numbers.arrangement(key), repeatable_feet(key), link.cost));
        solve_layer(states, &costs, col, from, &mut layer_buf)
    };
    let layer_start = g.single_nodes.len();
    push_layer(&mut g.single_nodes, col, layer, g.prev_links.len());

    let shape = tap_run::find_shape(table, col, layer.slots());
    let mut settled = Settled {
        solved: start + 1,
        start: layer_start,
        shape,
    };
    let next = g.rows.get(start + 1);
    if shape.is_none() && next.is_some_and(|next| continues_run(next, &g.rows[start])) {
        settled = if let Some(settling) = g.settle_table {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            if WIDE {
                // SAFETY: caller enabled AVX2 when `WIDE` is true.
                unsafe { tap_settle::settle_wide(g, table, settling, layer, (col, start + 1)) }
            } else {
                tap_settle::settle_baseline(g, table, settling, layer, (col, start + 1))
            }
            #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
            tap_settle::settle_baseline(g, table, settling, layer, (col, start + 1))
        } else {
            settle_by_state(g, states, table, settled, (layer, col))
        };
    } else {
        store_costs(g, layer);
    }
    let Settled {
        solved,
        start: layer_start,
        shape,
    } = settled;
    if let Some(shape) = shape {
        let run_end = {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            if WIDE {
                // SAFETY: caller enabled AVX2 when `WIDE` is true.
                unsafe { tap_run::solve_run_wide(g, table, shape, solved) }
            } else {
                tap_run::solve_run_baseline(g, table, shape, solved)
            }
            #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
            tap_run::solve_run_baseline(g, table, shape, solved)
        };
        if run_end > solved {
            return Some((run_end, g.single_nodes.len() - tap_run::TAP_LAYER));
        }
    }
    Some((solved, layer_start))
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
pub(super) fn solve_taps_wide(
    g: &mut StepParityGenerator,
    start: usize,
    prev_start: usize,
    elapsed: f32,
) -> Option<(usize, usize)> {
    solve_taps_dispatch::<true>(g, start, prev_start, elapsed)
}

pub(super) fn solve_taps_baseline(
    g: &mut StepParityGenerator,
    start: usize,
    prev_start: usize,
    elapsed: f32,
) -> Option<(usize, usize)> {
    solve_taps_dispatch::<false>(g, start, prev_start, elapsed)
}

#[cfg(test)]
pub(super) fn solve_taps(
    g: &mut StepParityGenerator,
    start: usize,
    prev_start: usize,
    elapsed: f32,
) -> Option<(usize, usize)> {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 was just detected.
        return unsafe { solve_taps_wide(g, start, prev_start, elapsed) };
    }
    solve_taps_baseline(g, start, prev_start, elapsed)
}

#[cfg(test)]
mod tests {
    use super::super::{dance_single_cache, parity_gen, row_cost_ctx, row_map_reset, row_new};
    use super::super::{row_step, tap_list};
    use super::*;

    // Every arrangement after every kind of step: either side, a jump, or a foot
    // that stays on its hold.
    fn load_layer(g: &mut StepParityGenerator) {
        const STEPS: [u32; 4] = [0x01, 0x04, 0x05, 0x45];
        g.single_nodes.clear();
        g.prev_links.clear();
        let columns = (0..SINGLE_STATE_COUNT).filter(|&key| STATE_BASE4[key].id != NO_ARRANGEMENT);
        for key in columns {
            let step = STEPS[g.single_nodes.len() % 4] << 24;
            let cost = (g.single_nodes.len() * 7 % 31) as f32 * 97.0;
            g.single_nodes.push(key as u32 | step);
            g.prev_links.push(LayerLink { cost });
        }
        assert_eq!(g.single_nodes.len(), ARRANGEMENTS);
    }

    #[test]
    fn tabulated_taps_match_general_solver() {
        let mut g = parity_gen(dance_single_cache(), true);
        let mut steps = row_step::RowSteps::default();
        for case in 0..SINGLE_COLS * 8 {
            let elapsed = [0.05, 0.15, 0.3, 0.75][case / 2 % 4];
            let (mut before, mut tap) = (row_new(), row_new());
            before.has_live_hold = case % 2 == 1;
            tap.second = elapsed;
            tap.note_mask = 1 << (case / 8);
            tap.note_count = 1;
            assert!(tap_list::is_plain_tap(&tap));
            g.rows = vec![before, tap];

            load_layer(&mut g);
            let solved = solve_taps(&mut g, 1, 0, elapsed);
            assert_eq!(solved, Some((2, ARRANGEMENTS)));
            let nodes = std::mem::take(&mut g.single_nodes);
            let costs: Vec<f32> = g.prev_links.iter().map(|link| link.cost).collect();

            load_layer(&mut g);
            g.next_links.clear();
            row_map_reset::<SINGLE_COLS, true>(&mut g.state_map, SLOTS);
            let (layout, placements) = (g.layout, g.placements.for_row(&tap));
            row_step::solve_row::<SINGLE_COLS, true>(
                &mut g,
                &mut steps,
                placements,
                0,
                usize::MAX,
                ARRANGEMENTS,
                &tap,
                row_cost_ctx(&tap, layout),
                elapsed,
                before.has_live_hold,
            );
            assert_eq!(nodes, g.single_nodes, "case {case}");
            let general = g.next_links.iter().map(|link| link.cost);
            assert!(general.eq(costs), "case {case}");
        }
    }
}
