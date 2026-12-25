// Dance-single taps that settle into a run.
//
// Once a plain tap is solved, one heel is on the tapped column and the other foot's
// heel and toe are on remaining columns or unplaced. Jumps and holds before it leave
// toes down for some taps, until a layer has the eight states of a run. Those are one
// vector in `tap_run`. Here a layer has such a vector for each column the toe can be
// on, with the tapped column standing for no toe just as it does for no heel. A state
// that stays behind then keeps its slot, and a tap only moves what is on the previous
// and the tapped column.
//
// The general loop breaks ties by insertion order, so each state carries a tag that
// orders the layer the same way: those of the edges out of a state are twice its own,
// plus one for the right foot, and a new state has the lowest of the edges into it. A
// solved row needs two arena words, for which edges won their merge. The last layer is
// written out as nodes.
//
// Cache contract: process lifetime, shared by all threads through a OnceLock and
// immutable once built. Creating parity scratch warms it without allocating. It has a
// fixed size of 8 KiB with every pair of columns present, so lookups never miss, evict,
// or allocate, and every row does the same bounded amount of work.
use super::lanes;
use super::lanes::{LANES, Lanes, Words};
use super::tap_list::continues_run;
#[cfg(test)]
use super::tap_list::solvable_gap;
use super::tap_row::{TAP_SLOTS, TapLayer, TapStates};
use super::tap_run::{self, FOOTSWITCH_COSTS_FROM, ON, RUN_EXIT, TapMove, TapTable};
use super::{
    FOOT_MASKS, LayerLink, Row, SINGLE_COLS, SINGLE_PRED_SHIFT, SLOW_FOOTSWITCH_IGNORE,
    StepParityGenerator, TAP_FEET, foot_idx, is_within, tap_footswitch_cost,
};
use std::mem::MaybeUninit;
use std::sync::OnceLock;

// Slots are `toe * LANES + foot * SINGLE_COLS + heel`, by the foot that tapped and the
// columns of the other.
pub(super) const SLOTS: usize = SINGLE_COLS * LANES;
// Written-out layers keep their rank and slot in the predecessor field, below those of
// runs and above every distance the general loop can store.
pub(super) const SETTLE_EXIT: u32 = RUN_EXIT - (SLOTS * SLOTS) as u32;
// Tags double with every row. Within this many they stay apart from those of states
// that are not there, which begin with all bits set.
const MAX_ROWS: usize = 24;

const ALL: u32 = u32::MAX;
const FOOT: Words = [0, 0, 0, 0, 1, 1, 1, 1];

/// The state key of a slot after a tap on `col`, or all bits set if both parts of the
/// other foot would be on one column.
const fn slot_key(col: usize, slot: usize) -> u32 {
    let (toe, foot, heel) = (slot / LANES, slot / SINGLE_COLS % 2, slot % SINGLE_COLS);
    if toe == heel && toe != col {
        return u32::MAX;
    }
    let tapped = foot_idx(TAP_FEET[foot]);
    let other = foot_idx(TAP_FEET[1 - foot]) as u32;
    let mut key = (tapped as u32) << (3 * col) | (FOOT_MASKS[tapped] as u32) << 24;
    if heel != col {
        key |= other << (3 * heel);
    }
    if toe != col {
        key |= (other + 1) << (3 * toe);
    }
    key
}

static SLOT_KEYS: [[u32; SLOTS]; SINGLE_COLS] = {
    let mut keys = [[0; SLOTS]; SINGLE_COLS];
    let mut index = 0;
    while index < SINGLE_COLS * SLOTS {
        keys[index / SLOTS][index % SLOTS] = slot_key(index / SLOTS, index % SLOTS);
        index += 1;
    }
    keys
};

/// Slots by their name in `tap_row`.
static ENTRY_SLOTS: [[u8; SLOTS]; SINGLE_COLS] = {
    let mut slots = [[0; SLOTS]; SINGLE_COLS];
    let mut index = 0;
    while index < SINGLE_COLS * SLOTS {
        let (col, name) = (index / SLOTS, index % SLOTS);
        let mut slot = 0;
        while slot < SLOTS {
            if slot_key(col, slot) == TAP_SLOTS[col][name].key {
                slots[col][name] = slot as u8;
            }
            slot += 1;
        }
        index += 1;
    }
    slots
};

/// Fixed costs of tapping one column after another by slot, with the other foot
/// (`cross`) or with the foot that tapped last (`same`).
#[repr(C, align(32))]
struct Move {
    // Without the sideswitch, for rows that charge a footswitch before it, then with it.
    cross: [[Words; SINGLE_COLS]; 2],
    same: [[Words; SINGLE_COLS]; 2],
}

pub(super) struct SettleTable([[Move; SINGLE_COLS]; SINGLE_COLS]);

/// The table for processors with vectors of eight lanes. On others, solving the taps state
/// by state is faster.
pub(super) fn settle_table(states: &TapStates) -> Option<&'static SettleTable> {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let is_worth_it = is_x86_feature_detected!("avx2");
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    let is_worth_it = false;
    is_worth_it.then(|| built_table(states))
}

fn built_table(states: &TapStates) -> &'static SettleTable {
    static TABLE: OnceLock<SettleTable> = OnceLock::new();
    let costs = |last: usize, col: usize, swap: usize| {
        [false, true].map(|with_side| {
            std::array::from_fn(|toe| {
                std::array::from_fn(|lane| {
                    let foot = lane / SINGLE_COLS;
                    let key = SLOT_KEYS[last][toe * LANES + lane];
                    if key == u32::MAX {
                        return 0;
                    }
                    states
                        .cost_after(key, col, foot ^ swap, swap == 0, with_side)
                        .to_bits()
                })
            })
        })
    };
    TABLE.get_or_init(|| {
        SettleTable(std::array::from_fn(|last| {
            std::array::from_fn(|col| Move {
                cross: costs(last, col, 1),
                same: costs(last, col, 0),
            })
        }))
    })
}

/// A layer by toe column. States that are not there cost infinitely much.
#[derive(Clone, Copy)]
struct Layer<V> {
    costs: [V; SINGLE_COLS],
    tags: [V; SINGLE_COLS],
}

/// The edges that won their merge, by the slot they leave: those of the foot that did
/// not tap last, and of the one that did.
type Won = [u32; 2];

/// The two columns that are neither of two others.
static REST: [[[u8; 2]; SINGLE_COLS]; SINGLE_COLS] = {
    let mut rest = [[[0; 2]; SINGLE_COLS]; SINGLE_COLS];
    let mut index = 0;
    while index < SINGLE_COLS * SINGLE_COLS {
        let (a, b) = (index / SINGLE_COLS, index % SINGLE_COLS);
        let (mut col, mut len) = (0, 0);
        while col < SINGLE_COLS && len < 2 {
            if col != a && col != b {
                rest[a][b][len] = col as u8;
                len += 1;
            }
            col += 1;
        }
        index += 1;
    }
    rest
};

/// The costs of all edges of one foot. Between the fixed costs and those of moving come
/// `charges`, one after the other.
#[inline(always)]
fn edge_costs<V: Lanes>(cost: V, fixed: &Words, charges: Option<[V; 2]>, step: V) -> V {
    let mut fixed = V::load(fixed);
    if let Some([footswitch, side]) = charges {
        fixed = fixed.add(footswitch).add(side);
    }
    cost.add(fixed.add(step))
}

// Functions over all toe columns are written out, as closures over vectors may not inline
// into code compiled for wider ones.
#[inline(always)]
fn all_edge_costs<V: Lanes>(
    [a, b, c, d]: &[V; SINGLE_COLS],
    fixed: &[Words; SINGLE_COLS],
    charges: Option<[V; 2]>,
    step: V,
) -> [V; SINGLE_COLS] {
    [
        edge_costs(*a, &fixed[0], charges, step),
        edge_costs(*b, &fixed[1], charges, step),
        edge_costs(*c, &fixed[2], charges, step),
        edge_costs(*d, &fixed[3], charges, step),
    ]
}

#[inline(always)]
fn lowest_cost<V: Lanes>([a, b, c, d]: [V; SINGLE_COLS]) -> V {
    a.min(b).min(c.min(d)).lowest()
}

#[inline(always)]
fn lowest_tag<V: Lanes>([a, b, c, d]: [V; SINGLE_COLS]) -> V {
    a.least(b).least(c.least(d)).least_of_half()
}

/// The tags where costs are the lowest, and all bits elsewhere.
#[inline(always)]
fn tags_at<V: Lanes>(lowest: V, costs: V, tags: V) -> V {
    V::splat(ALL).or_else(costs.equals(lowest), tags)
}

#[inline(always)]
fn equal_bits<V: Lanes>(rows: &[V; SINGLE_COLS], word: V) -> u32 {
    equal_bits_at(rows, 0, word)
        | equal_bits_at(rows, 1, word)
        | equal_bits_at(rows, 2, word)
        | equal_bits_at(rows, 3, word)
}

#[inline(always)]
fn equal_bits_at<V: Lanes>(rows: &[V; SINGLE_COLS], toe: usize, word: V) -> u32 {
    rows[toe].equals(word).mask_bits() << (toe * LANES)
}

/// Edges into the slots they stay in, but for those of the heel columns that merge.
#[derive(Clone, Copy)]
struct Edges<V> {
    costs: V,
    // The tag of the state each leaves, and the lowest tag of any edge into its slot.
    from: V,
    first: V,
}

/// Merges the slots of the previous and the tapped column in each half into that of the
/// tapped one, and empties the other.
#[inline(always)]
fn merge_heels<V: Lanes>(edges: Edges<V>, on_last: V, on_col: V) -> Edges<V> {
    let (all, absent) = (V::splat(ALL), V::splat_cost(f32::INFINITY));
    let merging = on_last.or(on_col);
    let costs = absent.or_else(merging, edges.costs);
    let lowest = costs.lowest();
    let from = all
        .or_else(costs.equals(lowest), edges.from)
        .least_of_half();
    let first = all.or_else(merging, edges.first).least_of_half();
    Edges {
        costs: edges.costs.or_else(on_col, lowest).or_else(on_last, absent),
        from: edges.from.or_else(merging, from),
        first: edges.first.or_else(on_col, first).or_else(on_last, all),
    }
}

/// The layer after a tap on `col` with the last one on `last`. Which columns those are is
/// close to random, so it only decides on places in memory.
#[inline(always)]
fn settle_tap<V: Lanes>(
    layer: &mut Layer<V>,
    (last, col): (usize, usize),
    fixed: &Move,
    tap: &TapMove,
    elapsed: f32,
) -> Won {
    let costs = &layer.costs;
    let tags = layer.tags;
    let (all, absent) = (V::splat(ALL), V::splat_cost(f32::INFINITY));
    let (on_last, on_col) = (V::load(&ON.0[last]), V::load(&ON.0[col]));
    let (cross_step, same_step) = tap.steps(last, on_last, elapsed);

    let (mut cross, mut same);
    if is_within(elapsed, FOOTSWITCH_COSTS_FROM, SLOW_FOOTSWITCH_IGNORE) {
        // The tap replaces the other foot, or a toe of its own on a side column.
        let (none, footswitch) = (V::splat(0), V::splat_cost(tap_footswitch_cost(elapsed)));
        let side = V::splat_cost(tap.side);
        let (cross_fixed, same_fixed) = (&fixed.cross[0], &fixed.same[0]);
        let both = [footswitch, side];
        if tap.repeats {
            cross = all_edge_costs(costs, cross_fixed, Some(both), cross_step);
            same = all_edge_costs(costs, same_fixed, None, same_step);
        } else {
            cross = all_edge_costs(costs, cross_fixed, None, cross_step);
            cross[col] = edge_costs(
                costs[col],
                &cross_fixed[col],
                Some([none, side]),
                cross_step,
            );
            let switches = [footswitch.and(on_col), side.and(on_col)];
            same = all_edge_costs(costs, same_fixed, Some(switches), same_step);
            same[col] = edge_costs(costs[col], &same_fixed[col], Some(both), same_step);
        }
    } else {
        cross = all_edge_costs(costs, &fixed.cross[1], None, cross_step);
        same = all_edge_costs(costs, &fixed.same[1], None, same_step);
    }

    // All edges that cross leave the foot that tapped last alone on its column, or
    // unplaced, and end in the half they do not come from.
    let lowest = lowest_cost(cross);
    let from = lowest_tag([
        tags_at(lowest, cross[0], tags[0]),
        tags_at(lowest, cross[1], tags[1]),
        tags_at(lowest, cross[2], tags[2]),
        tags_at(lowest, cross[3], tags[3]),
    ]);
    let crossed_won = equal_bits(&tags, from);
    let (mut crossed, from) = (lowest.swap_halves(), from.swap_halves());
    let mut first = lowest_tag(tags).swap_halves();

    let stayed_won;
    if tap.repeats {
        // Only the state with nothing but the tapping foot has other edges into it, and
        // what stays there wins if marked.
        let lower = crossed.min(same[col]);
        let won = tags_at(lower, crossed, from).least(tags_at(lower, same[col], tags[col]));
        stayed_won = tags[col].equals(won).mask_bits() << (col * LANES);
        crossed = lower;
        first = first.least(tags[col]);
        layer.costs = same;
        layer.tags = tags;
    } else {
        // Parts of the other foot on the tapped column are gone, as are those that
        // were on none, which the previous column stood for.
        let lower = same[last].min(same[col]);
        let without_toe = Edges {
            costs: lower,
            from: tags_at(lower, same[last], tags[last])
                .least(tags_at(lower, same[col], tags[col])),
            first: tags[last].least(tags[col]),
        };
        let without_toe = merge_heels(without_toe, on_last, on_col);
        layer.costs[last] = absent;
        layer.tags[last] = all;
        let mut bits = equal_bits_at(&tags, last, without_toe.from);
        bits |= equal_bits_at(&tags, col, without_toe.from);
        (layer.costs[col], layer.tags[col]) = (without_toe.costs, without_toe.first);
        for toe in REST[last][col] {
            let toe = usize::from(toe) % SINGLE_COLS;
            let edges = Edges {
                costs: same[toe],
                from: tags[toe],
                first: tags[toe],
            };
            let edges = merge_heels(edges, on_last, on_col);
            bits |= equal_bits_at(&tags, toe, edges.from);
            (layer.costs[toe], layer.tags[toe]) = (edges.costs, edges.first);
        }
        stayed_won = bits;
    }
    layer.costs[col] = layer.costs[col].or_else(on_last, crossed);
    layer.tags[col] = layer.tags[col].or_else(on_last, first);
    let foot = V::load(&FOOT);
    for tags in &mut layer.tags {
        *tags = tags.shift_up::<1>().or(foot);
    }
    [crossed_won, stayed_won]
}

#[inline(always)]
fn load_all<V: Lanes>([a, b, c, d]: &[Words; SINGLE_COLS]) -> [V; SINGLE_COLS] {
    [V::load(a), V::load(b), V::load(c), V::load(d)]
}

#[inline(always)]
fn store_all<V: Lanes>([a, b, c, d]: [V; SINGLE_COLS]) -> [Words; SINGLE_COLS] {
    [a.store(), b.store(), c.store(), d.store()]
}

/// The states of a layer in insertion order.
struct Order {
    slots: [u8; SLOTS],
    len: usize,
}

#[inline(always)]
fn order<V: Lanes>(layer: &Layer<V>) -> Order {
    let absent = equal_bits(&layer.costs, V::splat_cost(f32::INFINITY));
    let tags = store_all(layer.tags);
    // Each state comes after those with tags up to its own, itself among them.
    let mut ranks = [V::splat(0); SINGLE_COLS];
    let mut present = !absent;
    while present != 0 {
        let slot = present.trailing_zeros() as usize;
        present &= present - 1;
        let tag = V::splat(tags[slot / LANES][slot % LANES]);
        for (ranks, &tags) in ranks.iter_mut().zip(&layer.tags) {
            *ranks = ranks.plus(tag.least(tags).equals(tag));
        }
    }
    let ranks = store_all(ranks);
    let mut order = Order {
        slots: [0; SLOTS],
        len: (!absent).count_ones() as usize,
    };
    let mut present = !absent;
    while present != 0 {
        let slot = present.trailing_zeros() as usize;
        present &= present - 1;
        // Counted down, as masks are minus one.
        let rank = !ranks[slot / LANES][slot % LANES] as usize;
        order.slots[rank % SLOTS] = slot as u8;
    }
    order
}

/// As `order` if nothing but the eight states of a run is left after a tap on `col`.
#[inline(always)]
fn settled_order<V: Lanes>(layer: &Layer<V>, col: usize) -> Option<Order> {
    let absent = equal_bits(&layer.costs, V::splat_cost(f32::INFINITY));
    if absent != !(0xff << (col * LANES)) {
        return None;
    }
    let tags = layer.tags[col];
    let mut ranks = V::splat(0);
    for tag in tags.store() {
        let tag = V::splat(tag);
        ranks = ranks.plus(tag.least(tags).equals(tag));
    }
    let mut slots = [0; SLOTS];
    for (lane, rank) in ranks.store().into_iter().enumerate() {
        slots[!rank as usize % LANES] = (col * LANES + lane) as u8;
    }
    Some(Order { slots, len: LANES })
}

/// Where settling ended: the first unsolved row, the start of the last layer, and its
/// shape if that is where a run begins.
pub(super) struct Settled {
    pub(super) solved: usize,
    pub(super) start: usize,
    pub(super) shape: Option<usize>,
}

#[inline(always)]
pub(super) fn settle_in<V: Lanes>(
    g: &mut StepParityGenerator,
    runs: &TapTable,
    table: &SettleTable,
    entry: &TapLayer,
    (mut col, start): (usize, usize),
) -> Settled {
    let absent = [f32::INFINITY.to_bits(); LANES];
    let (mut costs, mut tags) = ([absent; SINGLE_COLS], [[ALL; LANES]; SINGLE_COLS]);
    for (rank, (slot, cost)) in entry.states().enumerate() {
        let slot = usize::from(ENTRY_SLOTS[col][slot]);
        costs[slot / LANES % SINGLE_COLS][slot % LANES] = cost.to_bits();
        tags[slot / LANES % SINGLE_COLS][slot % LANES] = rank as u32;
    }
    let mut layer = Layer::<V> {
        costs: load_all(&costs),
        tags: load_all(&tags),
    };

    let mut words = [MaybeUninit::<Won>::uninit(); MAX_ROWS];
    let mut last = &g.rows[start - 1];
    let mut solved = start;
    let mut shape = None;
    let mut settled = None;
    for (row, word) in g.rows[start..].iter().zip(&mut words) {
        if !continues_run(row, last) {
            break;
        }
        let next = row.note_mask.trailing_zeros() as usize % SINGLE_COLS;
        word.write(settle_tap(
            &mut layer,
            (col, next),
            &table.0[col][next],
            runs.tap(col, next),
            row.second - last.second,
        ));
        (last, col) = (row, next);
        solved += 1;
        settled = settled_order(&layer, col);
        if let Some(order) = &settled {
            shape = tap_run::find_order(runs, col, &order.slots);
            if shape.is_some() {
                break;
            }
        }
    }

    // Backtracking needs the number of rows to find the layer before them.
    let len = solved - start;
    // SAFETY: the loop wrote the first `len` entries of `words`.
    let words = unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<Won>(), len) };
    let order = settled.unwrap_or_else(|| order(&layer));
    let slots = order.slots[..order.len].iter();
    let slots = slots.map(|&slot| usize::from(slot) % SLOTS);
    let nodes = &mut g.single_nodes;
    nodes.reserve(2 * len + 1 + order.len);
    nodes.extend(words.iter().flatten());
    nodes.push(len as u32);
    let layer_start = nodes.len();
    nodes.extend(slots.clone().enumerate().map(|(rank, slot)| {
        let exit = SETTLE_EXIT + (rank * SLOTS + slot) as u32;
        SLOT_KEYS[col][slot] | exit << SINGLE_PRED_SHIFT
    }));
    let costs = store_all(layer.costs);
    g.prev_links.clear();
    g.prev_links.extend(slots.map(|slot| LayerLink {
        cost: f32::from_bits(costs[slot / LANES][slot % LANES]),
    }));
    Settled {
        solved,
        start: layer_start,
        shape,
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
#[inline(never)]
pub(super) fn settle_wide(
    g: &mut StepParityGenerator,
    runs: &TapTable,
    table: &SettleTable,
    entry: &TapLayer,
    at: (usize, usize),
) -> Settled {
    settle_in::<lanes::Wide>(g, runs, table, entry, at)
}

#[inline(never)]
pub(super) fn settle_baseline(
    g: &mut StepParityGenerator,
    runs: &TapTable,
    table: &SettleTable,
    entry: &TapLayer,
    at: (usize, usize),
) -> Settled {
    settle_in::<lanes::Baseline>(g, runs, table, entry, at)
}

/// Solves plain taps from a row on that follow a tap solved into the layer `entry`, up to
/// where a run begins. Takes the column of that tap and the row, which must continue it.
#[cfg(test)]
pub(super) fn settle_taps(
    g: &mut StepParityGenerator,
    runs: &TapTable,
    table: &SettleTable,
    entry: &TapLayer,
    at: (usize, usize),
) -> Settled {
    debug_assert!(solvable_gap(g.rows[at.1].second - g.rows[at.1 - 1].second));
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 was just detected.
        return unsafe { settle_wide(g, runs, table, entry, at) };
    }
    settle_baseline(g, runs, table, entry, at)
}

/// Follows the solved path back from the written-out node `cur` for row `end - 1`,
/// storing each row's key from `keys_at` on, past the words still to be read. Returns the
/// first of the rows and the node solved before it.
pub(super) fn backtrack_settled(
    g: &mut StepParityGenerator,
    keys_at: usize,
    cur: usize,
    end: usize,
) -> (usize, usize) {
    const HALF: u32 = 0x0f0f_0f0f;
    let exit = (g.single_nodes[cur] >> SINGLE_PRED_SHIFT & 0xfff) - SETTLE_EXIT;
    let (rank, mut slot) = (exit as usize / SLOTS, exit as usize % SLOTS);
    let mut index = cur - rank - 1;
    let start = end - g.single_nodes[index] as usize;
    let tapped = |row: &Row| row.note_mask.trailing_zeros() as usize % SINGLE_COLS;
    let mut col = tapped(&g.rows[end - 1]);
    for row in (start..end).rev() {
        index -= 2;
        let [crossed, stayed] = [g.single_nodes[index], g.single_nodes[index + 1]];
        g.single_nodes[keys_at + row] = SLOT_KEYS[col][slot];
        let last = tapped(&g.rows[row - 1]);
        let (toe, foot, heel) = (slot / LANES, slot & SINGLE_COLS, slot % SINGLE_COLS);
        // What is on the tapped column now was there or on none before. Edges that merge
        // there are marked if they won. If none did, or the slot is that of the foot that
        // tapped last alone, the other foot tapped.
        let column = |at: usize| 1u32 << at | u32::from(at == col) << last;
        let mut toes = column(toe);
        let mut from = 0;
        while toes != 0 {
            from |= column(heel) << (toes.trailing_zeros() as usize * LANES + foot);
            toes &= toes - 1;
        }
        let is_alone = toe == col && heel == last;
        if is_alone && last != col {
            from = 0;
        } else if is_alone || last != col {
            from &= stayed;
        }
        if from == 0 {
            from = crossed & HALF << (SINGLE_COLS - foot);
        }
        slot = from.trailing_zeros() as usize % SLOTS;
        col = last;
    }
    let key = SLOT_KEYS[col][slot];
    let is_key = |&node: &u32| node & super::SINGLE_STATE_MASK == key;
    let before = g.single_nodes[..index].iter().rposition(is_key);
    (start, before.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::super::{chosen_keys, dance_single_cache, parity_finish, parity_gen, row_new};
    use super::*;

    // Mostly taps, with other rows before some, and gaps on both sides of every cutoff.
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
        let spacing = 3 + seed as usize / 8 % 12;
        let mut second = 0.0;
        let mut row = |_| {
            second += GAPS[next(gaps)];
            let mut row = row_new();
            row.second = second;
            row.note_mask = 1 << next(SINGLE_COLS);
            if next(spacing) == 0 {
                row.note_mask |= 1 << next(SINGLE_COLS) | 1 << next(SINGLE_COLS);
                if next(3) == 0 {
                    row.hold_mask = 1 << next(SINGLE_COLS) & !row.note_mask;
                    row.has_live_hold = row.hold_mask != 0 && next(2) == 0;
                    row.mine_mask = 1 << next(SINGLE_COLS) & !row.note_mask;
                }
            }
            row.note_count = row.note_mask.count_ones() as u8;
            row
        };
        (0..200).map(&mut row).collect()
    }

    fn solve(seed: u32, tabulated: bool, settles: bool) -> (Vec<u32>, Vec<u32>) {
        let mut g = parity_gen(dance_single_cache(), true);
        g.settle_table = g.tap_states.filter(|_| settles).map(built_table);
        if !tabulated {
            (g.tap_states, g.tap_table, g.single_table) = (None, None, None);
        }
        g.rows = random_rows(seed);
        assert!(parity_finish(&mut g));
        let costs = g.prev_links.iter().map(|link| link.cost.to_bits());
        (chosen_keys(&g).to_vec(), costs.collect())
    }

    #[test]
    fn mixed_charts_match_general_solver() {
        for seed in 0..256 {
            let expected = solve(seed, false, false);
            assert_eq!(solve(seed, true, true), expected, "seed {seed}");
            assert_eq!(solve(seed, true, false), expected, "seed {seed}");
        }
    }

    type Settle =
        fn(&mut StepParityGenerator, &TapTable, &SettleTable, &TapLayer, (usize, usize)) -> Settled;

    #[test]
    fn kernels_agree() {
        for seed in 0..256 {
            let run = |settle: Settle| {
                let mut g = parity_gen(dance_single_cache(), false);
                g.rows = random_rows(seed);
                for row in &mut g.rows {
                    let col = row.note_mask.trailing_zeros();
                    *row = Row {
                        second: row.second,
                        note_mask: 1 << col,
                        note_count: 1,
                        ..row_new()
                    };
                }
                // States with toes, at costs that sometimes tie.
                let col = g.rows[0].note_mask.trailing_zeros() as usize;
                let mut entry = TapLayer::default();
                for (slot, state) in TAP_SLOTS[col].iter().enumerate() {
                    if state.key != u32::MAX && (slot * 7 + seed as usize) % 5 < 3 {
                        entry.push(slot, ((slot * 5 + seed as usize) % 7) as f32 * 40.0);
                    }
                }
                let (runs, table) = (g.tap_table.unwrap(), built_table(g.tap_states.unwrap()));
                let settled = settle(&mut g, runs, table, &entry, (col, 1));
                let costs = g.prev_links.iter().map(|link| link.cost.to_bits());
                let costs: Vec<_> = costs.collect();
                (settled.solved, settled.shape, costs, g.single_nodes)
            };
            let detected = run(settle_taps);
            assert_eq!(run(settle_in::<lanes::Baseline>), detected, "seed {seed}");
            assert_eq!(run(settle_in::<lanes::Arrays>), detected, "seed {seed}");
        }
    }

    #[test]
    fn settle_table_stays_compact() {
        assert_eq!(size_of::<SettleTable>(), 8 * 1024);
    }
}
