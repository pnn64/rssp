// One dynamic-programming step for dance-single rows outside tap runs.
//
// This relaxes the same edges as `row_step`, whose notes on order and rounding
// hold here too. All placements of a row leave from the same state, so they are
// laid out by lane and costed side by side. A cost that does not apply adds zero,
// which changes no nonnegative sum. What remains to do edge by edge is finding the
// result, which goes by its arrangement and the feet that moved instead of by
// hashing its key.
//
// Cache contract: process lifetime, shared by all threads through a OnceLock and
// immutable once built. Creating parity scratch warms it without allocating. It
// has a fixed size under 68 KiB, half of it unused entries between arrangements, and
// holds every placement and arrangement, so lookups never miss, evict, or
// allocate.
use super::lanes;
use super::lanes::{LANES, Lanes, Words};
use super::row_step::{
    MAX_PLACED, PlacementTable, key_clears, on_one_side, repeatable_feet, spots, weigh,
};
use super::tap_list::{MAX_ENTRY_COST, ranked_cost, solvable_gap};
use super::tap_row::{ARRANGEMENTS, START};
use super::{
    BRACKETJACK_WEIGHT, BRACKETTAP_WEIGHT, DOUBLESTEP_WEIGHT, FOOT_MASKS, HOLDSWITCH_WEIGHT,
    INVALID_COLUMN, LEFT_FOOT_MASK, LayerLink, MINE_WEIGHT, MISSED_FOOTSWITCH_WEIGHT,
    NO_ARRANGEMENT, OTHER_FOOT_IDXS, RIGHT_FOOT_MASK, Row, RowCostCtx, SIDESWITCH_WEIGHT,
    SINGLE_COLS, SINGLE_PRED_SHIFT, SINGLE_STATE_COUNT, SINGLE_STATE_MASK, SLOW_BRACKET_THRESHOLD,
    SLOW_BRACKET_WEIGHT, SPIN_WEIGHT, START_BASE4, STATE_BASE4, StageLayout, StateBase4,
    StepParityGenerator, layout_hold_switch_cost, layout_movement_cost, row_cost_ctx,
    tap_footswitch_cost, tap_jack_cost,
};
use std::mem::MaybeUninit;
use std::sync::OnceLock;

const MASKS: usize = 1 << SINGLE_COLS;
// Only four notes have more placements than lanes.
const MASK_BLOCKS: usize = 2;
const BLOCKS: usize = MASKS + 1;
// A foot comes from one of the columns, or if unplaced from the entry after them.
// The others are never used, and make any number a valid index once masked.
const SOURCES: usize = 2 * SINGLE_COLS;
// Above the size of every layer.
const MAX_STATES: usize = 512;

// State keys hold the feet that moved, one bit each, from here on, and the feet on
// holds above them.
const MOVED_SHIFT: u32 = 24;
// While a row is being solved, new states keep the number of their arrangement in
// the predecessor field, next to the feet that moved. Both make up the result.
const ID_SHIFT: u32 = 16;
const RESULTS: usize = 1 << 12;
const VACANT: u16 = u16::MAX;
// Below the number, table entries hold the second spin class of `spin_class4`.
const SPIN_MASK: u32 = 0b11;

const ALL: u32 = u32::MAX;

/// What up to eight placements of one mask decide on their own, by lane.
#[derive(Clone, Copy)]
#[repr(C, align(32))]
struct Block {
    // Placed feet in their key columns, as moved feet, and as whole bytes.
    key: Words,
    moved: Words,
    placed: Words,
    spots: Words,
    // Where a foot was if it is on the other side of a footswitch or sideswitch.
    switch_spots: Words,
    side_spots: Words,
    one_side: Words,
    // Whether a left foot is placed, and whether both feet of a side are.
    left: Words,
    left_pair: Words,
    right_pair: Words,
    twisted: Words,
    // The column each foot reaches from each source column, with bit two set for a
    // bracket. Where that is free, the source itself.
    reach: [[[u8; LANES]; SINGLE_COLS]; MAX_PLACED],
}

const BLOCK: Block = Block {
    key: [0; LANES],
    moved: [0; LANES],
    placed: [0; LANES],
    spots: [0; LANES],
    switch_spots: [0; LANES],
    side_spots: [0; LANES],
    one_side: [0; LANES],
    left: [0; LANES],
    left_pair: [0; LANES],
    right_pair: [0; LANES],
    twisted: [0; LANES],
    reach: [[[0; LANES]; SINGLE_COLS]; MAX_PLACED],
};

/// The placements of one active mask.
#[derive(Clone, Copy, Default)]
struct Placements {
    fields: u32,
    first: u8,
    len: u8,
    on_side: bool,
}

/// What an edge takes from the arrangement it leaves.
#[derive(Clone, Copy)]
#[repr(C, align(32))]
struct Source {
    // As from `key_clears`.
    left_clear: [u32; 4],
    right_clear: [u32; 4],
    // Holdswitches onto each column by the number of the foot holding it, modulo four.
    // They cost nothing if a foot of that side already stands there.
    switches: [[u32; 4]; SINGLE_COLS],
    spots: u32,
    // The spin class it spins to, if any.
    spins_to: u32,
    // Each foot's index by source.
    from: [u8; MAX_PLACED],
}

pub(super) struct SingleTable {
    blocks: [Block; BLOCKS],
    // By active mask, each of which some placement covers.
    placements: [Placements; MASKS],
    // By arrangement, then the start of a chart.
    sources: [Source; ARRANGEMENTS + 1],
    // Facing cost, then arrangement and spin class, by column bits of a key.
    results: [[u32; 2]; SINGLE_STATE_COUNT],
    // By source and target column.
    movement: [[f32; SINGLE_COLS]; SINGLE_COLS],
}

impl SingleTable {
    /// The number of the arrangement in a key.
    #[inline(always)]
    pub(super) const fn arrangement(&self, key: u32) -> u8 {
        (self.results[key as usize % SINGLE_STATE_COUNT][1] >> ID_SHIFT) as u8
    }
}

const fn mask_if(applies: bool) -> u32 {
    (applies as u32).wrapping_neg()
}

fn source(
    layout: &StageLayout,
    columns: usize,
    base: &StateBase4,
    spin: &[u8; SINGLE_STATE_COUNT],
) -> Source {
    let (left_clear, right_clear) = key_clears(columns as u32);
    let [_, feet @ ..] = base.where_the_feet_are;
    let switches = |column: usize| {
        // The right toe is number four.
        [3, 0, 1, 2].map(|foot| {
            let from = feet[foot];
            let side = [LEFT_FOOT_MASK, RIGHT_FOOT_MASK][foot / 2];
            let cost = if base.spots & spots(side, 1 << column) != 0 {
                0.0
            } else if from == INVALID_COLUMN {
                HOLDSWITCH_WEIGHT
            } else {
                layout_hold_switch_cost(layout, column, from as usize)
            };
            cost.to_bits()
        })
    };
    Source {
        left_clear,
        right_clear,
        switches: std::array::from_fn(switches),
        spots: base.spots,
        // Two states facing backward in opposite turns, classes one and two, spin.
        spins_to: match spin[columns] & 0b11 {
            1 => 2,
            2 => 1,
            _ => ALL,
        },
        from: feet.map(|column| {
            if column == INVALID_COLUMN {
                SINGLE_COLS as u8
            } else {
                column as u8
            }
        }),
    }
}

fn build_blocks(layout: &StageLayout, all: &PlacementTable, table: &mut SingleTable) {
    let mut first = 0;
    for (mask, out) in table.placements.iter_mut().enumerate() {
        let placements = all.get(mask as u8);
        *out = Placements {
            fields: placements[0].fields,
            first: first as u8,
            len: placements.len() as u8,
            on_side: layout.side_mask & mask as u8 != 0,
        };
        for (index, placement) in placements.iter().enumerate() {
            let (block, lane) = (&mut table.blocks[first + index / LANES], index % LANES);
            block.key[lane] = placement.key;
            block.moved[lane] = u32::from(placement.feet) << MOVED_SHIFT;
            block.placed[lane] = spots(placement.feet, 0xff);
            block.spots[lane] = placement.spots;
            block.switch_spots[lane] = spots(LEFT_FOOT_MASK, placement.right_cols)
                | spots(RIGHT_FOOT_MASK, placement.left_cols);
            block.side_spots[lane] = spots(!placement.feet & 0x0f, layout.side_mask & mask as u8);
            block.one_side[lane] = mask_if(on_one_side(placement.feet));
            block.left[lane] = mask_if(placement.feet & LEFT_FOOT_MASK != 0);
            block.left_pair[lane] = mask_if(placement.feet & LEFT_FOOT_MASK == LEFT_FOOT_MASK);
            block.right_pair[lane] = mask_if(placement.feet & RIGHT_FOOT_MASK == RIGHT_FOOT_MASK);
            block.twisted[lane] = placement.twisted.to_bits();
            for foot in 0..MAX_PLACED {
                let on = placement.feet & FOOT_MASKS[foot + 1] != 0;
                let other = placement.hit[OTHER_FOOT_IDXS[foot + 1]];
                let brackets = usize::from(other != INVALID_COLUMN) * SINGLE_COLS;
                for from in 0..SINGLE_COLS {
                    // Moving onto the foot's other half costs nothing either.
                    let moves = on && other != from as i8;
                    block.reach[foot][from][lane] = if moves {
                        (brackets + placement.hit[foot + 1] as usize) as u8
                    } else {
                        from as u8
                    };
                }
            }
        }
        first += placements.len().div_ceil(LANES);
    }
    assert_eq!(first, BLOCKS);
}

fn build_table(
    layout: &StageLayout,
    placements: &PlacementTable,
    facing: &[f32; SINGLE_STATE_COUNT],
    spin: &[u8; SINGLE_STATE_COUNT],
) -> SingleTable {
    #[allow(clippy::large_stack_arrays)] // Built once, on its way into the static.
    let mut table = SingleTable {
        blocks: [BLOCK; BLOCKS],
        placements: [Placements::default(); MASKS],
        // The start comes last. The other entries are filled in below.
        sources: [source(layout, 0, &START_BASE4, spin); ARRANGEMENTS + 1],
        results: std::array::from_fn(|columns| {
            let raw_id = STATE_BASE4[columns].id;
            let id = u32::from(if raw_id == NO_ARRANGEMENT { 0 } else { raw_id }) << ID_SHIFT;
            [
                facing[columns].to_bits(),
                id | u32::from(spin[columns] >> 2),
            ]
        }),
        movement: std::array::from_fn(|from| {
            std::array::from_fn(|to| layout_movement_cost(layout, to, from))
        }),
    };
    for (columns, base) in STATE_BASE4.iter().enumerate() {
        if base.id != NO_ARRANGEMENT {
            table.sources[usize::from(base.id)] = source(layout, columns, base, spin);
        }
    }
    build_blocks(layout, placements, &mut table);
    table
}

pub(super) fn single_table(
    layout: &StageLayout,
    placements: &PlacementTable,
    facing: &[f32; SINGLE_STATE_COUNT],
    spin: &[u8; SINGLE_STATE_COUNT],
) -> &'static SingleTable {
    static TABLE: OnceLock<SingleTable> = OnceLock::new();
    TABLE.get_or_init(|| build_table(layout, placements, facing, spin))
}

/// Costs shared by every edge of a row, zero where the row charges nothing.
struct RowCosts {
    elapsed: f32,
    doublestep: f32,
    bracket_jack: f32,
    slow_bracket: f32,
    footswitch: f32,
    missed_footswitch: f32,
    jack: f32,
    mine_fields: u32,
    held_cols: u8,
}

fn row_costs(row: &Row, ctx: &RowCostCtx, elapsed: f32, after_live_hold: bool) -> RowCosts {
    let has_mines = ctx.mine_mask != 0;
    let mines = (0..SINGLE_COLS).filter(|column| ctx.mine_mask >> column & 1 != 0);
    RowCosts {
        elapsed,
        doublestep: weigh(!after_live_hold, DOUBLESTEP_WEIGHT),
        bracket_jack: weigh(ctx.active_mask.count_ones() == 2, BRACKETJACK_WEIGHT),
        slow_bracket: if elapsed > SLOW_BRACKET_THRESHOLD && row.note_count >= 2 {
            (elapsed - SLOW_BRACKET_THRESHOLD) * SLOW_BRACKET_WEIGHT
        } else {
            0.0
        },
        footswitch: if has_mines {
            0.0
        } else {
            tap_footswitch_cost(elapsed)
        },
        missed_footswitch: weigh(has_mines, MISSED_FOOTSWITCH_WEIGHT),
        jack: tap_jack_cost(elapsed),
        mine_fields: mines.fold(0, |fields, column| fields | 0b111 << (3 * column)),
        held_cols: row.hold_mask,
    }
}

/// Movement costs by source and target column, for one foot or for a bracket.
struct Reach {
    steps: [[u32; SINGLE_COLS]; SINGLE_COLS],
    brackets: [[u32; SINGLE_COLS]; SINGLE_COLS],
}

#[inline(always)]
fn row_reach<V: Lanes>(table: &SingleTable, elapsed: f32) -> Reach {
    let mut reach = Reach {
        steps: [[0; SINGLE_COLS]; SINGLE_COLS],
        brackets: [[0; SINGLE_COLS]; SINGLE_COLS],
    };
    let out = reach.steps.iter_mut().zip(&mut reach.brackets);
    for ((steps, brackets), distances) in out.zip(&table.movement) {
        let costs = V::quotients(distances, elapsed);
        steps.copy_from_slice(&costs.store()[..SINGLE_COLS]);
        brackets.copy_from_slice(&costs.mul(V::splat_cost(0.2)).store()[..SINGLE_COLS]);
    }
    reach
}

/// What a row makes of a block, by lane.
#[derive(Clone, Copy)]
#[repr(C, align(32))]
struct RowBlock {
    // Movement of each foot by its source. Coming from nowhere stays zero.
    reach: [[Words; SOURCES]; MAX_PLACED],
    // Costs of an edge that jacks, then of others by `REPEATS`. Plain rows include
    // every other cost added before facing.
    entry: [Words; 4],
    // Where a foot already stands if it stays on its hold, or jacks.
    hold_spots: Words,
    jack_spots: Words,
    // The feet on holds, as key bits.
    held: Words,
    // Bracketing holds with taps, by whether the left and the right side moved.
    bracket: [Words; 4],
}

/// Gathers one bit per foot, each in that foot's byte, where keys hold moved feet.
#[inline(always)]
fn gather_feet<V: Lanes>(bytes: V) -> V {
    let feet = bytes.and(V::splat(0x0804_0201));
    let feet = feet.or(feet.shift_up::<16>());
    feet.or(feet.shift_up::<8>())
        .and(V::splat(0x0f << MOVED_SHIFT))
}

/// The lanes' feet with the left ones in the lowest two bits, and the right ones.
#[inline(always)]
fn by_side<V: Lanes>(moved: V) -> [V; 2] {
    [
        moved.shift_down(MOVED_SHIFT),
        moved.shift_down(MOVED_SHIFT + 2),
    ]
}

/// The cost of tapping with one foot of a side while its other foot holds.
#[inline(always)]
fn bracket_tap<V: Lanes>(pair: &Words, held: V, cost: f32) -> V {
    let one_held = held.pick(&[0, ALL, ALL, 0]);
    V::splat_cost(cost).and(V::load(pair)).and(one_held)
}

#[inline(always)]
fn fill_row_block<V: Lanes, const PLAIN: bool>(
    out: &mut RowBlock,
    block: &Block,
    costs: &RowCosts,
    reach: &Reach,
) {
    for (by_source, columns) in out.reach.iter_mut().zip(&block.reach) {
        for (from, (by_lane, columns)) in by_source.iter_mut().zip(columns).enumerate() {
            *by_lane = V::gather(columns, [&reach.steps[from], &reach.brackets[from]]).store();
        }
    }
    let placed = V::load(&block.spots);
    let on_holds = placed.and(V::splat(spots(0x0f, costs.held_cols)));
    let one_side = V::load(&block.one_side);
    let steps_free = one_side.and(on_holds.is_zero());
    let doublestep = V::splat_cost(costs.doublestep).and(steps_free);
    let left = V::load(&block.left);
    let entry = [
        V::splat_cost(costs.bracket_jack).and(steps_free),
        V::splat(0),
        doublestep.and(left),
        doublestep.without(left),
    ];
    for (out, entry) in out.entry.iter_mut().zip(entry) {
        *out = if PLAIN {
            let slow_bracket = V::splat_cost(costs.slow_bracket).and(one_side);
            entry.add(slow_bracket).add(V::load(&block.twisted)).store()
        } else {
            entry.store()
        };
    }
    if PLAIN {
        return;
    }

    let held = gather_feet(on_holds.is_zero_bytes().xor(V::splat(ALL)));
    out.hold_spots = on_holds.store();
    out.jack_spots = placed.without(on_holds).store();
    out.held = held.shift_up::<4>().store();
    let [left_held, right_held] = by_side(held);
    let taps = [BRACKETTAP_WEIGHT, BRACKETTAP_WEIGHT * (1.0 / costs.elapsed)];
    for (sides, out) in out.bracket.iter_mut().enumerate() {
        let left = bracket_tap(&block.left_pair, left_held, taps[sides % 2]);
        let right = bracket_tap(&block.right_pair, right_held, taps[sides / 2 % 2]);
        *out = left.add(right).store();
    }
}

/// Working storage for one row at a time, clean between rows.
struct Work {
    // Position in the new layer of each result, or `VACANT`.
    found: [u16; RESULTS],
    // Best cost and predecessor of each new state, or all bits set past the last.
    best: [u64; MAX_STATES],
    // State key of each new state, and the number of its arrangement.
    keys: [u32; MAX_STATES],
    blocks: [RowBlock; MASK_BLOCKS],
}

/// Storage reused by every row of a chart. Initialized in place via a cold
/// out-of-line helper so `solve_row_wide` keeps a small stack frame without `__chkstk`.
pub(super) struct SingleRows {
    work: MaybeUninit<Work>,
    ready: bool,
}

impl Default for SingleRows {
    #[inline(always)]
    fn default() -> Self {
        Self {
            work: MaybeUninit::uninit(),
            ready: false,
        }
    }
}

impl SingleRows {
    #[inline(always)]
    fn work_mut(&mut self) -> &mut Work {
        if !self.ready {
            self.init_work();
        }
        // SAFETY: `init_work` initializes `found`, `best`, `keys`, and `blocks`.
        unsafe { self.work.assume_init_mut() }
    }

    #[cold]
    #[inline(never)]
    fn init_work(&mut self) {
        const _: () = assert!(VACANT == u16::MAX);
        let ptr = self.work.as_mut_ptr();
        // SAFETY: `ptr` points to valid aligned `Work` storage; `0xff` fills
        // `found` with `VACANT` (`0xffff`) and `best` with `u64::MAX`, and `0`
        // fills `keys` and `blocks` with zeros (all fields are plain integer arrays).
        unsafe {
            std::ptr::write_bytes(&raw mut (*ptr).found, 0xff, 1);
            std::ptr::write_bytes(&raw mut (*ptr).best, 0xff, 1);
            std::ptr::write_bytes(&raw mut (*ptr).keys, 0x00, 1);
            std::ptr::write_bytes(&raw mut (*ptr).blocks, 0x00, 1);
        }
        self.ready = true;
    }
}

/// What the feet of a state's last step mean for the next, by the highest byte of its
/// key.
#[derive(Clone, Copy)]
struct Stepped {
    // The side that can jack or doublestep, see `repeatable_feet`: neither, left, or
    // right.
    repeats: u8,
    // Whether the left and the right side moved, one bit each.
    sides: u8,
}

static STEPPED: [Stepped; 256] = {
    let mut stepped = [Stepped {
        repeats: 0,
        sides: 0,
    }; 256];
    let mut step = 0;
    while step < stepped.len() {
        let left = step & LEFT_FOOT_MASK as usize != 0;
        let right = step & RIGHT_FOOT_MASK as usize != 0;
        stepped[step] = Stepped {
            repeats: match repeatable_feet((step as u32) << MOVED_SHIFT) {
                0 => 0,
                LEFT_FOOT_MASK => 1,
                _ => 2,
            },
            sides: left as u8 | (right as u8) << 1,
        };
        step += 1;
    }
    stepped
};
// The feet of a side in `Source::spots`, by the numbers in `Stepped::repeats`.
static SIDE_SPOTS: [u32; 4] = [0, 0x0000_ffff, 0xffff_0000, 0];

/// Stands for any number of placements.
const ANY: usize = 0;

/// Relaxes every edge into the new layer in `work` and returns its length. `PLAIN`
/// rows, without holds or mines, compile without those terms, and others with as
/// many holds as `HOLDS`. The number of placements is `WIDTH` unless that is `ANY`.
#[allow(clippy::too_many_lines)] // The terms of one cost, in the order they add up.
#[inline(always)]
fn relax<V: Lanes, const PLAIN: bool, const HOLDS: usize, const WIDTH: usize>(
    table: &SingleTable,
    placements: Placements,
    costs: &RowCosts,
    work: &mut Work,
    layer: impl Iterator<Item = (u32, f32)>,
    is_start: bool,
) -> usize {
    let mut mask = costs.held_cols;
    let hold_columns: [usize; HOLDS] = std::array::from_fn(|_| {
        let column = mask.trailing_zeros() as usize;
        mask &= mask.wrapping_sub(1);
        column
    });
    let width = if WIDTH == ANY {
        usize::from(placements.len)
    } else {
        WIDTH
    };
    let blocks = &table.blocks[usize::from(placements.first)..];
    let (first_blocks, _) = blocks.split_at(width.div_ceil(LANES));
    let zero = V::splat(0);
    let mut len = 0;
    for (index, (key, initial_cost)) in layer.enumerate() {
        let columns = key & (SINGLE_STATE_COUNT as u32 - 1);
        let id = if is_start {
            START
        } else {
            table.arrangement(columns)
        };
        debug_assert!(usize::from(id) <= ARRANGEMENTS);
        // SAFETY: `build_table` clamps unused `results` IDs to 0, so every key yields
        // `id < ARRANGEMENTS`, and `START == ARRANGEMENTS < table.sources.len()`.
        let source = unsafe { table.sources.get_unchecked(usize::from(id)) };
        let from = source.from;
        let Stepped { repeats, sides } = STEPPED[(key >> MOVED_SHIFT) as usize];
        let (repeats, sides_moved) = (usize::from(repeats) % 4, usize::from(sides) % 4);
        let switches: [&[u32; 4]; HOLDS] =
            hold_columns.map(|column| source.switches.get(column).unwrap_or(&[0; 4]));
        let kept = V::splat(columns & !placements.fields);
        let spots = V::splat(source.spots);
        let repeated = spots.and(V::splat(SIDE_SPOTS[repeats]));

        let mut lanes_left = width;
        for (block, row) in first_blocks.iter().zip(&work.blocks) {
            let (moved, jack_spots) = if PLAIN {
                (V::load(&block.moved), V::load(&block.spots))
            } else {
                let stays = V::load(&row.hold_spots).and(spots).is_zero_bytes();
                let moved = gather_feet(V::load(&block.placed).and(stays));
                (moved, V::load(&row.jack_spots))
            };
            let [left, right] = by_side(moved);
            let clear = left
                .pick(&source.left_clear)
                .or(right.pick(&source.right_clear));
            let key = V::load(&block.key);
            let columns = kept.without(clear).or(key);
            let (facing, result) = columns.look_up::<_, WIDTH>(&table.results);

            let not_jacked = jack_spots.and(repeated).is_zero();
            let entry =
                V::load(&row.entry[0]).or_else(not_jacked, V::load(&row.entry[(1 + repeats) % 4]));
            let (mut cost, one_side) = if PLAIN {
                (entry, V::load(&block.one_side))
            } else {
                const MOVES: [u32; 4] = [0, ALL, ALL, ALL];
                let one_side = left.pick(&MOVES).xor(right.pick(&MOVES));
                let no_mine = columns.and(V::splat(costs.mine_fields)).is_zero();
                let mut switch = zero;
                for (&column, by_foot) in hold_columns.iter().zip(switches) {
                    switch = switch.add(key.shift_down(3 * column as u32).pick(by_foot));
                }
                let cost = V::splat_cost(MINE_WEIGHT)
                    .without(no_mine)
                    .add(switch)
                    .add(V::load(&row.bracket[sides_moved]))
                    .add(entry)
                    .add(V::splat_cost(costs.slow_bracket).and(one_side))
                    .add(V::load(&block.twisted));
                (cost, one_side)
            };
            let spins = result
                .and(V::splat(SPIN_MASK))
                .equals(V::splat(source.spins_to));
            let unswitched = spots.and(V::load(&block.switch_spots)).is_zero();
            cost = cost
                .add(facing)
                .add(V::splat_cost(SPIN_WEIGHT).and(spins))
                .add(V::splat_cost(costs.footswitch).without(unswitched));
            if placements.on_side {
                // Feet that stay behind lose their column to the placement. It
                // covers too few columns, or leaves too few feet, for three.
                let first = spots.and(V::load(&block.side_spots));
                let second = first.and(first.plus(V::splat(ALL)));
                let weight = V::splat_cost(SIDESWITCH_WEIGHT);
                let first = weight.without(first.is_zero());
                cost = cost.add(first.add(weight.without(second.is_zero())));
            }
            if !PLAIN {
                cost = cost.add(V::splat_cost(costs.missed_footswitch).without(not_jacked));
            }
            let jack = V::splat_cost(costs.jack).and(one_side).without(not_jacked);
            let reach = V::load(&row.reach[0][usize::from(from[0]) % SOURCES])
                .add(V::load(&row.reach[1][usize::from(from[1]) % SOURCES]))
                .add(V::load(&row.reach[2][usize::from(from[2]) % SOURCES]))
                .add(V::load(&row.reach[3][usize::from(from[3]) % SOURCES]));
            let totals = V::splat_cost(initial_cost).add(cost.add(jack).add(reach));
            let mut keys = result.without(V::splat(SPIN_MASK)).or(columns).or(moved);
            if !PLAIN {
                keys = keys.or(V::load(&row.held));
            }

            // Ordered as by `rank_cost`.
            let ranks = totals.above(V::splat(index as u32));
            let edges = keys.store().into_iter().zip(ranks);
            for (key, rank) in edges.take(lanes_left.min(LANES)) {
                let found = &mut work.found[(key >> ID_SHIFT) as usize & (RESULTS - 1)];
                let is_new = *found == VACANT;
                let state = if is_new { len } else { usize::from(*found) } % MAX_STATES;
                *found = state as u16;
                work.keys[state] = key;
                work.best[state] = work.best[state].min(rank);
                len += usize::from(is_new);
            }
            lanes_left = lanes_left.saturating_sub(LANES);
        }
    }
    len
}

/// One row to solve.
#[derive(Clone, Copy)]
pub(super) struct Step<'a> {
    pub(super) row: &'a Row,
    // Where the layer before starts, and whether that is the start of the chart.
    pub(super) prev_start: usize,
    pub(super) is_start: bool,
    pub(super) elapsed: f32,
    pub(super) after_live_hold: bool,
}

#[inline(always)]
fn solve_row_in<V: Lanes>(
    g: &mut StepParityGenerator,
    table: &SingleTable,
    work: &mut Work,
    step: Step<'_>,
) {
    let Step { row, elapsed, .. } = step;
    let ctx = row_cost_ctx(row, g.layout);
    let placements = table.placements[usize::from(ctx.active_mask) % MASKS];
    let costs = row_costs(row, &ctx, elapsed, step.after_live_hold);
    let is_plain = row.hold_mask | ctx.mine_mask == 0;

    let reach = row_reach::<V>(table, elapsed);
    let blocks = table.blocks[usize::from(placements.first)..].iter();
    let used = usize::from(placements.len).div_ceil(LANES);
    if is_plain {
        for (out, block) in work.blocks.iter_mut().zip(blocks).take(used) {
            fill_row_block::<V, true>(out, block, &costs, &reach);
        }
    } else {
        for (out, block) in work.blocks.iter_mut().zip(blocks).take(used) {
            fill_row_block::<V, false>(out, block, &costs, &reach);
        }
    }

    let layer = g.single_nodes[step.prev_start..].iter().zip(&g.prev_links);
    let layer = layer.map(|(&key, link)| (key, link.cost));
    // Called by name in each arm, as calls through a pointer would not inline and
    // so miss the caller's instructions.
    let start = step.is_start;
    let len = match (row.hold_mask.count_ones(), placements.len) {
        (0, 2) if is_plain => relax::<V, true, 0, 2>(table, placements, &costs, work, layer, start),
        (0, 6) if is_plain => relax::<V, true, 0, 6>(table, placements, &costs, work, layer, start),
        (0, _) if is_plain => {
            relax::<V, true, 0, ANY>(table, placements, &costs, work, layer, start)
        }
        (0, _) => relax::<V, false, 0, ANY>(table, placements, &costs, work, layer, start),
        (1, 2) => relax::<V, false, 1, 2>(table, placements, &costs, work, layer, start),
        (1, 6) => relax::<V, false, 1, 6>(table, placements, &costs, work, layer, start),
        (1, _) => relax::<V, false, 1, ANY>(table, placements, &costs, work, layer, start),
        _ => relax::<V, false, SINGLE_COLS, ANY>(table, placements, &costs, work, layer, start),
    }
    .min(MAX_STATES);

    let prev_len = g.prev_links.len();
    let best = &mut work.best[..len];
    g.next_links.extend(best.iter().map(|&rank| LayerLink {
        cost: ranked_cost(rank),
    }));
    let states = work.keys.iter().zip(&*best).enumerate();
    g.single_nodes.extend(states.map(|(state, (&key, &rank))| {
        let delta = (prev_len + state) as u32 - rank as u32;
        key & SINGLE_STATE_MASK | delta << SINGLE_PRED_SHIFT
    }));
    best.fill(u64::MAX);
    for &key in &work.keys[..len] {
        work.found[(key >> ID_SHIFT) as usize % RESULTS] = VACANT;
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
#[inline(never)]
pub(super) fn solve_row_wide(
    g: &mut StepParityGenerator,
    rows: &mut SingleRows,
    step: Step<'_>,
) -> bool {
    solve_row_with::<lanes::Wide>(g, rows, step)
}

#[inline(never)]
pub(super) fn solve_row_baseline(
    g: &mut StepParityGenerator,
    rows: &mut SingleRows,
    step: Step<'_>,
) -> bool {
    solve_row_with::<lanes::Baseline>(g, rows, step)
}

/// Solves one row into `next_links` using lane vector `V`. Returns whether it could,
/// which takes ordinary timing and costs.
#[inline(always)]
fn solve_row_with<V: Lanes>(
    g: &mut StepParityGenerator,
    rows: &mut SingleRows,
    step: Step<'_>,
) -> bool {
    let valid_cost = |link: &LayerLink| (0.0..MAX_ENTRY_COST).contains(&link.cost);
    let Some(table) = g.single_table else {
        return false;
    };
    if !solvable_gap(step.elapsed) || !g.prev_links.iter().all(valid_cost) {
        return false;
    }
    let work = rows.work_mut();
    solve_row_in::<V>(g, table, work, step);
    true
}

/// Solves one row into `next_links`. Returns whether it could, which takes ordinary
/// timing and costs.
#[cfg(test)]
pub(super) fn solve_row(
    g: &mut StepParityGenerator,
    rows: &mut SingleRows,
    step: Step<'_>,
) -> bool {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 was just detected.
        return unsafe { solve_row_wide(g, rows, step) };
    }
    solve_row_baseline(g, rows, step)
}

#[cfg(test)]
mod tests {
    use super::super::{dance_single_cache, parity_gen, row_map_reset, row_new, row_step};
    use super::*;

    #[test]
    fn single_table_stays_compact() {
        assert!(size_of::<SingleTable>() <= 68 * 1024);
        assert_eq!(size_of::<Block>(), 15 * size_of::<Words>());
    }

    // A third of the arrangements after varied steps, both changing by `round`, or
    // the start of a chart.
    fn load_layer(g: &mut StepParityGenerator, round: usize, is_start: bool) {
        const STEPS: [u32; 9] = [0x01, 0x04, 0x05, 0x45, 0x03, 0x0c, 0x13, 0x0f, 0x55];
        g.single_nodes.clear();
        g.prev_links.clear();
        g.next_links.clear();
        if is_start {
            g.single_nodes.push(0);
            g.prev_links.push(LayerLink { cost: 0.0 });
            return;
        }
        let columns = (0..SINGLE_STATE_COUNT).filter(|&key| STATE_BASE4[key].id != NO_ARRANGEMENT);
        for (index, key) in columns.enumerate().skip(round % 3).step_by(3) {
            let step = STEPS[(index / 3 + round) % STEPS.len()] << 24;
            let cost = ((index + round) * 7 % 31) as f32 * 97.3;
            g.single_nodes.push(key as u32 | step);
            g.prev_links.push(LayerLink { cost });
        }
    }

    // The layers before and after a row, as keys with predecessors and costs.
    fn solved(g: &StepParityGenerator) -> (Vec<u32>, Vec<u32>) {
        let costs = g.next_links.iter().map(|link| link.cost.to_bits());
        (g.single_nodes.clone(), costs.collect())
    }

    fn solve_generally(g: &mut StepParityGenerator, steps: &mut row_step::RowSteps, step: Step) {
        let ctx = row_cost_ctx(step.row, g.layout);
        let solve = if ctx.has_hold || ctx.mine_mask != 0 {
            row_step::solve_row::<SINGLE_COLS, false>
        } else {
            row_step::solve_row::<SINGLE_COLS, true>
        };
        row_map_reset::<SINGLE_COLS, true>(&mut g.state_map, MAX_STATES);
        let (placements, next_start) = (g.placements.for_row(step.row), g.single_nodes.len());
        solve(
            g,
            steps,
            placements,
            step.prev_start,
            if step.is_start { 0 } else { usize::MAX },
            next_start,
            step.row,
            ctx,
            step.elapsed,
            step.after_live_hold,
        );
    }

    #[test]
    fn single_rows_match_general_solver() {
        let mut g = parity_gen(dance_single_cache(), true);
        let mut steps = row_step::RowSteps::default();
        let mut singles = SingleRows::default();
        let mut round = 0;
        // Notes and holds share no column. Some rounds put mines on taken ones.
        for masks in 0u32..1 << (3 * SINGLE_COLS) {
            let (taps, holds, mines) = (masks & 15, masks >> 4 & 15, masks >> 8);
            if taps & holds != 0 || (mines & (taps | holds) != 0 && masks % 5 != 0) {
                continue;
            }
            // Mines add few terms, so their many layouts share out the timings.
            for _ in 0..if mines == 0 { 12 } else { 1 } {
                round += 1;
                let mut row = row_new();
                row.note_mask = taps as u8;
                row.note_count = taps.count_ones() as u8;
                row.hold_mask = holds as u8;
                row.mine_mask = mines as u8;
                let step = Step {
                    row: &row,
                    prev_start: 0,
                    is_start: round % 13 == 0,
                    elapsed: [0.04, 0.15, 0.3, 0.9][round % 4],
                    after_live_hold: round % 5 < 2,
                };

                load_layer(&mut g, round, step.is_start);
                solve_generally(&mut g, &mut steps, step);
                let expected = solved(&g);

                load_layer(&mut g, round, step.is_start);
                assert!(solve_row(&mut g, &mut singles, step));
                assert_eq!(solved(&g), expected, "{row:?}, round {round}");

                // The same without the instructions this machine happens to have.
                for solve in [
                    solve_row_in::<lanes::Baseline>,
                    solve_row_in::<lanes::Arrays>,
                ] {
                    load_layer(&mut g, round, step.is_start);
                    let (table, work) = (g.single_table.unwrap(), singles.work_mut());
                    solve(&mut g, table, work, step);
                    assert_eq!(solved(&g), expected, "undetected, {row:?}, round {round}");
                }
            }
        }
    }

    #[test]
    fn unusual_costs_are_left_to_the_general_solver() {
        let mut g = parity_gen(dance_single_cache(), true);
        let mut singles = SingleRows::default();
        let mut row = row_new();
        row.note_mask = 3;
        row.note_count = 2;
        for (elapsed, cost) in [
            (0.0, 0.0),
            (-1.0, 0.0),
            (f32::NAN, 0.0),
            (0.5, f32::INFINITY),
        ] {
            load_layer(&mut g, 0, false);
            g.prev_links[7].cost += cost;
            let step = Step {
                row: &row,
                prev_start: 0,
                is_start: false,
                elapsed,
                after_live_hold: false,
            };
            assert!(!solve_row(&mut g, &mut singles, step));
            assert_eq!(g.single_nodes.len(), g.prev_links.len());
            assert!(g.next_links.is_empty());
        }
    }
}
