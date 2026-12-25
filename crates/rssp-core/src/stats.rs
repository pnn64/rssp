use crate::routine::RoutineChart;
use crate::row_masks::{MASK_ROWS, row_totals, tap_mask4, tap_mask8, tap_masks};
use crate::scan::find_any;
use crate::timing::{
    JudgableRowCursor, TimingData, beat_to_note_row, beat_to_note_row_f32, has_nonjudgable_rows,
    note_row_to_beat,
};

pub use crate::streams::{
    BreakdownMode, RunDensity, StreamBreakdownLevel, StreamCounts, StreamSegment, Token,
    categorize_measure_density, compute_stream_counts, compute_stream_outputs,
    compute_stream_outputs_with_scratch, format_run_symbol, generate_breakdown,
    generate_breakdowns, stream_breakdown, stream_breakdowns, stream_sequences,
    visit_stream_sequences,
};

// ============================================================================
// Data Structures
// ============================================================================

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ArrowStats {
    pub total_arrows: u32,
    pub left: u32,
    pub down: u32,
    pub up: u32,
    pub right: u32,
    pub total_steps: u32,
    pub jumps: u32,
    pub hands: u32,
    pub mines: u32,
    pub holds: u32,
    pub rolls: u32,
    pub lifts: u32,
    pub fakes: u32,
    pub holding: i32,
}

/// A note category emitted while RSSP minimizes a chart.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartNoteType {
    Tap,
    Hold,
    Roll,
    Mine,
    Lift,
    Fake,
}

/// A complete note event emitted by RSSP's minimized-row pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedChartNote {
    /// Participant on the shared Routine field, zero for ordinary charts.
    pub player: u8,
    pub row_index: usize,
    pub column: usize,
    pub note_type: ChartNoteType,
    pub tail_row_index: Option<usize>,
    /// Index into the simfile's keysound list, when a note has one.
    pub keysound_index: Option<u32>,
}

const NO_TAIL_ROW: u32 = u32::MAX;
const INVALID_NOTE_ROW: u32 = u32::MAX - 1;

#[repr(C)]
#[derive(Clone, Copy)]
struct RawChartNote {
    row_index: u32,
    tail_row_index: u32,
    column: u8,
    note_type: ChartNoteType,
    player: u8,
}

impl From<RawChartNote> for ParsedChartNote {
    fn from(note: RawChartNote) -> Self {
        Self {
            row_index: note.row_index as usize,
            column: note.column as usize,
            note_type: note.note_type,
            tail_row_index: (note.tail_row_index != NO_TAIL_ROW)
                .then_some(note.tail_row_index as usize),
            keysound_index: None,
            player: note.player,
        }
    }
}

#[derive(Clone, Copy)]
struct KeysoundPosition {
    row: usize,
    column: usize,
    index: u32,
}

#[derive(Default)]
struct KeysoundPositions {
    positions: Vec<KeysoundPosition>,
    measure_start: usize,
    first_row: usize,
}

impl KeysoundPositions {
    fn parse_row<const L: usize>(&mut self, line: &[u8], row: usize) -> [u8; L] {
        parse_note_row_with(line, |column, index| {
            self.positions.push(KeysoundPosition { row, column, index });
        })
    }

    fn finish_measure(&mut self, source_rows: usize, kept_rows: usize) {
        let mut kept = self.measure_start;
        if kept < self.positions.len() {
            let stride = source_rows / kept_rows;
            for index in self.measure_start..self.positions.len() {
                let mut position = self.positions[index];
                if position.row.is_multiple_of(stride) {
                    position.row = self.first_row + position.row / stride;
                    self.positions[kept] = position;
                    kept += 1;
                }
            }
        }
        self.positions.truncate(kept);
        self.measure_start = kept;
        self.first_row += kept_rows;
    }
}

/// Reusable intermediate note-event storage.
#[doc(hidden)]
#[derive(Default)]
pub struct ChartNotesScratch {
    notes: Vec<RawChartNote>,
    keysounds: KeysoundPositions,
    has_invalid: bool,
    hold_heads: [Option<usize>; 10],
    lanes: usize,
    row_index: usize,
}

impl ChartNotesScratch {
    fn begin(&mut self, lanes: usize, capacity: usize) {
        self.notes.clear();
        if self.notes.capacity() < capacity {
            // Buffer is empty, so allocating fresh avoids copying dead capacity
            // while preserving amortized doubling across files.
            let next_cap = capacity.max(self.notes.capacity().saturating_mul(2));
            self.notes = Vec::with_capacity(next_cap);
        }
        self.keysounds.positions.clear();
        self.keysounds.measure_start = 0;
        self.keysounds.first_row = 0;
        self.has_invalid = false;
        self.hold_heads.fill(None);
        self.lanes = lanes;
        self.row_index = 0;
    }

    fn invalidate_hold(&mut self, column: usize) {
        if let Some(note_index) = self.hold_heads[column].take() {
            self.notes[note_index].tail_row_index = INVALID_NOTE_ROW;
            self.has_invalid = true;
        }
    }

    fn push_cell(&mut self, column: usize, cell: ChartNoteCell) {
        if cell == ChartNoteCell::Tail {
            if let Some(head_index) = self.hold_heads[column].take()
                && let Some(note) = self.notes.get_mut(head_index)
            {
                note.tail_row_index = self.row_index as u32;
            }
            return;
        }

        self.invalidate_hold(column);
        let note_type = match cell {
            ChartNoteCell::Tap => ChartNoteType::Tap,
            ChartNoteCell::Hold => ChartNoteType::Hold,
            ChartNoteCell::Roll => ChartNoteType::Roll,
            ChartNoteCell::Mine => ChartNoteType::Mine,
            ChartNoteCell::Lift => ChartNoteType::Lift,
            ChartNoteCell::Fake => ChartNoteType::Fake,
            ChartNoteCell::Tail => unreachable!(),
        };
        let note_index = self.notes.len();
        self.notes.push(RawChartNote {
            row_index: self.row_index as u32,
            tail_row_index: NO_TAIL_ROW,
            column: column as u8,
            note_type,
            player: 0,
        });
        if matches!(cell, ChartNoteCell::Hold | ChartNoteCell::Roll) {
            self.hold_heads[column] = Some(note_index);
        }
    }

    fn finish_row(&mut self) {
        self.row_index += 1;
    }

    #[inline(always)]
    fn push_tap_block(&mut self, mut masks: u64, row_count: usize) {
        debug_assert!(self.hold_heads[..4].iter().all(Option::is_none));
        let base_row = self.row_index as u32;
        self.row_index += row_count;
        if masks == 0 {
            return;
        }
        let count = masks.count_ones() as usize;
        self.notes.reserve(count);
        let start = self.notes.len();
        // SAFETY: `self.notes` just reserved room for `count = masks.count_ones()` elements.
        unsafe {
            let mut dst = self.notes.as_mut_ptr().add(start);
            while masks != 0 {
                let bit = masks.trailing_zeros();
                masks &= masks - 1;
                dst.write(RawChartNote {
                    row_index: base_row + (bit >> 2),
                    tail_row_index: NO_TAIL_ROW,
                    column: (bit & 3) as u8,
                    note_type: ChartNoteType::Tap,
                    player: 0,
                });
                dst = dst.add(1);
            }
            self.notes.set_len(start + count);
        }
    }

    fn finish(&mut self) {
        for column in 0..self.lanes {
            self.invalidate_hold(column);
        }
        if self.has_invalid {
            self.notes
                .retain(|note| note.tail_row_index != INVALID_NOTE_ROW);
        }
    }

    /// Drains resolved events while retaining their allocation.
    pub fn drain(&mut self) -> impl ExactSizeIterator<Item = ParsedChartNote> + '_ {
        let keysounds = self.keysounds.positions.as_slice();
        let mut ks_idx = 0usize;
        self.notes.drain(..).map(move |raw| {
            let mut note = ParsedChartNote::from(raw);
            if ks_idx < keysounds.len() {
                let at = (note.row_index, note.column);
                // An annotation can be on an empty cell or a discarded hold head.
                while ks_idx < keysounds.len() {
                    let key = keysounds[ks_idx];
                    if (key.row, key.column) < at {
                        ks_idx += 1;
                    } else {
                        if (key.row, key.column) == at {
                            note.keysound_index = Some(key.index);
                            ks_idx += 1;
                        }
                        break;
                    }
                }
            }
            note
        })
    }

    /// Drains resolved events into a mapped `Vec` while retaining the scratch allocation.
    pub fn drain_mapped<T>(&mut self, mut map_note: impl FnMut(ParsedChartNote) -> T) -> Vec<T> {
        let mut out = Vec::with_capacity(self.notes.len());
        if self.keysounds.positions.is_empty() {
            out.extend(
                self.notes
                    .iter()
                    .map(|&raw| map_note(ParsedChartNote::from(raw))),
            );
            self.notes.clear();
        } else {
            out.extend(self.drain().map(map_note));
        }
        out
    }

    /// Capacity of the retained event buffer.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.notes.capacity()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChartNoteCell {
    Tap,
    Hold,
    Roll,
    Tail,
    Mine,
    Lift,
    Fake,
}

pub const RADAR_CATEGORY_COUNT: usize = 14;

#[derive(Clone, Copy)]
struct RowCount {
    density: bool,
    object: bool,
}

// ============================================================================
// Lane Dispatch Macro
// ============================================================================

macro_rules! dispatch_lanes {
    ($lanes:expr, $func:ident($($arg:expr),*)) => {
        match $lanes {
            5 => $func::<5>($($arg),*),
            8 => $func::<8>($($arg),*),
            10 => $func::<10>($($arg),*),
            _ => $func::<4>($($arg),*),
        }
    };
}

// ============================================================================
// Core Utilities
// ============================================================================

#[inline(always)]
fn trim_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

#[inline(always)]
fn skip_ws(mut line: &[u8]) -> &[u8] {
    while let [b, rest @ ..] = line {
        if !b.is_ascii_whitespace() {
            break;
        }
        line = rest;
    }
    line
}

#[inline(always)]
const fn is_hold_blocker(ch: u8) -> bool {
    matches!(ch, b'1' | b'M' | b'L' | b'F')
}

#[inline(always)]
const fn is_note(ch: u8) -> bool {
    ch == b'1' || ch == b'2' || ch == b'4'
}

#[inline(always)]
fn is_all_zero<const L: usize>(line: &[u8; L]) -> bool {
    *line == [b'0'; L]
}

#[inline(always)]
const fn bump_dir(stats: &mut ArrowStats, col: usize) {
    match col & 3 {
        0 => stats.left += 1,
        1 => stats.down += 1,
        2 => stats.up += 1,
        _ => stats.right += 1,
    }
}

// Whether all cells lie between `0` and `7`, as those of most rows do. Only looks at
// rows that fit an integer.
#[inline(always)]
fn are_digits<const L: usize>(row: &[u8; L]) -> bool {
    match (L, row.first_chunk::<4>(), row.first_chunk::<8>()) {
        (4, Some(row), _) => u32::from_le_bytes(*row) & 0xf8f8_f8f8 == 0x3030_3030,
        (8, _, Some(row)) => {
            u64::from_le_bytes(*row) & 0xf8f8_f8f8_f8f8_f8f8 == 0x3030_3030_3030_3030
        }
        _ => false,
    }
}

#[inline(always)]
fn next_comma(data: &[u8], offset: &mut usize) -> bool {
    match data.get(*offset..) {
        Some([b',', b'\n', ..]) => {
            *offset += 2;
            true
        }
        Some([b',', b'\r', b'\n', ..]) => {
            *offset += 3;
            true
        }
        _ => false,
    }
}

// Most rows hold just their cells and a line end. Without whitespace, delimiters,
// comments, or keysound indices, those cells are the row. Leave the rest to
// `next_line`.
#[allow(clippy::needless_bitwise_bool)] // One branch per row, not one per cell.
#[inline(always)]
fn next_cells<'a, const L: usize>(data: &'a [u8], offset: &mut usize) -> Option<&'a [u8; L]> {
    let (row, rest) = data.get(*offset..)?.split_first_chunk::<L>()?;
    let line_end = match rest {
        [b'\n', ..] => 1,
        [b'\r', b'\n', ..] => 2,
        _ => return None,
    };
    let is_cell = |ch: u8| (ch >= b'0') & (ch != b';') & (ch != b'[');
    if !are_digits(row) && !row.iter().fold(true, |plain, &ch| plain & is_cell(ch)) {
        return None;
    }
    *offset += L + line_end;
    Some(row)
}

#[inline(always)]
fn byte_match_mask(word: u64, byte: u8) -> u64 {
    const LOW: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    const HI: u64 = 0x8080_8080_8080_8080;
    let x = word ^ (u64::from(byte) * 0x0101_0101_0101_0101);
    // Lower-seven-bit addition cannot carry between bytes, so every set high bit is exact.
    !((x & LOW).wrapping_add(LOW) | x | LOW) & HI
}

#[inline]
#[allow(clippy::naive_bytecount)] // The remainder completes the vectorized loop above.
pub(crate) fn count_byte(slice: &[u8], needle: u8) -> usize {
    let (chunks, rem) = slice.as_chunks::<8>();
    let chunks = chunks
        .iter()
        .map(|chunk| byte_match_mask(u64::from_le_bytes(*chunk), needle).count_ones() as usize)
        .sum::<usize>();
    chunks + rem.iter().filter(|&&byte| byte == needle).count()
}

#[inline(always)]
fn next_line<'a>(data: &'a [u8], offset: &mut usize) -> Option<&'a [u8]> {
    let start = *offset;
    let rest = data.get(start..)?;
    // Measures are separated by commas, including immediately after a row.
    // Keep delimiters as separate tokens for every raw/minimized row consumer;
    // ignore delimiters in trailing comments. One scan stops at the first
    // newline, delimiter, or comment; a lone slash resumes it.
    let mut pos = 0;
    while let Some(rel) = find_any(&rest[pos..], *b"\n,;/") {
        let stop = pos + rel;
        match rest[stop] {
            b'\n' => {
                *offset = start + stop + 1;
                return Some(&rest[..stop]);
            }
            b',' | b';' => {
                let end = stop + usize::from(stop == 0);
                *offset = start + end;
                return Some(&rest[..end]);
            }
            _ if rest.get(stop + 1) == Some(&b'/') => {
                let end = find_any(&rest[stop..], *b"\n").map_or(rest.len(), |rel| stop + rel);
                *offset = start + end + 1;
                return Some(&rest[..stop]);
            }
            _ => pos = stop + 1,
        }
    }
    *offset = data.len() + 1;
    Some(rest)
}

// ============================================================================
// Unified Hold Tracking
// ============================================================================

const HOLD_STACK_CAP: usize = 8;

fn track_holds_core<const L: usize>(
    rows: impl Iterator<Item = impl AsRef<[u8]>>,
    mut on_end: impl FnMut(usize, usize, usize),
) {
    let mut stacks: [[usize; HOLD_STACK_CAP]; L] = [[0; HOLD_STACK_CAP]; L];
    let mut depths: [usize; L] = [0; L];

    for (i, row) in rows.enumerate() {
        let r = row.as_ref();
        for c in 0..L.min(r.len()) {
            match r[c] {
                ch if is_hold_blocker(ch) => depths[c] = 0,
                b'2' | b'4' => {
                    let d = depths[c];
                    if d < HOLD_STACK_CAP {
                        stacks[c][d] = i;
                        depths[c] = d + 1;
                    }
                }
                b'3' if depths[c] > 0 => {
                    depths[c] -= 1;
                    let start = stacks[c][depths[c]];
                    on_end(start, c, i);
                }
                _ => {}
            }
        }
    }
}

// ============================================================================
// Row Parsing
// ============================================================================

#[inline]
fn parse_note_row<const L: usize>(line: &[u8]) -> [u8; L] {
    parse_note_row_with(line, |_, _| {})
}

#[inline]
fn parse_note_row_with<const L: usize>(
    line: &[u8],
    mut on_keysound: impl FnMut(usize, u32),
) -> [u8; L] {
    let line = line.trim_ascii_end();
    if let Some(row) = line.first_chunk::<L>()
        && !row.contains(&b'[')
        && line.get(L) != Some(&b'[')
    {
        return *row;
    }
    // A short row still occupies a slot in the measure. Its missing lanes are empty.
    let mut row = [b'0'; L];
    for (column, (cell, index)) in crate::parse::note_cells(line).take(L).enumerate() {
        row[column] = cell;
        if let Some(index) = index {
            on_keysound(column, index);
        }
    }
    row
}

pub(crate) fn parse_minimized_rows<const L: usize>(data: &[u8]) -> Vec<[u8; L]> {
    let mut rows = Vec::with_capacity(data.len() / (L + 1));
    rows.extend(min_rows::<L>(data).copied());
    rows
}

fn min_rows<const L: usize>(data: &[u8]) -> MinRows<'_, L> {
    MinRows { data, pos: 0 }
}

// Lines of `data`, split as `slice::split` yields them, that still hold an
// `L`-byte row after a trailing CR is dropped and are not delimiters.
struct MinRows<'a, const L: usize> {
    data: &'a [u8],
    pos: usize,
}

impl<'a, const L: usize> Iterator for MinRows<'a, L> {
    type Item = &'a [u8; L];

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        while let Some(rest) = self.data.get(self.pos..) {
            // Minimized rows are usually exactly `L` bytes and a newline.
            let len = if rest.get(L) == Some(&b'\n') && !rest[..L].contains(&b'\n') {
                L
            } else {
                rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len())
            };
            self.pos += len + 1;
            let line = trim_cr(&rest[..len]);
            if let Some(row) = line.first_chunk::<L>()
                && !matches!(line[0], b',' | b';')
            {
                return Some(row);
            }
        }
        None
    }
}

#[inline(always)]
fn row_has_hold_head<const L: usize>(line: &[u8; L]) -> bool {
    line.iter().any(|&b| b == b'2' || b == b'4')
}

// ============================================================================
// Stats Counting
// ============================================================================

/// Tap masks that are totalled together.
const TAP_GROUP: usize = 16;

/// Counts minimized rows, tracking the holds they start and end.
struct RowCounter<const L: usize> {
    stats: ArrowStats,
    // Plain tap rows outside holds by note mask. The mask alone determines what
    // they add to the statistics, so they are added once at the end.
    tap_rows: [u32; 256],
    holds_started: u32,
    ends_seen: u32,
    // Open heads by column, and those no object has interrupted. The latter are
    // never more.
    phantom_depths: [u32; L],
    object_depths: [u32; L],
    has_phantom: bool,
    // Whether an arrow is held or a head is open.
    in_hold: bool,
    // Whether a row would count differently if judged. See `is_judged`.
    has_unjudged: bool,
}

impl<const L: usize> RowCounter<L> {
    fn new() -> Self {
        Self {
            stats: ArrowStats::default(),
            tap_rows: [0; 256],
            holds_started: 0,
            ends_seen: 0,
            phantom_depths: [0; L],
            object_depths: [0; L],
            has_phantom: false,
            in_hold: false,
            has_unjudged: false,
        }
    }

    /// Counts a row, and with `NOTES` also emits its note events.
    #[inline(always)]
    fn count<const NOTES: bool>(
        &mut self,
        line: &[u8; L],
        chart_notes: &mut ChartNotesScratch,
    ) -> RowCount {
        let Some(mask) = tap_line_mask(line) else {
            return if NOTES {
                let count =
                    self.count_cells(line, |column, cell| chart_notes.push_cell(column, cell));
                chart_notes.finish_row();
                count
            } else {
                self.count_cells(line, |_, _| {})
            };
        };
        if self.in_hold {
            self.count_held_taps(mask);
        } else {
            self.tap_rows[usize::from(mask)] += 1;
        }
        if NOTES {
            let mut note_mask = mask;
            while note_mask != 0 {
                let column = note_mask.trailing_zeros() as usize;
                chart_notes.push_cell(column, ChartNoteCell::Tap);
                note_mask &= note_mask - 1;
            }
            chart_notes.finish_row();
        }
        RowCount {
            density: mask != 0,
            object: mask != 0,
        }
    }

    /// Counts up to `MASK_ROWS` rows at once if they are plain taps outside holds.
    /// Returns how many have notes and the last of those.
    #[inline(always)]
    fn count_taps<const NOTES: bool>(
        &mut self,
        rows: &[[u8; L]],
        chart_notes: &mut ChartNotesScratch,
    ) -> Option<(usize, Option<usize>)> {
        if L != 4 || self.in_hold {
            return None;
        }
        let (rows, []) = rows.as_flattened().as_chunks::<4>() else {
            return None;
        };
        let masks = tap_masks(rows)?;
        if masks == 0 {
            if NOTES {
                chart_notes.row_index += rows.len();
            }
            return Some((0, None));
        }
        let totals = row_totals(masks);
        let [left, down, up, right] = totals.by_lane;
        let stats = &mut self.stats;
        stats.total_arrows += left + down + up + right;
        stats.left += left;
        stats.down += down;
        stats.up += up;
        stats.right += right;
        stats.total_steps += totals.steps;
        stats.jumps += totals.jumps;
        stats.hands += totals.hands;
        if NOTES {
            chart_notes.push_tap_block(masks, rows.len());
        }
        Some((totals.steps as usize, totals.last_step))
    }

    fn count_held_taps(&mut self, mask: u8) {
        if mask == 0 {
            return;
        }
        let mut active_mask = mask;
        while active_mask != 0 {
            let c = active_mask.trailing_zeros() as usize;
            self.object_depths[c] = 0;
            self.has_phantom |= self.phantom_depths[c] != 0;
            active_mask &= active_mask - 1;
        }
        let holding = self.stats.holding;
        add_tap_counts(&mut self.stats, mask, 1, holding);
    }

    // The fallback for all other rows is a byte-classification state machine.
    #[allow(clippy::too_many_lines)]
    #[inline(always)]
    fn count_cells(
        &mut self,
        line: &[u8; L],
        mut visit: impl FnMut(usize, ChartNoteCell),
    ) -> RowCount {
        let Self {
            stats,
            phantom_depths,
            object_depths,
            has_phantom,
            ..
        } = self;
        let (mut notes, mut new_holds, mut ends) = (0u32, 0i32, 0i32);
        let (mut object, mut hazard) = (false, false);

        for (i, &ch) in line.iter().enumerate() {
            match ch {
                b'1' => {
                    visit(i, ChartNoteCell::Tap);
                    object = true;
                    object_depths[i] = 0;
                    *has_phantom |= phantom_depths[i] != 0;
                    notes += 1;
                    stats.total_arrows += 1;
                    bump_dir(stats, i);
                }
                b'2' => {
                    visit(i, ChartNoteCell::Hold);
                    object_depths[i] = object_depths[i].saturating_add(1);
                    phantom_depths[i] = phantom_depths[i].saturating_add(1);
                    self.has_unjudged |= phantom_depths[i] as usize > HOLD_STACK_CAP;
                    notes += 1;
                    new_holds += 1;
                    stats.total_arrows += 1;
                    stats.holds += 1;
                    bump_dir(stats, i);
                }
                b'4' => {
                    visit(i, ChartNoteCell::Roll);
                    object_depths[i] = object_depths[i].saturating_add(1);
                    phantom_depths[i] = phantom_depths[i].saturating_add(1);
                    self.has_unjudged |= phantom_depths[i] as usize > HOLD_STACK_CAP;
                    notes += 1;
                    new_holds += 1;
                    stats.total_arrows += 1;
                    stats.rolls += 1;
                    bump_dir(stats, i);
                }
                b'3' => {
                    visit(i, ChartNoteCell::Tail);
                    if object_depths[i] > 0 {
                        object_depths[i] -= 1;
                        object = true;
                    }
                    phantom_depths[i] = phantom_depths[i].saturating_sub(1);
                    ends += 1;
                }
                b'M' => {
                    hazard = true;
                    visit(i, ChartNoteCell::Mine);
                    object = true;
                    object_depths[i] = 0;
                    *has_phantom |= phantom_depths[i] != 0;
                    stats.mines += 1;
                }
                b'L' => {
                    visit(i, ChartNoteCell::Lift);
                    object = true;
                    object_depths[i] = 0;
                    *has_phantom |= phantom_depths[i] != 0;
                    stats.lifts += 1;
                }
                b'F' => {
                    hazard = true;
                    visit(i, ChartNoteCell::Fake);
                    object = true;
                    object_depths[i] = 0;
                    *has_phantom |= phantom_depths[i] != 0;
                    stats.fakes += 1;
                }
                b'K' => {
                    object = true;
                    object_depths[i] = 0;
                }
                b'm' => {
                    hazard = true;
                    visit(i, ChartNoteCell::Mine);
                    stats.mines += 1;
                }
                b'l' => {
                    visit(i, ChartNoteCell::Lift);
                    stats.lifts += 1;
                }
                b'f' => {
                    hazard = true;
                    visit(i, ChartNoteCell::Fake);
                    stats.fakes += 1;
                }
                _ => {}
            }
        }

        self.holds_started += new_holds as u32;
        self.ends_seen += ends as u32;
        let active = stats.holding;
        stats.holding = (active + new_holds - ends).max(0);
        self.in_hold = stats.holding != 0 || phantom_depths.iter().any(|&depth| depth != 0);
        self.has_unjudged |= notes == 0 && hazard && active >= 3;

        if notes != 0 {
            stats.total_steps += 1;
            stats.jumps += u32::from(notes >= 2);
            stats.hands += u32::from(notes as i32 + active >= 3);
        }
        RowCount {
            density: notes != 0,
            object,
        }
    }

    /// Adds the tallied taps once every row is counted.
    fn finish(&mut self) {
        for (group, tallies) in self.tap_rows.as_chunks::<TAP_GROUP>().0.iter().enumerate() {
            // Few masks occur, and with four lanes only those of the first group.
            if tallies.iter().fold(0, |any, rows| any | rows) == 0 {
                continue;
            }
            for (member, &rows) in tallies.iter().enumerate() {
                let mask = (group * TAP_GROUP + member) as u8;
                if mask != 0 && rows != 0 {
                    add_tap_counts(&mut self.stats, mask, rows, 0);
                }
            }
        }
        self.has_phantom |= self.phantom_depths.iter().any(|&depth| depth != 0);
    }

    /// Whether every head has a tail, with no object in between.
    const fn has_paired_holds(&self) -> bool {
        self.holds_started == self.ends_seen && !self.has_phantom
    }

    /// Whether `judgable_stats` would count the same. It differs in counting lifts
    /// as notes and mines or fakes as part of a hand, and in what it makes of
    /// unpaired or deeply nested holds.
    const fn is_judged(&self) -> bool {
        self.has_paired_holds() && !self.has_unjudged && self.stats.lifts == 0
    }

    /// The statistics, recounted from `rows` if they include phantom holds.
    fn into_stats(self, rows: impl FnOnce() -> ArrowStats) -> ArrowStats {
        if self.holds_started == 0 || self.has_paired_holds() {
            return self.stats;
        }
        ArrowStats {
            total_steps: self.stats.total_steps,
            ..rows()
        }
    }
}

#[inline(always)]
fn tap_line_mask<const L: usize>(line: &[u8; L]) -> Option<u8> {
    match L {
        4 => tap_mask4(*line.first_chunk()?),
        8 => tap_mask8(*line.first_chunk()?),
        _ => None,
    }
}

const TAP_MASK_COUNTS: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut mask = 0usize;
    while mask < table.len() {
        let bits = mask as u8;
        table[mask] = bits.count_ones() as u16
            | ((bits & 0b0001_0001).count_ones() as u16) << 4
            | ((bits & 0b0010_0010).count_ones() as u16) << 6
            | ((bits & 0b0100_0100).count_ones() as u16) << 8
            | ((bits & 0b1000_1000).count_ones() as u16) << 10;
        mask += 1;
    }
    table
};

// Counts `rows` equal rows of taps, at least one each, against `active` held
// arrows.
#[inline(always)]
fn add_tap_counts(stats: &mut ArrowStats, mask: u8, rows: u32, active: i32) {
    let counts = u32::from(TAP_MASK_COUNTS[mask as usize]);
    let notes = counts & 0x0f;
    stats.total_arrows += rows * notes;
    stats.left += rows * ((counts >> 4) & 0x03);
    stats.down += rows * ((counts >> 6) & 0x03);
    stats.up += rows * ((counts >> 8) & 0x03);
    stats.right += rows * ((counts >> 10) & 0x03);
    stats.total_steps += rows;
    if notes >= 2 {
        stats.jumps += rows;
    }
    if notes as i32 + active >= 3 {
        stats.hands += rows;
    }
}

fn recalc_phantom_stats<const L: usize>(rows: &[[u8; L]]) -> ArrowStats {
    // All supported layouts fit in u16. Correction needs head validity only,
    // not a machine-word tail index for every lane of every row.
    let mut phantoms = vec![u16::MAX; rows.len()];
    track_holds_core::<L>(rows.iter(), |start, column, _| {
        phantoms[start] &= !(1 << column);
    });
    let mut stats = ArrowStats::default();
    for (line, phantom_mask) in rows.iter().zip(phantoms) {
        count_line_masked(line, &mut stats, phantom_mask);
    }
    stats
}

#[inline(always)]
fn count_line_masked<const L: usize>(line: &[u8; L], stats: &mut ArrowStats, phantom_mask: u16) {
    let (mut note_mask, mut hold_mask, mut end_mask) = (0u16, 0u16, 0u16);

    for (i, &ch) in line.iter().enumerate() {
        let bit = 1u16 << i;
        let is_phantom = (phantom_mask & bit) != 0;
        match ch {
            b'1' => {
                note_mask |= bit;
                stats.total_arrows += 1;
                bump_dir(stats, i);
            }
            b'2' | b'4' if !is_phantom => {
                note_mask |= bit;
                hold_mask |= bit;
                stats.total_arrows += 1;
                bump_dir(stats, i);
                if ch == b'2' {
                    stats.holds += 1;
                } else {
                    stats.rolls += 1;
                }
            }
            b'3' => end_mask |= bit,
            b'M' | b'm' => stats.mines += 1,
            b'L' | b'l' => stats.lifts += 1,
            b'F' | b'f' => stats.fakes += 1,
            _ => {}
        }
    }

    let notes = note_mask.count_ones();
    let active = stats.holding;

    if notes == 0 {
        stats.holding = (stats.holding - end_mask.count_ones() as i32).max(0);
        return;
    }

    stats.total_steps += 1;
    if notes >= 2 {
        stats.jumps += 1;
    }
    if notes as i32 + active >= 3 {
        stats.hands += 1;
    }
    stats.holding =
        (stats.holding + hold_mask.count_ones() as i32 - end_mask.count_ones() as i32).max(0);
}

// ============================================================================
// Measure Minimization
// ============================================================================

#[inline(always)]
pub fn minimize_measure<const L: usize>(m: &mut Vec<[u8; L]>) {
    let len = reduce_rows(m);
    m.truncate(len);
}

#[inline(always)]
const fn reduce_shift_from_nz(rows: usize, nz_or: usize) -> usize {
    if rows < 2 {
        0
    } else {
        (nz_or | rows).trailing_zeros() as usize
    }
}

#[inline(always)]
fn reduce_rows_with_shift<const L: usize>(m: &mut [[u8; L]], shift: usize) -> usize {
    if shift == 0 {
        return m.len();
    }

    let step = 1usize << shift;
    let len = m.len() >> shift;
    debug_assert!(len == 0 || (len - 1) * step < m.len());
    // SAFETY: `len = m.len() >> shift` and `step = 1 << shift`, so for `1 <= i < len`,
    // `i < i * step < len * step <= m.len()`.
    unsafe {
        let ptr = m.as_mut_ptr();
        for i in 1..len {
            *ptr.add(i) = *ptr.add(i * step);
        }
    }
    len
}

fn reduce_rows<const L: usize>(m: &mut [[u8; L]]) -> usize {
    reduce_rows_with_shift(m, measure_reduce_shift(m))
}

#[inline(always)]
fn measure_reduce_shift<const L: usize>(m: &[[u8; L]]) -> usize {
    if m.len() < 2 {
        return 0;
    }

    let mut shift = 0usize;
    let mut step = 2usize;
    for _ in 0..m.len().trailing_zeros() {
        let mut i = step / 2;
        while i < m.len() {
            if !is_all_zero(&m[i]) {
                return shift;
            }
            i += step;
        }
        shift += 1;
        step <<= 1;
    }
    shift
}

const ROW_STEP: [f32; 193] = {
    let mut table = [0.0f32; 193];
    let mut r = 1usize;
    while r <= 192 {
        table[r] = 4.0 / r as f32;
        r += 1;
    }
    table
};

#[inline(always)]
fn append_row_beats(beats: &mut Vec<f32>, midx: usize, rows: usize) {
    if rows == 0 {
        return;
    }
    let step = if rows < ROW_STEP.len() {
        ROW_STEP[rows]
    } else {
        4.0 / rows as f32
    };
    crate::math::push_row_beats(beats, midx as f32 * 4.0, step, rows);
}

/// Writes four 4-lane rows followed by newlines (20 bytes) using three word stores.
///
/// # Safety
/// `dst` must be valid for writing at least 20 bytes.
#[inline(always)]
pub(crate) unsafe fn write_four_rows_4_nl(dst: *mut u8, rows: &[[u8; 4]; 4]) {
    let r0 = u32::from_le_bytes(rows[0]);
    let r1 = u32::from_le_bytes(rows[1]);
    let r2 = u32::from_le_bytes(rows[2]);
    let r3 = u32::from_le_bytes(rows[3]);
    let w0 = u64::from(r0) | (0x0au64 << 32) | (u64::from(r1) << 40);
    let w1 = (u64::from(r1) >> 24)
        | (0x0au64 << 8)
        | (u64::from(r2) << 16)
        | (0x0au64 << 48)
        | (u64::from(r3) << 56);
    let w2 = (r3 >> 8) | (0x0au32 << 24);
    // SAFETY: caller guarantees 20 writable bytes at `dst`.
    unsafe {
        dst.cast::<[u8; 8]>().write_unaligned(w0.to_le_bytes());
        dst.add(8).cast::<[u8; 8]>().write_unaligned(w1.to_le_bytes());
        dst.add(16).cast::<[u8; 4]>().write_unaligned(w2.to_le_bytes());
    }
}

/// Reads consecutive 4-lane digit rows in 4-row batches (LF or CRLF) directly into `out`,
/// updating `nz_or` with measure-local indices of non-zero rows.
#[allow(clippy::too_many_lines)]
#[inline(always)]
fn read_plain_rows_4(
    data: &[u8],
    offset: &mut usize,
    out: &mut Vec<[u8; 4]>,
    measure_start: usize,
    nz_or: &mut usize,
) {
    const CRLF: u16 = u16::from_le_bytes(*b"\r\n");
    let mut off = *offset;
    let total = data.len();
    let mut len = out.len();
    let cap = out.capacity();
    let mut row_idx = len - measure_start;
    let mut nz = *nz_or;
    let src = data.as_ptr();
    let dst = out.as_mut_ptr();

    // Fast LF 4-row batch loop (20 bytes -> 4 rows).
    while off + 20 <= total && len + 4 <= cap {
        // SAFETY: `off + 20 <= total` and `len + 4 <= cap`.
        unsafe {
            let p = src.add(off);
            let nl = (*p.add(4) ^ b'\n')
                | (*p.add(9) ^ b'\n')
                | (*p.add(14) ^ b'\n')
                | (*p.add(19) ^ b'\n');
            if nl != 0 {
                break;
            }
            let r0 = u32::from_le_bytes(p.cast::<[u8; 4]>().read_unaligned());
            let r1 = u32::from_le_bytes(p.add(5).cast::<[u8; 4]>().read_unaligned());
            let r2 = u32::from_le_bytes(p.add(10).cast::<[u8; 4]>().read_unaligned());
            let r3 = u32::from_le_bytes(p.add(15).cast::<[u8; 4]>().read_unaligned());
            let x0 = r0 ^ 0x3030_3030;
            let x1 = r1 ^ 0x3030_3030;
            let x2 = r2 ^ 0x3030_3030;
            let x3 = r3 ^ 0x3030_3030;
            let any = x0 | x1 | x2 | x3;
            if any & 0xf8f8_f8f8 != 0 {
                break;
            }
            dst.add(len).write(r0.to_le_bytes());
            dst.add(len + 1).write(r1.to_le_bytes());
            dst.add(len + 2).write(r2.to_le_bytes());
            dst.add(len + 3).write(r3.to_le_bytes());
            if any != 0 {
                if x0 != 0 {
                    nz |= row_idx;
                }
                if x1 != 0 {
                    nz |= row_idx + 1;
                }
                if x2 != 0 {
                    nz |= row_idx + 2;
                }
                if x3 != 0 {
                    nz |= row_idx + 3;
                }
            }
        }
        off += 20;
        len += 4;
        row_idx += 4;
    }

    // Fast CRLF 4-row batch loop (24 bytes -> 4 rows).
    while off + 24 <= total && len + 4 <= cap {
        // SAFETY: `off + 24 <= total` and `len + 4 <= cap`.
        unsafe {
            let p = src.add(off);
            let nl = (u16::from_le_bytes(p.add(4).cast::<[u8; 2]>().read_unaligned()) ^ CRLF)
                | (u16::from_le_bytes(p.add(10).cast::<[u8; 2]>().read_unaligned()) ^ CRLF)
                | (u16::from_le_bytes(p.add(16).cast::<[u8; 2]>().read_unaligned()) ^ CRLF)
                | (u16::from_le_bytes(p.add(22).cast::<[u8; 2]>().read_unaligned()) ^ CRLF);
            if nl != 0 {
                break;
            }
            let r0 = u32::from_le_bytes(p.cast::<[u8; 4]>().read_unaligned());
            let r1 = u32::from_le_bytes(p.add(6).cast::<[u8; 4]>().read_unaligned());
            let r2 = u32::from_le_bytes(p.add(12).cast::<[u8; 4]>().read_unaligned());
            let r3 = u32::from_le_bytes(p.add(18).cast::<[u8; 4]>().read_unaligned());
            let x0 = r0 ^ 0x3030_3030;
            let x1 = r1 ^ 0x3030_3030;
            let x2 = r2 ^ 0x3030_3030;
            let x3 = r3 ^ 0x3030_3030;
            let any = x0 | x1 | x2 | x3;
            if any & 0xf8f8_f8f8 != 0 {
                break;
            }
            dst.add(len).write(r0.to_le_bytes());
            dst.add(len + 1).write(r1.to_le_bytes());
            dst.add(len + 2).write(r2.to_le_bytes());
            dst.add(len + 3).write(r3.to_le_bytes());
            if any != 0 {
                if x0 != 0 {
                    nz |= row_idx;
                }
                if x1 != 0 {
                    nz |= row_idx + 1;
                }
                if x2 != 0 {
                    nz |= row_idx + 2;
                }
                if x3 != 0 {
                    nz |= row_idx + 3;
                }
            }
        }
        off += 24;
        len += 4;
        row_idx += 4;
    }

    // SAFETY: `len` rows were initialized in `out` within its capacity.
    unsafe { out.set_len(len) };
    *offset = off;
    *nz_or = nz;
}

/// Reads consecutive 4-lane digit rows in 4-row batches (LF or CRLF) directly into
/// `output` as `XXXX\n` text, updating `rows` and `nz_or`.
#[allow(clippy::too_many_lines)]
#[inline(always)]
fn read_plain_text_rows_4(
    data: &[u8],
    offset: &mut usize,
    output: &mut Vec<u8>,
    rows: &mut usize,
    nz_or: &mut usize,
) {
    const CRLF: u16 = u16::from_le_bytes(*b"\r\n");
    let mut off = *offset;
    let total = data.len();
    let mut len = output.len();
    let cap = output.capacity();
    let mut row_idx = *rows;
    let mut nz = *nz_or;
    let src = data.as_ptr();
    let dst = output.as_mut_ptr();

    // Fast LF 4-row batch loop: 20 input bytes equal the exact 20 output bytes.
    while off + 20 <= total && len + 20 <= cap {
        // SAFETY: `off + 20 <= total` and `len + 20 <= cap`.
        unsafe {
            let p = src.add(off);
            let nl = (*p.add(4) ^ b'\n')
                | (*p.add(9) ^ b'\n')
                | (*p.add(14) ^ b'\n')
                | (*p.add(19) ^ b'\n');
            if nl != 0 {
                break;
            }
            let r0 = u32::from_le_bytes(p.cast::<[u8; 4]>().read_unaligned());
            let r1 = u32::from_le_bytes(p.add(5).cast::<[u8; 4]>().read_unaligned());
            let r2 = u32::from_le_bytes(p.add(10).cast::<[u8; 4]>().read_unaligned());
            let r3 = u32::from_le_bytes(p.add(15).cast::<[u8; 4]>().read_unaligned());
            let x0 = r0 ^ 0x3030_3030;
            let x1 = r1 ^ 0x3030_3030;
            let x2 = r2 ^ 0x3030_3030;
            let x3 = r3 ^ 0x3030_3030;
            let any = x0 | x1 | x2 | x3;
            if any & 0xf8f8_f8f8 != 0 {
                break;
            }
            std::ptr::copy_nonoverlapping(p, dst.add(len), 20);
            if any != 0 {
                if x0 != 0 {
                    nz |= row_idx;
                }
                if x1 != 0 {
                    nz |= row_idx + 1;
                }
                if x2 != 0 {
                    nz |= row_idx + 2;
                }
                if x3 != 0 {
                    nz |= row_idx + 3;
                }
            }
        }
        off += 20;
        len += 20;
        row_idx += 4;
    }

    // Fast CRLF 4-row batch loop: 24 input bytes -> 20 LF output bytes in 3 stores.
    while off + 24 <= total && len + 20 <= cap {
        // SAFETY: `off + 24 <= total` and `len + 20 <= cap`.
        unsafe {
            let p = src.add(off);
            let nl = (u16::from_le_bytes(p.add(4).cast::<[u8; 2]>().read_unaligned()) ^ CRLF)
                | (u16::from_le_bytes(p.add(10).cast::<[u8; 2]>().read_unaligned()) ^ CRLF)
                | (u16::from_le_bytes(p.add(16).cast::<[u8; 2]>().read_unaligned()) ^ CRLF)
                | (u16::from_le_bytes(p.add(22).cast::<[u8; 2]>().read_unaligned()) ^ CRLF);
            if nl != 0 {
                break;
            }
            let r0 = u32::from_le_bytes(p.cast::<[u8; 4]>().read_unaligned());
            let r1 = u32::from_le_bytes(p.add(6).cast::<[u8; 4]>().read_unaligned());
            let r2 = u32::from_le_bytes(p.add(12).cast::<[u8; 4]>().read_unaligned());
            let r3 = u32::from_le_bytes(p.add(18).cast::<[u8; 4]>().read_unaligned());
            let x0 = r0 ^ 0x3030_3030;
            let x1 = r1 ^ 0x3030_3030;
            let x2 = r2 ^ 0x3030_3030;
            let x3 = r3 ^ 0x3030_3030;
            let any = x0 | x1 | x2 | x3;
            if any & 0xf8f8_f8f8 != 0 {
                break;
            }
            let w0 = u64::from(r0) | (0x0au64 << 32) | (u64::from(r1) << 40);
            let w1 = (u64::from(r1) >> 24)
                | (0x0au64 << 8)
                | (u64::from(r2) << 16)
                | (0x0au64 << 48)
                | (u64::from(r3) << 56);
            let w2 = (r3 >> 8) | (0x0au32 << 24);
            let out_p = dst.add(len);
            out_p.cast::<[u8; 8]>().write_unaligned(w0.to_le_bytes());
            out_p.add(8).cast::<[u8; 8]>().write_unaligned(w1.to_le_bytes());
            out_p.add(16).cast::<[u8; 4]>().write_unaligned(w2.to_le_bytes());
            if any != 0 {
                if x0 != 0 {
                    nz |= row_idx;
                }
                if x1 != 0 {
                    nz |= row_idx + 1;
                }
                if x2 != 0 {
                    nz |= row_idx + 2;
                }
                if x3 != 0 {
                    nz |= row_idx + 3;
                }
            }
        }
        off += 24;
        len += 20;
        row_idx += 4;
    }

    // SAFETY: `len` bytes were initialized in `output` within its capacity.
    unsafe { output.set_len(len) };
    *offset = off;
    *rows = row_idx;
    *nz_or = nz;
}

#[inline(always)]
pub(crate) fn calc_last_beat(midx: Option<usize>, row: usize, rows: usize) -> f64 {
    let m = midx.unwrap_or(0);
    let beat = (m as f64).mul_add(4.0, 4.0 * row as f64 / rows.max(1) as f64);
    note_row_to_beat(beat_to_note_row(beat))
}

// ============================================================================
// Chart Processing - Unified Implementation
// ============================================================================

/// What minimization produces besides rows and statistics.
struct Minimized {
    text: Vec<u8>,
    densities: Vec<usize>,
    beats: Vec<f32>,
    // Measure, row, and row count of the measure for the last row with an object.
    last: (Option<usize>, usize, usize),
}

impl Minimized {
    fn finish(self, stats: ArrowStats) -> MinimizedText {
        let last_beat = calc_last_beat(self.last.0, self.last.1, self.last.2);
        (self.text, stats, self.densities, self.beats, last_beat)
    }
}

// Reduces and counts the measure at the end of `rows`. Returns its row count.
fn finalize_measure<const L: usize, const NOTES: bool>(
    rows: &mut Vec<[u8; L]>,
    start: usize,
    shift: usize,
    out: &mut Minimized,
    counter: &mut RowCounter<L>,
    chart_notes: &mut ChartNotesScratch,
) -> usize {
    if start == rows.len() {
        out.densities.push(0);
        return 0;
    }
    let kept = reduce_rows_with_shift(&mut rows[start..], shift);
    rows.truncate(start + kept);
    let rows = &rows[start..];
    let measure = out.densities.len();
    append_row_beats(&mut out.beats, measure, kept);

    let (mut density, mut last_object) = (0, None);
    for (block, rows) in rows.chunks(MASK_ROWS).enumerate() {
        let start = block * MASK_ROWS;
        if let Some((steps, last_step)) = counter.count_taps::<NOTES>(rows, chart_notes) {
            density += steps;
            last_object = last_step.map(|row| start + row).or(last_object);
            continue;
        }
        for (index, row) in rows.iter().enumerate() {
            let count = counter.count::<NOTES>(row, chart_notes);
            density += usize::from(count.density);
            if count.object {
                last_object = Some(start + index);
            }
        }
    }
    if let Some(row) = last_object {
        out.last = (Some(measure), row, kept);
    }
    out.densities.push(density);

    let bytes = kept * (L + 1);
    out.text.reserve(bytes);
    let base = out.text.len();
    // SAFETY: `out.text` just reserved `bytes = rows.len() * (L + 1)` additional bytes.
    unsafe {
        let mut dst = out.text.as_mut_ptr().add(base);
        if L == 4 {
            let (rows4, []) = rows.as_flattened().as_chunks::<4>() else {
                unreachable!()
            };
            let (quads, rem) = rows4.as_chunks::<4>();
            for quad in quads {
                write_four_rows_4_nl(dst, quad);
                dst = dst.add(20);
            }
            for row in rem {
                std::ptr::copy_nonoverlapping(row.as_ptr(), dst, 4);
                *dst.add(4) = b'\n';
                dst = dst.add(5);
            }
        } else {
            for row in rows {
                std::ptr::copy_nonoverlapping(row.as_ptr(), dst, L);
                *dst.add(L) = b'\n';
                dst = dst.add(L + 1);
            }
        }
        out.text.set_len(base + bytes);
    }
    kept
}

// The most rows that chart text can hold.
const fn text_rows<const L: usize>(len: usize) -> usize {
    len / (L + 1)
}

// Parser state machine: minimized measures stay in the typed-row output itself,
// so typed analysis needs no separate measure allocation or row copy.
fn minimize_text<const L: usize, const NOTES: bool>(
    data: &[u8],
    rows: &mut Vec<[u8; L]>,
    counter: &mut RowCounter<L>,
    chart_notes: &mut ChartNotesScratch,
) -> Minimized {
    let capacity = text_rows::<L>(data.len());
    rows.reserve(capacity);
    let mut out = Minimized {
        text: Vec::with_capacity(data.len()),
        densities: Vec::with_capacity(data.len() / ((L + 1) * 4) + 1),
        beats: Vec::with_capacity(capacity),
        last: (None, 0, 0),
    };
    let mut start = 0;
    let mut nz_or = 0usize;
    let mut finish_measure = |rows: &mut Vec<[u8; L]>,
                              start: usize,
                              nz: usize,
                              out: &mut Minimized,
                              notes: &mut ChartNotesScratch| {
        let source_rows = rows.len() - start;
        let shift = reduce_shift_from_nz(source_rows, nz);
        let kept_rows = finalize_measure::<L, NOTES>(rows, start, shift, out, counter, notes);
        if NOTES {
            notes.keysounds.finish_measure(source_rows, kept_rows);
        }
    };

    let mut line_off = 0usize;
    loop {
        if L == 4 {
            // SAFETY: when `L == 4`, `Vec<[u8; L]>` and `Vec<[u8; 4]>` are the exact same type.
            let rows4 = unsafe { &mut *std::ptr::from_mut(rows).cast::<Vec<[u8; 4]>>() };
            read_plain_rows_4(data, &mut line_off, rows4, start, &mut nz_or);
        }
        if let Some(row) = next_cells(data, &mut line_off) {
            if !is_all_zero(row) {
                nz_or |= rows.len() - start;
            }
            rows.push(*row);
            continue;
        }
        if next_comma(data, &mut line_off) {
            finish_measure(rows, start, nz_or, &mut out, chart_notes);
            out.text.extend_from_slice(b",\n");
            start = rows.len();
            nz_or = 0;
            continue;
        }
        let Some(raw) = next_line(data, &mut line_off) else {
            break;
        };
        let line = skip_ws(raw);
        if line.is_empty() || line[0] == b'/' {
            continue;
        }

        match line[0] {
            b',' => {
                finish_measure(rows, start, nz_or, &mut out, chart_notes);
                out.text.extend_from_slice(b",\n");
                start = rows.len();
                nz_or = 0;
            }
            b';' => {
                finish_measure(rows, start, nz_or, &mut out, chart_notes);
                return out;
            }
            _ => {
                let row_idx = rows.len() - start;
                let row = if NOTES {
                    chart_notes.keysounds.parse_row(line, row_idx)
                } else {
                    parse_note_row(line)
                };
                if !is_all_zero(&row) {
                    nz_or |= row_idx;
                }
                rows.push(row);
            }
        }
    }
    finish_measure(rows, start, nz_or, &mut out, chart_notes);
    out
}

#[derive(Clone, Copy)]
enum ChartRows<'a> {
    Text(&'a [u8]),
    Routine(&'a RoutineChart),
}

fn minimize_routine_core<const L: usize, const NOTES: bool>(
    chart: &RoutineChart,
    rows: &mut Vec<[u8; L]>,
    counter: &mut RowCounter<L>,
    chart_notes: &mut ChartNotesScratch,
) -> Minimized {
    let capacity = chart.measure_count() * 3;
    rows.reserve(capacity);
    let mut out = Minimized {
        text: Vec::new(),
        densities: Vec::with_capacity(chart.measure_count().max(1)),
        beats: Vec::with_capacity(capacity),
        last: (None, 0, 0),
    };
    for measure in 0..chart.measure_count() {
        if measure != 0 {
            out.text.extend_from_slice(b",\n");
        }
        let start = rows.len();
        chart.append_measure(measure, None, rows);
        let shift = measure_reduce_shift(&rows[start..]);
        finalize_measure::<L, NOTES>(rows, start, shift, &mut out, counter, chart_notes);
    }
    if out.densities.is_empty() {
        out.densities.push(0);
    }
    out
}

#[must_use]
pub fn minimize_chart_and_count_with_lanes(
    data: &[u8],
    lanes: usize,
) -> (Vec<u8>, ArrowStats, Vec<usize>) {
    let ((chart, stats, densities, _, _), _) = minimize_direct::<false>(data, lanes, None);
    (chart, stats, densities)
}

#[must_use]
pub fn minimize_chart_count_rows(data: &[u8], lanes: usize) -> MinimizedText {
    minimize_chart_judged(data, lanes, None).0
}

/// Minimizes chart data and emits resolved note events without materializing rows.
pub fn minimize_chart_count_rows_notes(
    data: &[u8],
    lanes: usize,
    chart_notes: &mut ChartNotesScratch,
) -> MinimizedText {
    minimize_chart_judged(data, lanes, Some(chart_notes)).0
}

/// Minimizes chart data without materializing rows, and emits resolved note events
/// if asked to. Also returns whether the statistics are the timing-aware ones on a
/// chart where every row is judged.
#[doc(hidden)]
#[must_use]
pub fn minimize_chart_judged(
    data: &[u8],
    lanes: usize,
    chart_notes: Option<&mut ChartNotesScratch>,
) -> (MinimizedText, bool) {
    minimize_direct::<true>(data, lanes, chart_notes)
}

fn minimize_direct<const BEATS: bool>(
    data: &[u8],
    lanes: usize,
    chart_notes: Option<&mut ChartNotesScratch>,
) -> (MinimizedText, bool) {
    macro_rules! minimize {
        ($lanes:literal) => {
            if let Some(notes) = chart_notes {
                notes.begin($lanes, data.len() / ($lanes + 1));
                minimize_rows_direct::<$lanes, BEATS, true>(data, notes)
            } else {
                let mut notes = ChartNotesScratch::default();
                minimize_rows_direct::<$lanes, BEATS, false>(data, &mut notes)
            }
        };
    }
    match lanes {
        5 => minimize!(5),
        8 => minimize!(8),
        10 => minimize!(10),
        _ => minimize!(4),
    }
}

// Appends a row and its newline in one write.
#[inline(always)]
fn push_row_text<const L: usize>(output: &mut Vec<u8>, row: &[u8; L]) {
    output.reserve(L + 1);
    let len = output.len();
    // SAFETY: `output` just reserved capacity for `L + 1` additional bytes.
    unsafe {
        let dst = output.as_mut_ptr().add(len);
        std::ptr::copy_nonoverlapping(row.as_ptr(), dst, L);
        *dst.add(L) = b'\n';
        output.set_len(len + L + 1);
    }
}

fn compact_output_rows<const L: usize>(
    output: &mut Vec<u8>,
    start: usize,
    rows: usize,
    shift: usize,
) -> usize {
    if shift == 0 {
        return rows;
    }
    let stride = L + 1;
    let step = 1usize << shift;
    let len = rows >> shift;
    debug_assert!(start + rows * stride <= output.len());
    // SAFETY: `start + rows * stride <= output.len()` and for `1 <= row < len`,
    // `row * stride + stride <= row * step * stride` so source and destination do not overlap.
    unsafe {
        let base = output.as_mut_ptr().add(start);
        for row in 1..len {
            std::ptr::copy_nonoverlapping(base.add(row * step * stride), base.add(row * stride), stride);
        }
    }
    output.truncate(start + len * stride);
    len
}

// Reduces and counts the measure from `start` on, already written as text.
fn finish_text_measure<const L: usize, const BEATS: bool, const NOTES: bool>(
    out: &mut Minimized,
    start: usize,
    source_rows: usize,
    nz_or: usize,
    counter: &mut RowCounter<L>,
    chart_notes: &mut ChartNotesScratch,
) {
    if source_rows == 0 {
        out.densities.push(0);
        return;
    }
    let measure = out.densities.len();
    let shift = reduce_shift_from_nz(source_rows, nz_or);
    let rows = compact_output_rows::<L>(&mut out.text, start, source_rows, shift);
    if NOTES {
        chart_notes.keysounds.finish_measure(source_rows, rows);
    }
    if BEATS {
        append_row_beats(&mut out.beats, measure, rows);
    }
    let (mut density, mut last_object) = (0, None);
    let stride = L + 1;
    debug_assert!(start + rows * stride <= out.text.len());
    // SAFETY: `compact_output_rows` keeps exactly `rows` rows of `L + 1` bytes starting at `start`.
    let base = unsafe { out.text.as_ptr().add(start) };
    let mut index = 0usize;
    if L == 4 && !NOTES && !counter.in_hold {
        let mut p = base;
        while index < rows {
            // SAFETY: `index < rows` and `L == 4`, so 4 bytes at `p = base + index * 5` are valid.
            let w = u32::from_le(unsafe { p.cast::<u32>().read_unaligned() }) ^ 0x3030_3030;
            if w == 0 {
                index += 1;
                p = unsafe { p.add(5) };
                continue;
            }
            if w & !0x0101_0101 == 0 {
                let mask = (w.wrapping_mul(0x0102_0408) >> 24) as u8;
                counter.tap_rows[usize::from(mask)] += 1;
                density += 1;
                last_object = Some(index);
                index += 1;
                p = unsafe { p.add(5) };
                continue;
            }
            break;
        }
    }
    while index < rows {
        let row = unsafe { &*(base.add(index * stride).cast::<[u8; L]>()) };
        let count = counter.count::<NOTES>(row, chart_notes);
        density += usize::from(count.density);
        if count.object {
            last_object = Some(index);
        }
        index += 1;
    }
    if let Some(row) = last_object {
        out.last = (Some(measure), row, rows);
    }
    out.densities.push(density);
}

// Parser state machine: rows are written directly into their retained output
// buffer, then compacted in place when each measure ends.
fn minimize_rows_direct<const L: usize, const BEATS: bool, const NOTES: bool>(
    data: &[u8],
    chart_notes: &mut ChartNotesScratch,
) -> (MinimizedText, bool) {
    let mut out = Minimized {
        text: Vec::with_capacity(data.len()),
        densities: Vec::with_capacity(data.len() / ((L + 1) * 4) + 1),
        beats: Vec::with_capacity(if BEATS { data.len() / (L + 1) } else { 0 }),
        last: (None, 0, 0),
    };
    let mut counter = RowCounter::<L>::new();
    let (mut start, mut rows, mut nz_or) = (0usize, 0usize, 0usize);
    let mut line_off = 0usize;
    loop {
        if L == 4 {
            read_plain_text_rows_4(data, &mut line_off, &mut out.text, &mut rows, &mut nz_or);
        }
        if let Some(row) = next_cells::<L>(data, &mut line_off) {
            if !is_all_zero(row) {
                nz_or |= rows;
            }
            push_row_text(&mut out.text, row);
            rows += 1;
            continue;
        }
        if next_comma(data, &mut line_off) {
            finish_text_measure::<L, BEATS, NOTES>(
                &mut out,
                start,
                rows,
                nz_or,
                &mut counter,
                chart_notes,
            );
            out.text.extend_from_slice(b",\n");
            (start, rows, nz_or) = (out.text.len(), 0, 0);
            continue;
        }
        let Some(raw) = next_line(data, &mut line_off) else {
            break;
        };
        let line = skip_ws(raw);
        if line.is_empty() || line[0] == b'/' {
            continue;
        }
        match line[0] {
            b',' => {
                finish_text_measure::<L, BEATS, NOTES>(
                    &mut out,
                    start,
                    rows,
                    nz_or,
                    &mut counter,
                    chart_notes,
                );
                out.text.extend_from_slice(b",\n");
                (start, rows, nz_or) = (out.text.len(), 0, 0);
            }
            b';' => break,
            _ => {
                let row = if NOTES {
                    chart_notes.keysounds.parse_row(line, rows)
                } else {
                    parse_note_row(line)
                };
                if !is_all_zero(&row) {
                    nz_or |= rows;
                }
                push_row_text::<L>(&mut out.text, &row);
                rows += 1;
            }
        }
    }
    finish_text_measure::<L, BEATS, NOTES>(
        &mut out,
        start,
        rows,
        nz_or,
        &mut counter,
        chart_notes,
    );
    if NOTES {
        chart_notes.finish();
    }

    counter.finish();
    let is_judged = counter.is_judged();
    let recount = || recalc_phantom_stats(&parse_minimized_rows::<L>(&out.text));
    let stats = counter.into_stats(recount);
    (out.finish(stats), is_judged)
}

#[must_use]
pub(crate) fn chart_last_beat(data: &[u8], lanes: usize) -> f64 {
    dispatch_lanes!(lanes, chart_last_beat_impl(data))
}

// Scan raw rows directly: reduction only removes all-zero rows, which do
// not change hold state. Scaling both the row and row count by a power of two
// preserves the exact beat calculation, so no measure storage is needed.
fn chart_last_beat_impl<const L: usize>(data: &[u8]) -> f64 {
    let mut object_depths = [0u32; L];
    let (mut last_m, mut last_r, mut last_rows) = (None, 0usize, 0usize);
    let (mut midx, mut rows, mut last) = (0usize, 0usize, None);
    let mut line_off = 0usize;
    while let Some(raw) = next_line(data, &mut line_off) {
        let line = skip_ws(raw);
        if line.is_empty() || line[0] == b'/' {
            continue;
        }
        match line[0] {
            b',' | b';' => {
                if let Some(row) = last {
                    (last_m, last_r, last_rows) = (Some(midx), row, rows);
                }
                if line[0] == b';' {
                    return calc_last_beat(last_m, last_r, last_rows);
                }
                midx += 1;
                rows = 0;
                last = None;
            }
            _ => {
                let row = parse_note_row(line);
                if !is_all_zero(&row) && row_has_object(&row, &mut object_depths) {
                    last = Some(rows);
                }
                rows += 1;
            }
        }
    }
    if let Some(row) = last {
        (last_m, last_r, last_rows) = (Some(midx), row, rows);
    }
    calc_last_beat(last_m, last_r, last_rows)
}

#[inline(always)]
fn row_has_object<const L: usize>(line: &[u8; L], object_depths: &mut [u32; L]) -> bool {
    let mut object = false;
    for (&ch, depth) in line.iter().zip(object_depths) {
        match ch {
            b'1' | b'M' | b'L' | b'F' | b'K' => {
                *depth = 0;
                object = true;
            }
            b'2' | b'4' => *depth = depth.saturating_add(1),
            b'3' => {
                object |= *depth > 0;
                *depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    object
}

fn finish_timing_rows<const L: usize>(
    rows: &mut Vec<[u8; L]>,
    start: usize,
    midx: usize,
    beats: &mut Vec<f32>,
) -> bool {
    if start == rows.len() {
        return false;
    }
    let len = reduce_rows(&mut rows[start..]);
    rows.truncate(start + len);
    append_row_beats(beats, midx, len);
    rows[start..].iter().any(row_has_hold_head)
}

fn minimize_timing_rows<const L: usize>(data: &[u8]) -> (Vec<[u8; L]>, Vec<f32>, bool) {
    let cap = data.len() / (L + 1);
    let mut rows = Vec::with_capacity(cap);
    let mut beats = Vec::with_capacity(cap);
    let mut has_holds = false;
    let (mut midx, mut done) = (0usize, false);
    let mut start = 0;

    let mut line_off = 0usize;
    while let Some(raw) = next_line(data, &mut line_off) {
        let line = skip_ws(raw);
        if line.is_empty() || line[0] == b'/' {
            continue;
        }

        match line[0] {
            b',' => {
                has_holds |= finish_timing_rows(&mut rows, start, midx, &mut beats);
                start = rows.len();
                midx += 1;
            }
            b';' => {
                has_holds |= finish_timing_rows(&mut rows, start, midx, &mut beats);
                done = true;
                break;
            }
            _ => rows.push(parse_note_row(line)),
        }
    }

    if !done {
        has_holds |= finish_timing_rows(&mut rows, start, midx, &mut beats);
    }

    (rows, beats, has_holds)
}

/// Owned output from minimization: text, statistics, measure densities, row beats,
/// and the last beat with an object.
pub type MinimizedText = (Vec<u8>, ArrowStats, Vec<usize>, Vec<f32>, f64);

/// Owned output from typed-row minimization.
pub type MinimizedTypedRows<const L: usize> =
    (Vec<u8>, ArrowStats, Vec<usize>, Vec<[u8; L]>, Vec<f32>, f64);

#[must_use]
pub fn minimize_rows_typed<const L: usize>(data: &[u8]) -> MinimizedTypedRows<L> {
    let mut scratch = TypedRowsScratch::default();
    let (out, stats, dens, beats, last) = minimize_rows_typed_in(data, &mut scratch);
    (out, stats, dens, scratch.rows, beats, last)
}

/// Reusable temporary storage for typed-row chart minimization.
#[derive(Default)]
pub struct TypedRowsScratch<const L: usize> {
    rows: Vec<[u8; L]>,
    is_judged: bool,
}

impl<const L: usize> TypedRowsScratch<L> {
    /// Minimized typed rows from the latest call.
    #[must_use]
    pub fn rows(&self) -> &[[u8; L]] {
        &self.rows
    }

    /// Whether the latest call's statistics are also the timing-aware ones on a
    /// chart where every row is judged.
    #[doc(hidden)]
    #[must_use]
    pub const fn is_judged(&self) -> bool {
        self.is_judged
    }

    /// Clears prior rows while retaining their allocation.
    pub fn clear(&mut self) {
        self.rows.clear();
        self.is_judged = false;
    }

    /// Makes room for the rows of chart text up to this long, so that a file's longer
    /// charts need not grow the buffer one by one.
    #[doc(hidden)]
    pub fn reserve_for_text(&mut self, len: usize) {
        self.rows.clear();
        self.rows.reserve_exact(text_rows::<L>(len));
    }

    /// Capacity of the retained typed-row output buffer.
    #[must_use]
    pub fn row_capacity(&self) -> usize {
        self.rows.capacity()
    }
}

impl<const L: usize> core::fmt::Debug for TypedRowsScratch<L> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TypedRowsScratch")
            .field("row_capacity", &self.rows.capacity())
            .field("is_judged", &self.is_judged)
            .finish()
    }
}

/// Minimizes chart data while reusing its typed-row allocation.
///
/// The output, densities, and beat positions remain owned because callers
/// retain them; the temporary typed rows can be cleared and reused between
/// charts.
pub fn minimize_rows_typed_in<const L: usize>(
    data: &[u8],
    scratch: &mut TypedRowsScratch<L>,
) -> MinimizedText {
    let mut chart_notes = ChartNotesScratch::default();
    minimize_rows_typed_in_impl::<L, false>(ChartRows::Text(data), scratch, &mut chart_notes)
}

/// Minimizes typed rows and emits resolved note events while reusing storage.
pub fn minimize_rows_typed_in_notes<const L: usize>(
    data: &[u8],
    scratch: &mut TypedRowsScratch<L>,
    chart_notes: &mut ChartNotesScratch,
) -> MinimizedText {
    chart_notes.begin(L, data.len() / (L + 1));
    minimize_rows_typed_in_impl::<L, true>(ChartRows::Text(data), scratch, chart_notes)
}

/// Analyzes the merged Routine grid and carries its participant and keysound
/// metadata over to the emitted note events.
#[doc(hidden)]
pub fn minimize_routine_rows_in<const L: usize>(
    chart: &RoutineChart,
    scratch: &mut TypedRowsScratch<L>,
    notes: Option<&mut ChartNotesScratch>,
) -> MinimizedText {
    let input = ChartRows::Routine(chart);
    if let Some(notes) = notes {
        notes.begin(L, 0);
        let result = minimize_rows_typed_in_impl::<L, true>(input, scratch, notes);
        let mut native_rows = chart.native_rows();
        let mut previous_row = 0;
        let mut native_row = native_rows.next().unwrap_or_default();
        for note in &mut notes.notes {
            let row = note.row_index as usize;
            if row != previous_row {
                native_row = native_rows
                    .nth(row - previous_row - 1)
                    .expect("valid Routine row");
                previous_row = row;
            }
            let column = note.column as usize;
            let cell = chart.cell(native_row, column);
            note.player = cell.player;
            if let Some(index) = cell.keysound_index {
                notes
                    .keysounds
                    .positions
                    .push(KeysoundPosition { row, column, index });
            }
        }
        result
    } else {
        minimize_rows_typed_in_impl::<L, false>(input, scratch, &mut ChartNotesScratch::default())
    }
}

// Routine charts are rare. Inlined, this would give every caller its large frame.
#[inline(never)]
pub(crate) fn minimize_routine(data: &[u8], lanes: usize) -> MinimizedText {
    let chart = RoutineChart::parse(data, lanes);
    match lanes {
        8 => minimize_routine_rows_in::<8>(&chart, &mut TypedRowsScratch::default(), None),
        10 => minimize_routine_rows_in::<10>(&chart, &mut TypedRowsScratch::default(), None),
        _ => unreachable!("unsupported Routine width"),
    }
}

fn minimize_rows_typed_in_impl<const L: usize, const NOTES: bool>(
    input: ChartRows<'_>,
    scratch: &mut TypedRowsScratch<L>,
    chart_notes: &mut ChartNotesScratch,
) -> MinimizedText {
    scratch.clear();
    let rows = &mut scratch.rows;
    let mut counter = RowCounter::new();
    let out = match input {
        ChartRows::Text(data) => minimize_text::<L, NOTES>(data, rows, &mut counter, chart_notes),
        ChartRows::Routine(chart) => {
            minimize_routine_core::<L, NOTES>(chart, rows, &mut counter, chart_notes)
        }
    };
    if NOTES {
        chart_notes.finish();
    }
    counter.finish();
    scratch.is_judged = counter.is_judged();
    out.finish(counter.into_stats(|| recalc_phantom_stats(rows)))
}

/// Owned output from four-lane minimization with packed note masks.
pub type MinimizedChartRows = (
    Vec<u8>,
    ArrowStats,
    Vec<usize>,
    Vec<[u8; 4]>,
    Vec<f32>,
    f64,
    Vec<u8>,
);

#[must_use]
pub fn minimize_chart_rows_bits(data: &[u8]) -> MinimizedChartRows {
    let (out, stats, dens, rows, beats, last) = minimize_rows_typed::<4>(data);
    let mask = |row: &[u8; 4]| {
        let lanes = row.iter().rev();
        lanes.fold(0, |mask, &ch| mask << 1 | u8::from(is_note(ch)))
    };
    let bits = rows.iter().map(mask).collect();
    (out, stats, dens, rows, beats, last, bits)
}

#[must_use]
pub fn minimize_chart_for_hash(data: &[u8], lanes: usize) -> Vec<u8> {
    dispatch_lanes!(lanes, minimize_hash_impl(data))
}

fn minimize_hash_impl<const L: usize>(data: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(data.len());
    for_each_minimized_measure::<L, _>(data, |_, measure, separator| {
        for line in measure {
            push_row_text(&mut output, line);
        }
        if separator {
            output.extend_from_slice(b",\n");
        }
    });
    output
}

pub(crate) fn for_each_minimized_measure<const L: usize, F>(data: &[u8], mut on_measure: F)
where
    F: FnMut(usize, &[[u8; L]], bool),
{
    let mut measure = Vec::with_capacity(192);
    for_each_minimized_measure_in(data, &mut measure, &mut on_measure);
}

#[inline]
pub(crate) fn for_each_minimized_measure_in<const L: usize, F>(
    data: &[u8],
    measure: &mut Vec<[u8; L]>,
    mut on_measure: F,
) where
    F: FnMut(usize, &[[u8; L]], bool),
{
    measure.clear();
    measure.reserve(192);
    let (mut measure_idx, mut done, mut nz_or) = (0usize, false, 0usize);

    let mut line_off = 0usize;
    loop {
        if L == 4 {
            // SAFETY: when `L == 4`, `Vec<[u8; L]>` and `Vec<[u8; 4]>` are the exact same type.
            let measure4 = unsafe { &mut *std::ptr::from_mut(measure).cast::<Vec<[u8; 4]>>() };
            read_plain_rows_4(data, &mut line_off, measure4, 0, &mut nz_or);
        }
        if let Some(row) = next_cells(data, &mut line_off) {
            if !is_all_zero(row) {
                nz_or |= measure.len();
            }
            measure.push(*row);
            continue;
        }
        if next_comma(data, &mut line_off) {
            let shift = reduce_shift_from_nz(measure.len(), nz_or);
            let len = reduce_rows_with_shift(measure, shift);
            measure.truncate(len);
            on_measure(measure_idx, measure.as_slice(), true);
            measure.clear();
            nz_or = 0;
            measure_idx += 1;
            continue;
        }
        let Some(raw) = next_line(data, &mut line_off) else {
            break;
        };
        let line = skip_ws(raw);
        if line.is_empty() || line[0] == b'/' {
            continue;
        }

        match line[0] {
            b',' => {
                let shift = reduce_shift_from_nz(measure.len(), nz_or);
                let len = reduce_rows_with_shift(measure, shift);
                measure.truncate(len);
                on_measure(measure_idx, measure.as_slice(), true);
                measure.clear();
                nz_or = 0;
                measure_idx += 1;
            }
            b';' => {
                let shift = reduce_shift_from_nz(measure.len(), nz_or);
                let len = reduce_rows_with_shift(measure, shift);
                measure.truncate(len);
                on_measure(measure_idx, measure.as_slice(), false);
                done = true;
                break;
            }
            _ => {
                let row = parse_note_row(line);
                if !is_all_zero(&row) {
                    nz_or |= measure.len();
                }
                measure.push(row);
            }
        }
    }

    if !done {
        let shift = reduce_shift_from_nz(measure.len(), nz_or);
        let len = reduce_rows_with_shift(measure, shift);
        measure.truncate(len);
        on_measure(measure_idx, measure.as_slice(), false);
    }
}

#[must_use]
pub fn measure_equally_spaced(data: &[u8], lanes: usize) -> Vec<bool> {
    dispatch_lanes!(lanes, equally_spaced_impl(data))
}

// Reduction retains every nonzero row. Its power-of-two stride is limited by
// the row count and the least-aligned nonzero row, so spacing needs no row buffer.
fn equally_spaced_impl<const L: usize>(data: &[u8]) -> Vec<bool> {
    let mut results = Vec::with_capacity(count_byte(data, b',') + 1);
    let (mut rows, mut notes, mut shift) = (0usize, 0usize, usize::BITS);
    let mut spaced = true;
    let mut line_off = 0usize;
    while let Some(raw) = next_line(data, &mut line_off) {
        let line = skip_ws(raw);
        if line.is_empty() || line[0] == b'/' {
            continue;
        }
        match line[0] {
            b',' | b';' => {
                results.push(
                    spaced && (rows == 0 || notes == rows >> shift.min(rows.trailing_zeros())),
                );
                if line[0] == b';' {
                    return results;
                }
                (rows, notes, shift) = (0, 0, usize::BITS);
                spaced = true;
            }
            _ => {
                if !spaced {
                    continue;
                }
                let row = parse_note_row::<L>(line);
                // A unit stride cannot grow again; the remaining rows only
                // need note checks, with no zero scan or alignment bookkeeping.
                if shift == 0 {
                    spaced = row.iter().copied().any(is_note);
                    continue;
                }
                if is_all_zero(&row) {
                    // Row zero always survives reduction.
                    spaced = rows != 0;
                } else {
                    shift = shift.min(rows.trailing_zeros());
                    spaced = row.iter().copied().any(is_note);
                    notes += usize::from(spaced);
                }
                rows += 1;
                spaced &= shift != 0 || notes == rows;
            }
        }
    }
    results.push(spaced && (rows == 0 || notes == rows >> shift.min(rows.trailing_zeros())));
    results
}

/// Visits spacing flags for note data that has already been minimized.
///
/// # Errors
///
/// Returns the first error produced by `visit`.
pub fn visit_measure_spacing<E>(
    data: &[u8],
    lanes: usize,
    visit: impl FnMut(bool) -> Result<(), E>,
) -> Result<(), E> {
    match lanes {
        5 => visit_spacing_impl::<5, _, _>(data, visit),
        8 => visit_spacing_impl::<8, _, _>(data, visit),
        10 => visit_spacing_impl::<10, _, _>(data, visit),
        _ => visit_spacing_impl::<4, _, _>(data, visit),
    }
}

// Checks whether any byte in a packed digit word (`0..=7` per byte after XOR `0x30`)
// is `'1'` (1), `'2'` (2), or `'4'` (4): exact single-bit test on the 3 low bits.
#[inline(always)]
const fn digit_word_has_note4(digits: u32) -> bool {
    let b0 = digits & 0x0101_0101;
    let b1 = (digits >> 1) & 0x0101_0101;
    let b2 = (digits >> 2) & 0x0101_0101;
    ((b0 ^ b1 ^ b2) & !(b0 & b1 & b2)) != 0
}

#[inline(always)]
const fn digit_word_has_note8(digits: u64) -> bool {
    let b0 = digits & 0x0101_0101_0101_0101;
    let b1 = (digits >> 1) & 0x0101_0101_0101_0101;
    let b2 = (digits >> 2) & 0x0101_0101_0101_0101;
    ((b0 ^ b1 ^ b2) & !(b0 & b1 & b2)) != 0
}

#[allow(clippy::too_many_lines)]
fn visit_spacing_impl<const L: usize, E, F>(data: &[u8], mut visit: F) -> Result<(), E>
where
    F: FnMut(bool) -> Result<(), E>,
{
    let (mut spaced, mut done) = (true, false);
    let mut line_off = 0usize;
    let len = data.len();
    loop {
        if !spaced {
            let Some(rest) = data.get(line_off..) else {
                break;
            };
            let Some(rel) = find_any(rest, *b",;/") else {
                break;
            };
            let pos = line_off + rel;
            match data[pos] {
                b',' => {
                    visit(false)?;
                    spaced = true;
                    line_off = pos + 1;
                    if data.get(line_off) == Some(&b'\n') {
                        line_off += 1;
                    }
                    continue;
                }
                b';' => {
                    visit(false)?;
                    done = true;
                    break;
                }
                _ => {
                    // Slash: let `next_line` handle comments (`//`) vs lone `/`.
                    line_off = pos;
                }
            }
        }
        // Fast path for minimized charts: plain LF-terminated digit rows (`0..=7`)
        // and `,\n` measure separators avoid `next_line` + `find_any` scans.
        if L == 4 {
            // 4-row LF batch fast path for equally-spaced tap streams (20 bytes/iter).
            while spaced && line_off + 20 <= len {
                // SAFETY: `line_off + 20 <= len`.
                unsafe {
                    let p = data.as_ptr().add(line_off);
                    let nl = (*p.add(4) ^ b'\n')
                        | (*p.add(9) ^ b'\n')
                        | (*p.add(14) ^ b'\n')
                        | (*p.add(19) ^ b'\n');
                    if nl != 0 {
                        break;
                    }
                    let d0 = u32::from_le_bytes(p.cast::<[u8; 4]>().read_unaligned()) ^ 0x3030_3030;
                    let d1 =
                        u32::from_le_bytes(p.add(5).cast::<[u8; 4]>().read_unaligned()) ^ 0x3030_3030;
                    let d2 = u32::from_le_bytes(p.add(10).cast::<[u8; 4]>().read_unaligned())
                        ^ 0x3030_3030;
                    let d3 = u32::from_le_bytes(p.add(15).cast::<[u8; 4]>().read_unaligned())
                        ^ 0x3030_3030;
                    if (d0 | d1 | d2 | d3) & !0x0101_0101 != 0 {
                        break;
                    }
                    line_off += 20;
                    if d0 == 0 || d1 == 0 || d2 == 0 || d3 == 0 {
                        spaced = false;
                        break;
                    }
                }
            }
            if !spaced {
                continue;
            }
            if line_off + 5 <= len {
                let b0 = data[line_off];
                if b0 == b',' && data[line_off + 1] == b'\n' {
                    visit(spaced)?;
                    spaced = true;
                    line_off += 2;
                    continue;
                }
                if data[line_off + 4] == b'\n' {
                    let w = u32::from_le_bytes([
                        b0,
                        data[line_off + 1],
                        data[line_off + 2],
                        data[line_off + 3],
                    ]);
                    let d = w ^ 0x3030_3030;
                    if d & 0xf8f8_f8f8 == 0 {
                        if d == 0 {
                            spaced = false;
                        } else if d & !0x0101_0101 != 0 {
                            spaced = digit_word_has_note4(d);
                        }
                        line_off += 5;
                        continue;
                    }
                }
            }
        } else if L == 8 && line_off + 9 <= len {
            let b0 = data[line_off];
            if b0 == b',' && data[line_off + 1] == b'\n' {
                visit(spaced)?;
                spaced = true;
                line_off += 2;
                continue;
            }
            if data[line_off + 8] == b'\n' {
                let w = u64::from_le_bytes([
                    b0,
                    data[line_off + 1],
                    data[line_off + 2],
                    data[line_off + 3],
                    data[line_off + 4],
                    data[line_off + 5],
                    data[line_off + 6],
                    data[line_off + 7],
                ]);
                let d = w ^ 0x3030_3030_3030_3030;
                if d & 0xf8f8_f8f8_f8f8_f8f8 == 0 {
                    if spaced {
                        if d == 0 {
                            spaced = false;
                        } else if d & !0x0101_0101_0101_0101 != 0 {
                            spaced = digit_word_has_note8(d);
                        }
                    }
                    line_off += 9;
                    continue;
                }
            }
        } else if line_off + 2 <= len && data[line_off] == b',' && data[line_off + 1] == b'\n' {
            visit(spaced)?;
            spaced = true;
            line_off += 2;
            continue;
        }
        let Some(raw) = next_line(data, &mut line_off) else {
            break;
        };
        let line = skip_ws(raw);
        if line.is_empty() || line[0] == b'/' {
            continue;
        }
        match line[0] {
            b',' => {
                visit(spaced)?;
                spaced = true;
            }
            b';' => {
                visit(spaced)?;
                done = true;
                break;
            }
            _ => spaced &= parse_note_row::<L>(line).into_iter().any(is_note),
        }
    }
    if !done {
        visit(spaced)?;
    }
    Ok(())
}

pub(crate) fn for_each_minimized_row(
    data: &[u8],
    lanes: usize,
    mut on_row: impl FnMut(usize, usize, usize, &[u8]),
) {
    macro_rules! visit_rows {
        ($lanes:literal) => {
            for_each_minimized_measure::<$lanes, _>(data, |measure_idx, rows, _| {
                for (row_idx, row) in rows.iter().enumerate() {
                    on_row(measure_idx, row_idx, rows.len(), row);
                }
            })
        };
    }
    match lanes {
        5 => visit_rows!(5),
        8 => visit_rows!(8),
        10 => visit_rows!(10),
        _ => visit_rows!(4),
    }
}

// ============================================================================
// Timing-Aware Stats
// ============================================================================

#[must_use]
pub fn compute_timing_aware_stats(data: &[u8], lanes: usize, timing: &TimingData) -> ArrowStats {
    dispatch_lanes!(lanes, timing_stats_typed(data, timing))
}

fn timing_stats_typed<const L: usize>(data: &[u8], timing: &TimingData) -> ArrowStats {
    let (rows, beats, has_holds) = minimize_timing_rows::<L>(data);
    if has_holds {
        compute_timing_aware_stats_from_rows_with_row_to_beat::<L>(&rows, timing, &beats)
    } else {
        compute_timing_aware_stats_no_holds_from_rows::<L>(&rows, timing, &beats)
    }
}

#[must_use]
pub fn compute_timing_aware_stats_with_row_to_beat(
    data: &[u8],
    lanes: usize,
    timing: &TimingData,
    beats: &[f32],
) -> ArrowStats {
    // Judgable charts stream rows from the text; only repair needs them stored.
    macro_rules! compute {
        ($lanes:literal) => {{
            if has_nonjudgable_rows(timing) {
                let rows = parse_minimized_rows::<$lanes>(data);
                compute_timing_aware_stats_from_rows_with_row_to_beat(&rows, timing, beats)
            } else {
                judgable_stats(min_rows::<$lanes>(data))
                    .unwrap_or_else(|| recalc_judgable_stats(&parse_minimized_rows::<$lanes>(data)))
            }
        }};
    }
    match lanes {
        5 => compute!(5),
        8 => compute!(8),
        10 => compute!(10),
        _ => compute!(4),
    }
}

/// Counts minimized chart text without allocating row storage.
///
/// Use when minimization has confirmed there are no valid hold or roll heads.
/// Phantom heads and tails are ignored, as in the typed no-hold API.
#[must_use]
pub fn compute_no_hold_stats(
    data: &[u8],
    lanes: usize,
    timing: &TimingData,
    beats: &[f32],
) -> ArrowStats {
    macro_rules! compute {
        ($lanes:literal) => {{
            let mut stats = ArrowStats::default();
            if has_nonjudgable_rows(timing) {
                let mut judgable = JudgableRowCursor::new(timing);
                for (idx, row) in min_rows::<$lanes>(data).enumerate() {
                    let judged = judgable.is_judgable(beat_to_note_row_f32(beats[idx]));
                    process_timing_row_no_holds(row, judged, &mut stats);
                }
            } else {
                for row in min_rows::<$lanes>(data) {
                    process_timing_row_no_holds_judgable(row, &mut stats);
                }
            }
            stats
        }};
    }
    match lanes {
        5 => compute!(5),
        8 => compute!(8),
        10 => compute!(10),
        _ => compute!(4),
    }
}

#[must_use]
pub fn compute_timing_aware_stats_from_rows_with_row_to_beat<const L: usize>(
    rows: &[[u8; L]],
    timing: &TimingData,
    beats: &[f32],
) -> ArrowStats {
    if rows.is_empty() {
        return ArrowStats::default();
    }
    if !has_nonjudgable_rows(timing) {
        return process_rows_judgable(rows);
    }
    let mut judgable = JudgableRowCursor::new(timing);
    process_timing_rows::<L>(rows, |idx| {
        judgable.is_judgable(beat_to_note_row_f32(beats[idx]))
    })
}

#[must_use]
pub fn compute_timing_aware_stats_no_holds_from_rows<const L: usize>(
    rows: &[[u8; L]],
    timing: &TimingData,
    beats: &[f32],
) -> ArrowStats {
    if !has_nonjudgable_rows(timing) {
        return process_timing_rows_no_holds_all_judgable::<L>(rows.iter());
    }
    process_timing_rows_no_holds::<L>(rows.iter(), timing, beats)
}

fn process_timing_rows_no_holds_all_judgable<'a, const L: usize>(
    rows: impl Iterator<Item = &'a [u8; L]>,
) -> ArrowStats {
    let mut stats = ArrowStats::default();
    for line in rows {
        process_timing_row_no_holds_judgable(line, &mut stats);
    }
    stats
}

fn process_timing_rows_no_holds<'a, const L: usize>(
    rows: impl Iterator<Item = &'a [u8; L]>,
    timing: &TimingData,
    beats: &[f32],
) -> ArrowStats {
    let mut stats = ArrowStats::default();
    let mut judgable = JudgableRowCursor::new(timing);
    for (ridx, line) in rows.enumerate() {
        process_timing_row_no_holds(
            line,
            judgable.is_judgable(beat_to_note_row_f32(beats[ridx])),
            &mut stats,
        );
    }
    stats
}

fn process_rows_judgable<const L: usize>(rows: &[[u8; L]]) -> ArrowStats {
    judgable_stats(rows.iter()).unwrap_or_else(|| recalc_judgable_stats(rows))
}

// Single-pass row state machine: keeping hold depth, active-hold hand counts,
// and fallback triggers together avoids hold-end allocations on ordinary charts.
// `None` means the rows need the cold repair pass.
#[allow(clippy::too_many_lines)]
fn judgable_stats<'a, const L: usize>(
    rows: impl Iterator<Item = &'a [u8; L]>,
) -> Option<ArrowStats> {
    let mut stats = ArrowStats::default();
    let mut depths = [0u8; L];
    // Columns with nonzero depth, kept for the four- and eight-lane tap path.
    let mut held = 0u8;
    let mut active = 0i32;
    let mut prev_ends = 0i32;

    for line in rows {
        active -= prev_ends;
        prev_ends = 0;

        // Tap-only rows count from one mask; a tap inside a hold needs repair.
        if let Some(mask) = tap_line_mask(line) {
            if mask & held != 0 {
                return None;
            }
            if mask != 0 {
                add_tap_counts(&mut stats, mask, 1, active);
            }
            continue;
        }

        let (mut notes, mut new_holds) = (0u32, 0i32);
        let mut has_note = false;

        for (c, &ch) in line.iter().enumerate() {
            match ch {
                b'1' => {
                    if depths[c] != 0 {
                        return None;
                    }
                    has_note = true;
                    notes += 1;
                    stats.total_arrows += 1;
                    bump_dir(&mut stats, c);
                }
                b'2' | b'4' => {
                    if depths[c] as usize == HOLD_STACK_CAP {
                        return None;
                    }
                    depths[c] += 1;
                    if L <= 8 {
                        held |= 1 << c;
                    }
                    has_note = true;
                    notes += 1;
                    new_holds += 1;
                    stats.total_arrows += 1;
                    if ch == b'2' {
                        stats.holds += 1;
                    } else {
                        stats.rolls += 1;
                    }
                    bump_dir(&mut stats, c);
                }
                b'3' => {
                    if depths[c] != 0 {
                        depths[c] -= 1;
                        if L <= 8 && depths[c] == 0 {
                            held &= !(1 << c);
                        }
                        prev_ends += 1;
                    }
                }
                b'L' => {
                    if depths[c] != 0 {
                        return None;
                    }
                    has_note = true;
                    notes += 1;
                    stats.total_arrows += 1;
                    stats.lifts += 1;
                    bump_dir(&mut stats, c);
                }
                b'l' => {
                    has_note = true;
                    notes += 1;
                    stats.total_arrows += 1;
                    stats.lifts += 1;
                    bump_dir(&mut stats, c);
                }
                b'M' | b'F' => {
                    if depths[c] != 0 {
                        return None;
                    }
                    has_note = true;
                    if ch == b'M' {
                        stats.mines += 1;
                    } else {
                        stats.fakes += 1;
                    }
                }
                b'm' => {
                    has_note = true;
                    stats.mines += 1;
                }
                b'f' => {
                    has_note = true;
                    stats.fakes += 1;
                }
                _ => {}
            }
        }

        if notes > 0 {
            stats.total_steps += 1;
            if notes >= 2 {
                stats.jumps += 1;
            }
        }

        if has_note && notes as i32 + active >= 3 {
            stats.hands += 1;
        }

        active += new_holds;
    }

    depths.iter().all(|&d| d == 0).then_some(stats)
}

// Keep allocation and repair code out of the ordinary chart's hot state machine.
#[cold]
fn recalc_judgable_stats<const L: usize>(rows: &[[u8; L]]) -> ArrowStats {
    process_timing_rows::<L>(rows, |_| true)
}

#[inline(always)]
fn process_timing_row_no_holds<const L: usize>(
    line: &[u8; L],
    judgable: bool,
    stats: &mut ArrowStats,
) {
    if !judgable {
        for &ch in line {
            if matches!(ch, b'1' | b'L' | b'l' | b'M' | b'm' | b'F' | b'f') {
                stats.fakes += 1;
            }
        }
        return;
    }

    process_timing_row_no_holds_judgable(line, stats);
}

#[inline(always)]
fn process_timing_row_no_holds_judgable<const L: usize>(line: &[u8; L], stats: &mut ArrowStats) {
    let (mut notes, mut has_note) = (0u32, false);
    for (c, &ch) in line.iter().enumerate() {
        match ch {
            b'1' => {
                has_note = true;
                notes += 1;
                stats.total_arrows += 1;
                bump_dir(stats, c);
            }
            b'L' | b'l' => {
                has_note = true;
                notes += 1;
                stats.total_arrows += 1;
                stats.lifts += 1;
                bump_dir(stats, c);
            }
            b'M' | b'm' => {
                has_note = true;
                stats.mines += 1;
            }
            b'F' | b'f' => {
                has_note = true;
                stats.fakes += 1;
            }
            _ => {}
        }
    }

    if notes > 0 {
        stats.total_steps += 1;
        if notes >= 2 {
            stats.jumps += 1;
        }
    }
    if has_note && notes >= 3 {
        stats.hands += 1;
    }
}

struct TimingRow {
    heads: u16,
    // A row has at most L <= 16 matched tails on the compact path.
    ends: u8,
    judgable: bool,
}

fn process_timing_rows<const L: usize>(
    rows: &[[u8; L]],
    mut is_judgable: impl FnMut(usize) -> bool,
) -> ArrowStats {
    // Preserve the generic API for layouts wider than this compact mask.
    if L > 16 {
        return process_wide_rows(rows, is_judgable);
    }
    // Keep head validity, judgability, and tail counts together instead of
    // machine-word indices per lane and a second allocation for tail counts.
    let mut info: Vec<_> = (0..rows.len())
        .map(|idx| TimingRow {
            heads: 0,
            ends: 0,
            judgable: is_judgable(idx),
        })
        .collect();
    track_holds_core::<L>(rows.iter(), |start, column, end| {
        info[start].heads |= 1 << column;
        if info[start].judgable {
            info[end].ends += 1;
        }
    });
    let mut stats = ArrowStats::default();
    let mut active = 0i32;
    let mut prev_ends = 0;
    for (line, row) in rows.iter().zip(info) {
        active -= prev_ends;
        process_timing_row::<L>(
            line,
            |c| row.heads & (1 << c) != 0,
            row.judgable,
            &mut stats,
            &mut active,
        );
        // Tails stay active through their own row, even when that row is fake.
        prev_ends = i32::from(row.ends);
    }
    stats
}

fn process_wide_rows<const L: usize>(
    rows: &[[u8; L]],
    mut is_judgable: impl FnMut(usize) -> bool,
) -> ArrowStats {
    let mut ends = vec![[usize::MAX; L]; rows.len()];
    track_holds_core::<L>(rows.iter(), |start, column, end| ends[start][column] = end);
    let mut ends_per = vec![0u32; rows.len()];
    let mut stats = ArrowStats::default();
    let mut active = 0i32;
    for (idx, line) in rows.iter().enumerate() {
        if idx > 0 {
            active -= ends_per[idx - 1] as i32;
        }
        let judgable = is_judgable(idx);
        if judgable {
            for &end in &ends[idx] {
                if end != usize::MAX {
                    ends_per[end] += 1;
                }
            }
        }
        process_timing_row::<L>(
            line,
            |c| ends[idx][c] != usize::MAX,
            judgable,
            &mut stats,
            &mut active,
        );
    }
    stats
}

// This row state machine keeps cell classification and hand accounting together.
#[inline(always)]
fn process_timing_row<const L: usize>(
    line: &[u8; L],
    hold_head: impl Fn(usize) -> bool,
    judgable: bool,
    stats: &mut ArrowStats,
    active: &mut i32,
) {
    if !judgable {
        for (c, &ch) in line.iter().enumerate() {
            match ch {
                b'1' | b'L' | b'l' | b'M' | b'm' | b'F' | b'f' => stats.fakes += 1,
                b'2' | b'4' if hold_head(c) => stats.fakes += 1,
                _ => {}
            }
        }
        return;
    }

    let (mut notes, mut new_h) = (0u32, 0u32);
    let mut has_note = false;

    for (c, &ch) in line.iter().enumerate() {
        match ch {
            b'1' => {
                has_note = true;
                notes += 1;
                stats.total_arrows += 1;
                bump_dir(stats, c);
            }
            b'2' | b'4' if hold_head(c) => {
                has_note = true;
                notes += 1;
                new_h += 1;
                stats.total_arrows += 1;
                if ch == b'2' {
                    stats.holds += 1;
                } else {
                    stats.rolls += 1;
                }
                bump_dir(stats, c);
            }
            b'L' | b'l' => {
                has_note = true;
                notes += 1;
                stats.total_arrows += 1;
                stats.lifts += 1;
                bump_dir(stats, c);
            }
            b'M' | b'm' => {
                has_note = true;
                stats.mines += 1;
            }
            b'F' | b'f' => {
                has_note = true;
                stats.fakes += 1;
            }
            _ => {}
        }
    }

    if notes > 0 {
        stats.total_steps += 1;
        if notes >= 2 {
            stats.jumps += 1;
        }
    }

    if has_note && (notes as i32 + *active >= 3) {
        stats.hands += 1;
    }

    if new_h > 0 {
        *active += new_h as i32;
    }
}

// ============================================================================
// Measure Density Analysis
// ============================================================================

#[must_use]
pub fn measure_densities(data: &[u8], lanes: usize) -> Vec<usize> {
    let mut densities = Vec::with_capacity(density_capacity(data.len(), lanes));
    measure_densities_with_scratch(data, lanes, &mut densities);
    densities
}

pub(crate) const fn density_capacity(data_len: usize, lanes: usize) -> usize {
    data_len / ((lanes + 1) * 4) + 1
}

pub(crate) fn measure_densities_with_scratch<'a>(
    data: &[u8],
    lanes: usize,
    densities: &'a mut Vec<usize>,
) -> &'a [usize] {
    densities.clear();
    densities.reserve(density_capacity(data.len(), lanes));
    match lanes {
        5 => fill_densities_impl::<5>(data, densities),
        8 => fill_densities_impl::<8>(data, densities),
        10 => fill_densities_impl::<10>(data, densities),
        _ => fill_densities_impl::<4>(data, densities),
    }
    densities
}

fn fill_densities_impl<const L: usize>(data: &[u8], densities: &mut Vec<usize>) {
    // Minimization removes only all-zero rows, so it cannot change the number
    // of rows containing a tap, hold or roll head. Count those rows directly.
    let mut measure_steps = 0usize;

    let mut line_off = 0usize;
    while let Some(raw) = next_line(data, &mut line_off) {
        let line = skip_ws(raw);
        if line.is_empty() || line[0] == b'/' {
            continue;
        }

        match line[0] {
            b',' => {
                densities.push(measure_steps);
                measure_steps = 0;
            }
            b';' => {
                densities.push(measure_steps);
                return;
            }
            _ => {
                let has_step = parse_note_row::<L>(line)
                    .into_iter()
                    .fold(false, |has, b| has | is_note(b));
                measure_steps += usize::from(has_step);
            }
        }
    }

    densities.push(measure_steps);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timing::{TimingFormat, timing_data_from_chart_data};

    #[test]
    fn mixed_row_spacing() {
        let data = b"1000\n0100\n,0000\n1000\n,2000\r\n1000\n,1[2]000\n0000;1000\n";
        let mut flags = Vec::new();
        visit_measure_spacing(data, 4, |flag| {
            flags.push(flag);
            Ok::<_, ()>(())
        })
        .expect("collect flags");
        assert_eq!(flags, [true, false, true, false]);
    }

    #[test]
    fn inline_measure_delimiters_preserve_rows_and_timing() {
        let inline = b"1000\n0000,0100\n0000,0010; // , ignored\n";
        let lines = b"1000\n0000\n,\n0100\n0000\n,\n0010\n;\n";
        assert_eq!(
            minimize_chart_count_rows(inline, 4),
            minimize_chart_count_rows(lines, 4)
        );
        assert_eq!(
            minimize_chart_and_count_with_lanes(inline, 4),
            minimize_chart_and_count_with_lanes(lines, 4)
        );
        assert_eq!(
            minimize_chart_for_hash(inline, 4),
            minimize_chart_for_hash(lines, 4)
        );
        assert_eq!(chart_last_beat(inline, 4), 8.0);
        assert_eq!(measure_densities(inline, 4), vec![1, 1, 1]);
        assert_eq!(
            measure_equally_spaced(inline, 4),
            measure_equally_spaced(lines, 4)
        );
        let comments = b"1000 // ,; ignored\n,\n0100;";
        assert_eq!(
            minimize_chart_count_rows(comments, 4),
            minimize_chart_count_rows(b"1000\n,\n0100\n;", 4)
        );
    }

    #[test]
    fn lone_slashes_keep_rows_and_delimiters() {
        let slashes = b"1000/\n0/00,0010\n;";
        assert_eq!(
            minimize_chart_count_rows(slashes, 4),
            minimize_chart_count_rows(b"1000/\n0/00\n,\n0010\n;", 4)
        );
        assert_eq!(measure_densities(slashes, 4), vec![1, 1]);
    }

    #[test]
    fn streamed_text_repairs_taps_inside_holds() {
        // The tap blocks the open head, so the head is not a hold or an arrow.
        let expected = |down: u32, left: u32| ArrowStats {
            total_arrows: 2,
            left,
            down,
            total_steps: 2,
            ..Default::default()
        };
        let timing = timing(None);
        let four = b"2000\n1000\n3000\n0100\n";
        assert_eq!(
            compute_timing_aware_stats_with_row_to_beat(four, 4, &timing, &[]),
            expected(1, 1)
        );
        let eight = b"00000200\n00000100\n00000300\n00000100\n";
        assert_eq!(
            compute_timing_aware_stats_with_row_to_beat(eight, 8, &timing, &[]),
            expected(2, 0)
        );
    }

    #[test]
    fn raw_chart_notes_remain_compact() {
        assert_eq!(std::mem::size_of::<RawChartNote>(), 12);
    }

    #[test]
    fn invalid_hold_heads_are_removed() {
        let data = b"2000\n1000\n0200\n0300\n0040\n0001\n;";
        let mut scratch = ChartNotesScratch::default();
        minimize_chart_count_rows_notes(data, 4, &mut scratch);
        assert_eq!(
            scratch.drain().collect::<Vec<_>>(),
            vec![
                ParsedChartNote {
                    player: 0,
                    row_index: 1,
                    column: 0,
                    note_type: ChartNoteType::Tap,
                    tail_row_index: None,
                    keysound_index: None,
                },
                ParsedChartNote {
                    player: 0,
                    row_index: 2,
                    column: 1,
                    note_type: ChartNoteType::Hold,
                    tail_row_index: Some(3),
                    keysound_index: None,
                },
                ParsedChartNote {
                    player: 0,
                    row_index: 5,
                    column: 3,
                    note_type: ChartNoteType::Tap,
                    tail_row_index: None,
                    keysound_index: None,
                },
            ]
        );
    }

    #[test]
    fn tap_mask_counts_match_bit_counts() {
        for mask in 0u8..=u8::MAX {
            let counts = u32::from(TAP_MASK_COUNTS[mask as usize]);
            assert_eq!(counts & 0x0f, mask.count_ones());
            assert_eq!((counts >> 4) & 0x03, (mask & 0b0001_0001).count_ones());
            assert_eq!((counts >> 6) & 0x03, (mask & 0b0010_0010).count_ones());
            assert_eq!((counts >> 8) & 0x03, (mask & 0b0100_0100).count_ones());
            assert_eq!((counts >> 10) & 0x03, (mask & 0b1000_1000).count_ones());
        }
    }

    #[test]
    #[allow(clippy::naive_bytecount)] // Scalar oracle for the vectorized implementation.
    fn chunked_byte_count_matches_scalar() {
        let data: Vec<_> = (0u8..=u8::MAX).cycle().take(1027).collect();
        for needle in 0u8..=u8::MAX {
            assert_eq!(
                count_byte(&data, needle),
                data.iter().filter(|&&byte| byte == needle).count()
            );
        }
    }

    fn timing(fakes: Option<&str>) -> TimingData {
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
            fakes,
            "",
            TimingFormat::Ssc,
            true,
        )
    }

    fn stats_from_typed(data: &[u8], timing: &TimingData) -> ArrowStats {
        let (_, _, _, rows, beats, _) = minimize_rows_typed::<4>(data);
        compute_timing_aware_stats_from_rows_with_row_to_beat::<4>(&rows, timing, &beats)
    }

    fn generated_chart<const L: usize>() -> Vec<u8> {
        let mut data = Vec::new();
        for measure in 0..48 {
            let rows = [4, 6, 8, 12, 16][measure % 5];
            for row in 0..rows {
                let mut line = [b'0'; L];
                if row % 4 == 0 {
                    line[(measure + row) % L] = b'1';
                }
                if measure % 11 == 0 && row == 1 {
                    line[(measure + 1) % L] = b'2';
                }
                if measure % 13 == 0 && row + 2 == rows {
                    line[(measure + 1) % L] = b'3';
                }
                if measure % 7 == 0 && row == 2 {
                    line[(measure + 2) % L] = b'M';
                }
                data.extend_from_slice(&line);
                data.push(b'\n');
            }
            data.extend_from_slice(if measure + 1 == 48 { b";\n" } else { b",\n" });
        }
        data
    }

    fn assert_direct_matches_typed<const L: usize>(data: &[u8]) {
        let (expected_chart, expected_stats, expected_densities, _, expected_beats, expected_last) =
            minimize_rows_typed::<L>(data);
        let (chart, stats, densities, beats, last) = minimize_chart_count_rows(data, L);
        assert_eq!(chart, expected_chart);
        assert_eq!(stats, expected_stats);
        assert_eq!(densities, expected_densities);
        assert_eq!(beats, expected_beats);
        assert_eq!(last, expected_last);

        let count_only = minimize_chart_and_count_with_lanes(data, L);
        assert_eq!(
            count_only,
            (expected_chart, expected_stats, expected_densities)
        );
    }

    // A chart of eight rows whose cells follow from `seed`. Tails mostly close open
    // heads, so that many charts have paired holds.
    fn seeded_chart<const L: usize>(mut seed: u32) -> Vec<u8> {
        let mut next = |bound: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) % bound
        };
        let mut open = [false; L];
        let mut data = Vec::new();
        for row in 0..8 {
            let mut line = [b'0'; L];
            for (cell, open) in line.iter_mut().zip(&mut open) {
                *cell = match next(24) {
                    _ if *open && (row == 7 || next(3) == 0) => b'3',
                    _ if *open => b'0',
                    0..5 => b'1',
                    5..8 if row < 7 => b"24"[next(2) as usize],
                    8 => b"MmFfK"[next(5) as usize],
                    9 if next(8) == 0 => b"LlM23"[next(5) as usize],
                    _ => b'0',
                };
                *open = matches!(cell, b'2' | b'4') || *open && *cell != b'3';
            }
            data.extend_from_slice(&line);
            data.push(b'\n');
        }
        data
    }

    fn assert_judged_stats_match_timing_pass<const L: usize>(data: &[u8]) -> bool {
        let ((text, stats, _, beats, _), is_judged) = minimize_chart_judged(data, L, None);
        let mut scratch = TypedRowsScratch::<L>::default();
        assert_eq!(minimize_rows_typed_in(data, &mut scratch).1, stats);
        assert_eq!(scratch.is_judged(), is_judged);
        if is_judged {
            let timing = timing(None);
            let judged = compute_timing_aware_stats_with_row_to_beat(&text, L, &timing, &beats);
            let text = String::from_utf8_lossy(data);
            assert_eq!(stats, judged, "{text}");
            assert_eq!(stats, recalc_phantom_stats(scratch.rows()), "{text}");
        }
        is_judged
    }

    #[test]
    fn judged_stats_match_timing_pass() {
        let count = |judged: fn(&[u8]) -> bool, chart: fn(u32) -> Vec<u8>| {
            (0..4_000).filter(|&seed| judged(&chart(seed))).count()
        };
        let judged = [
            count(
                assert_judged_stats_match_timing_pass::<4>,
                seeded_chart::<4>,
            ),
            count(
                assert_judged_stats_match_timing_pass::<5>,
                seeded_chart::<5>,
            ),
            count(
                assert_judged_stats_match_timing_pass::<8>,
                seeded_chart::<8>,
            ),
        ];
        assert!(judged.iter().all(|judged| (500..3_900).contains(judged)));
    }

    #[test]
    fn unjudged_rows_need_the_timing_pass() {
        let nested = b"2000\n".repeat(9).into_iter().chain(b"3000\n".repeat(9));
        for (data, is_judged) in [
            (b"2220\n0001\n3330\n;".to_vec(), true),
            (b"2220\n000M\n3330\n;".to_vec(), false),
            (b"2200\n000M\n3300\n;".to_vec(), true),
            (b"2000\n1000\n3000\n;".to_vec(), false),
            (b"2000\n0000\n;".to_vec(), false),
            (b"1000\nL000\n;".to_vec(), false),
            (nested.collect(), false),
        ] {
            assert_eq!(assert_judged_stats_match_timing_pass::<4>(&data), is_judged);
        }
    }

    #[test]
    fn line_endings_minimize_alike() {
        let data = seeded_chart::<4>(1).repeat(3);
        let padded = |end: &[u8]| {
            let lines = data.split_inclusive(|&byte| byte == b'\n');
            lines
                .flat_map(|line| line[..4].iter().chain(end).copied())
                .collect::<Vec<_>>()
        };
        let expected = minimize_chart_count_rows(&data, 4);
        for end in [&b"\r\n"[..], b" \n", b"\t\r\n", b"//\n", b"\n\n"] {
            let data = padded(end);
            assert_eq!(minimize_chart_count_rows(&data, 4), expected);
            let mut scratch = TypedRowsScratch::<4>::default();
            assert_eq!(minimize_rows_typed_in(&data, &mut scratch), expected);
        }
    }

    fn assert_typed_in_matches_owned<const L: usize>(data: &[u8]) {
        let (chart, stats, densities, expected_rows, beats, last) = minimize_rows_typed::<L>(data);
        let mut scratch = TypedRowsScratch::default();
        minimize_rows_typed_in(data, &mut scratch);
        let allocation = scratch.rows().as_ptr();
        let capacity = scratch.row_capacity();

        let actual = minimize_rows_typed_in(data, &mut scratch);

        assert_eq!(actual.0, chart);
        assert_eq!(actual.1, stats);
        assert_eq!(actual.2, densities);
        assert_eq!(scratch.rows(), expected_rows);
        assert_eq!(actual.3, beats);
        assert_eq!(actual.4, last);
        assert_eq!(scratch.rows().as_ptr(), allocation);
        assert_eq!(scratch.row_capacity(), capacity);

        let empty = minimize_rows_typed_in(b"", &mut scratch);
        assert_eq!(scratch.rows(), [] as [[u8; L]; 0]);
        assert_eq!(
            empty,
            (Vec::new(), ArrowStats::default(), vec![0], Vec::new(), 0.0)
        );
        assert_eq!(scratch.rows().as_ptr(), allocation);
        assert_eq!(scratch.row_capacity(), capacity);
    }

    #[test]
    fn in_place_typed_rows_match_owned_and_reuse_capacity() {
        assert_typed_in_matches_owned::<4>(&generated_chart::<4>());
        assert_typed_in_matches_owned::<8>(&generated_chart::<8>());
    }

    #[test]
    fn typed_rows_keep_measure_boundaries() {
        let data = b" 2000\r\n0000\r\n0000\r\n0000\r\n,\n0000\n3000\n1000\n0000\n,\n,\n0010\n0000\n0000\n0000\n;";
        let mut scratch = TypedRowsScratch::<4>::default();
        let (out, stats, dens, beats, last) = minimize_rows_typed_in(data, &mut scratch);
        assert_eq!(out, b"2000\n,\n0000\n3000\n1000\n0000\n,\n,\n0010\n");
        assert_eq!(
            scratch.rows(),
            &[*b"2000", *b"0000", *b"3000", *b"1000", *b"0000", *b"0010"]
        );
        assert_eq!(dens, [1, 1, 0, 1]);
        assert_eq!(beats, [0.0, 4.0, 5.0, 6.0, 7.0, 12.0]);
        assert_eq!(last, 12.0);
        assert_eq!(
            stats,
            ArrowStats {
                total_arrows: 3,
                total_steps: 3,
                left: 2,
                up: 1,
                holds: 1,
                ..Default::default()
            }
        );
    }

    #[test]
    fn typed_notes_keep_cross_measure_tails() {
        let data = b"20000000\n00000000\n,\n00000000\n30000000\n00001000\n00000000\n;";
        let mut scratch = TypedRowsScratch::<8>::default();
        let mut notes = ChartNotesScratch::default();
        let (_, _, dens, beats, last) =
            minimize_rows_typed_in_notes(data, &mut scratch, &mut notes);
        assert_eq!(dens, [1, 1]);
        assert_eq!(beats, [0.0, 4.0, 5.0, 6.0, 7.0]);
        assert_eq!(last, 6.0);
        assert_eq!(
            notes.drain().collect::<Vec<_>>(),
            [
                ParsedChartNote {
                    player: 0,
                    row_index: 0,
                    column: 0,
                    note_type: ChartNoteType::Hold,
                    tail_row_index: Some(2),
                    keysound_index: None,
                },
                ParsedChartNote {
                    player: 0,
                    row_index: 3,
                    column: 4,
                    note_type: ChartNoteType::Tap,
                    tail_row_index: None,
                    keysound_index: None,
                },
            ]
        );
    }

    #[test]
    fn output_backed_minimize_matches_typed_pipeline() {
        assert_direct_matches_typed::<4>(&generated_chart::<4>());
        assert_direct_matches_typed::<5>(&generated_chart::<5>());
        assert_direct_matches_typed::<8>(&generated_chart::<8>());
        assert_direct_matches_typed::<10>(&generated_chart::<10>());
        assert_direct_matches_typed::<4>(b"\n,\n;\n");
        assert_direct_matches_typed::<4>(b" // comment\n 1000 trailing\n0000\r\n");
    }

    #[test]
    fn hash_minimize_reduces_measures() {
        let data = b"1000
0000
0000
0000
,
0100
0000
0010
0000
;";
        assert_eq!(minimize_chart_for_hash(data, 4), b"1000\n,\n0100\n0010\n");
    }

    #[test]
    fn hash_minimize_keeps_empty_measure_separator() {
        let data = b"10000000
00000000
00000000
00000000
,
;";
        assert_eq!(minimize_chart_for_hash(data, 8), b"10000000\n,\n");
    }

    #[test]
    fn chart_last_beat_matches_full_minimize() {
        let check = |data: &[u8], lanes| {
            let (_, _, _, _, expected) = minimize_chart_count_rows(data, lanes);
            assert_eq!(chart_last_beat(data, lanes), expected);
        };
        let cases: [(&[u8], usize); 4] = [
            (
                b"1000
0000
0000
0000
,
0100
0000
0010
0000
;",
                4,
            ),
            (
                b"2000
0000
3000
0000
;",
                4,
            ),
            (
                b"10000000
00000000
00001000
00000000",
                8,
            ),
            (b",\n;\n", 4),
        ];

        for (data, lanes) in cases {
            check(data, lanes);
        }
        check(&generated_chart::<4>(), 4);
        check(&generated_chart::<5>(), 5);
        check(&generated_chart::<8>(), 8);
        check(&generated_chart::<10>(), 10);

        let mut dense = Vec::with_capacity(96 * 5 + 2);
        for row in 0..96 {
            dense.extend_from_slice(if row == 95 { b"0001\n" } else { b"0000\n" });
        }
        dense.extend_from_slice(b";\n");
        check(&dense, 4);

        // Reduction must not affect raw row positions, and nested hold state
        // persists across empty measures. Dense measures formerly spilled.
        for lanes in [4, 5, 8, 10] {
            for rows in [1, 3, 7, 64, 96, 97, 128, 192, 257, 512] {
                let mut data = Vec::new();
                for (measure, spacing) in [16, 1, 7].into_iter().enumerate() {
                    data.extend_from_slice(b"// comment\r\n\n,\n");
                    for index in 0..rows {
                        let start = data.len();
                        data.extend_from_slice(b" \t");
                        data.resize(start + 2 + lanes, b'0');
                        if index % spacing == 0 {
                            data[start + 2 + (index + measure) % lanes] =
                                b"2243301MLFKx"[(index / spacing) % 12];
                        }
                        data.extend_from_slice(b"\r\n");
                    }
                }
                check(&data, lanes);
                data.extend_from_slice(b";\n1000\n");
                check(&data, lanes);
            }
        }
    }

    #[test]
    fn measure_densities_match_full_minimize() {
        let cases: [(&[u8], usize); 2] = [
            (
                b"1000
0000
0000
0000
,
1000
0000
0010
0000
,
0000
0000
;",
                4,
            ),
            (
                b"10000000
00000000
00001000
00000000
,
00000000
00000000
;",
                8,
            ),
        ];

        for (data, lanes) in cases {
            let (_, _, expected) = minimize_chart_and_count_with_lanes(data, lanes);
            assert_eq!(measure_densities(data, lanes), expected);
        }
    }

    #[test]
    fn phantom_recalc_supports_pump_double_lanes() {
        let mut row = [b'0'; 10];
        row[9] = b'1';
        let stats = recalc_phantom_stats(&[row]);

        assert_eq!(stats.total_arrows, 1);
        assert_eq!(stats.total_steps, 1);
    }

    #[test]
    fn phantom_recalc_keeps_nested_and_blocked_heads() {
        let rows = [
            *b"2400", *b"2400", *b"3300", *b"1300", *b"3000", *b"0400", *b"0M00", *b"0300",
        ];
        // Both rolls pair with tails; the first hold is blocked by the tap,
        // and the final roll is blocked by the mine before its tail.
        assert_eq!(
            recalc_phantom_stats(&rows),
            ArrowStats {
                total_arrows: 4,
                left: 2,
                down: 2,
                total_steps: 3,
                jumps: 1,
                hands: 1,
                rolls: 2,
                holds: 1,
                mines: 1,
                ..Default::default()
            }
        );
    }

    #[test]
    fn phantom_recalc_keeps_hold_stack_limit() {
        let rows: Vec<_> = [*b"2000"; 9].into_iter().chain([*b"3000"; 8]).collect();
        assert_eq!(
            recalc_phantom_stats(&rows),
            ArrowStats {
                total_arrows: 8,
                left: 8,
                total_steps: 8,
                holds: 8,
                hands: 6,
                ..Default::default()
            }
        );
    }

    #[test]
    fn timing_stats_row_only_matches_typed_minimize() {
        let data = b"0000
1000
0000
0000
,
2000
0000
3000
0000
,
1100
0000
0011
0000
;";
        let timing = timing(None);
        assert_eq!(
            compute_timing_aware_stats(data, 4, &timing),
            stats_from_typed(data, &timing)
        );
    }

    #[test]
    fn timing_stats_no_hold_fake_rows_match_typed_minimize() {
        let data = b"1000
0000
0100
0000
,
0010
0000
0001
0000
;";
        let timing = timing(Some("4.000=4.000"));
        assert_eq!(
            compute_timing_aware_stats(data, 4, &timing),
            stats_from_typed(data, &timing)
        );
    }

    #[test]
    fn timing_stats_counts_mine_hand_with_active_holds() {
        let data = b"2220
0000
000M
0000
3330
;";
        let stats = compute_timing_aware_stats(data, 4, &timing(None));
        assert_eq!(stats.holds, 3);
        assert_eq!(stats.mines, 1);
        assert_eq!(stats.total_arrows, 3);
        assert_eq!(stats.total_steps, 1);
        assert_eq!(stats.jumps, 1);
        assert_eq!(stats.hands, 2);
    }

    #[test]
    fn timing_stats_ignores_phantom_hold_before_blocker() {
        let data = b"2000
0000
M000
0000
;";
        let stats = compute_timing_aware_stats(data, 4, &timing(None));
        assert_eq!(stats.holds, 0);
        assert_eq!(stats.total_arrows, 0);
        assert_eq!(stats.total_steps, 0);
        assert_eq!(stats.mines, 1);
        assert_eq!(stats.hands, 0);
    }

    #[test]
    fn timing_holds_keep_fake_heads_and_tail_rows() {
        let rows = [*b"2200", *b"4000", *b"3011", *b"300M", *b"0311", *b"0011"];
        let beats = [0.0, 1.0, 2.0, 3.0, 4.0, 5.0];
        for (fakes, expected) in [
            (
                "1=1",
                ArrowStats {
                    total_arrows: 8,
                    left: 1,
                    down: 1,
                    up: 3,
                    right: 3,
                    total_steps: 4,
                    jumps: 4,
                    hands: 2,
                    holds: 2,
                    mines: 1,
                    fakes: 1,
                    ..Default::default()
                },
            ),
            (
                "1=1,4=1",
                ArrowStats {
                    total_arrows: 6,
                    left: 1,
                    down: 1,
                    up: 2,
                    right: 2,
                    total_steps: 3,
                    jumps: 3,
                    hands: 1,
                    holds: 2,
                    mines: 1,
                    fakes: 3,
                    ..Default::default()
                },
            ),
        ] {
            assert_eq!(
                compute_timing_aware_stats_from_rows_with_row_to_beat(
                    &rows,
                    &timing(Some(fakes)),
                    &beats,
                ),
                expected
            );
        }
    }

    #[test]
    fn timing_holds_keep_blockers_and_stack_limit() {
        let rows = [
            *b"2400", *b"2400", *b"3300", *b"1300", *b"3000", *b"0400", *b"0M00", *b"0300",
        ];
        assert_eq!(
            compute_timing_aware_stats_from_rows_with_row_to_beat(&rows, &timing(None), &[],),
            ArrowStats {
                total_arrows: 4,
                left: 2,
                down: 2,
                total_steps: 3,
                jumps: 1,
                hands: 1,
                rolls: 2,
                holds: 1,
                mines: 1,
                ..Default::default()
            }
        );
        let rows: Vec<_> = [*b"2000"; 9].into_iter().chain([*b"3000"; 8]).collect();
        assert_eq!(
            compute_timing_aware_stats_from_rows_with_row_to_beat(&rows, &timing(None), &[],),
            ArrowStats {
                total_arrows: 8,
                left: 8,
                total_steps: 8,
                holds: 8,
                hands: 6,
                ..Default::default()
            }
        );
    }

    #[test]
    fn timing_holds_reset_for_decreasing_beats() {
        let rows = [*b"2000", *b"4000", *b"3000", *b"3110", *b"0110"];
        assert_eq!(
            compute_timing_aware_stats_from_rows_with_row_to_beat(
                &rows,
                &timing(Some("1=1")),
                &[5.0, 1.0, 4.0, 2.0, 3.0],
            ),
            ArrowStats {
                total_arrows: 5,
                left: 1,
                down: 2,
                up: 2,
                total_steps: 3,
                jumps: 2,
                hands: 1,
                holds: 1,
                fakes: 1,
                ..Default::default()
            }
        );
    }

    #[test]
    fn timing_raw_keeps_measure_beats_and_terminator() {
        let data =
            b",\n0000\n0000\n0000\n0000\n,\n//comment\n 1000\r\n0000\r\n0100\r\n0000\r\n;\n0010";
        assert_eq!(
            compute_timing_aware_stats(data, 4, &timing(Some("8=1"))),
            ArrowStats {
                total_arrows: 1,
                down: 1,
                total_steps: 1,
                fakes: 1,
                ..Default::default()
            }
        );
        for (lanes, data, expected) in [
            (
                5,
                &b"20000\n30001\n"[..],
                ArrowStats {
                    total_arrows: 2,
                    left: 2,
                    total_steps: 2,
                    holds: 1,
                    ..Default::default()
                },
            ),
            (
                10,
                &b"2000000000\n3000000001\n"[..],
                ArrowStats {
                    total_arrows: 2,
                    left: 1,
                    down: 1,
                    total_steps: 2,
                    holds: 1,
                    ..Default::default()
                },
            ),
        ] {
            assert_eq!(
                compute_timing_aware_stats(data, lanes, &timing(None)),
                expected
            );
        }
    }

    #[test]
    fn timing_text_keeps_row_filtering() {
        let data = b"\r\n,\r\n2000000000extra\r\nx\r\n3000000001\r\n;\r\n0000100000";
        assert_eq!(
            compute_timing_aware_stats_with_row_to_beat(data, 10, &timing(None), &[],),
            ArrowStats {
                total_arrows: 3,
                left: 2,
                down: 1,
                total_steps: 3,
                holds: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            compute_timing_aware_stats_with_row_to_beat(
                b"\r\n,\n;\nx",
                8,
                &timing(Some("0=4")),
                &[],
            ),
            ArrowStats::default()
        );
    }

    #[test]
    fn timing_taps_keep_all_masks() {
        for (lanes, expected) in [
            (
                4,
                ArrowStats {
                    total_arrows: 32,
                    left: 8,
                    down: 8,
                    up: 8,
                    right: 8,
                    total_steps: 15,
                    jumps: 11,
                    hands: 5,
                    ..Default::default()
                },
            ),
            (
                8,
                ArrowStats {
                    total_arrows: 1024,
                    left: 256,
                    down: 256,
                    up: 256,
                    right: 256,
                    total_steps: 255,
                    jumps: 247,
                    hands: 219,
                    ..Default::default()
                },
            ),
        ] {
            let mut data = Vec::new();
            for mask in 0..(1u16 << lanes) {
                for column in 0..lanes {
                    data.push(if mask & (1 << column) == 0 {
                        b'0'
                    } else {
                        b'1'
                    });
                }
                data.push(b'\n');
            }
            let timing = timing(None);
            assert_eq!(
                compute_timing_aware_stats_with_row_to_beat(&data, lanes, &timing, &[]),
                expected
            );
            assert_eq!(compute_no_hold_stats(&data, lanes, &timing, &[]), expected);
            if lanes == 8 {
                let rows = parse_minimized_rows::<8>(&data);
                assert_eq!(
                    compute_timing_aware_stats_no_holds_from_rows(&rows, &timing, &[]),
                    expected
                );
            } else {
                let rows = parse_minimized_rows::<4>(&data);
                assert_eq!(
                    compute_timing_aware_stats_no_holds_from_rows(&rows, &timing, &[]),
                    expected
                );
            }
        }
    }

    #[test]
    fn no_hold_text_keeps_special_cells_and_fakes() {
        let data = b"\r\n,\r\nL000000000extra\r\nx\r\nm000000001\r\n;\r\n0000f00000";
        for (fakes, expected) in [
            (
                None,
                ArrowStats {
                    total_arrows: 2,
                    left: 1,
                    down: 1,
                    total_steps: 2,
                    mines: 1,
                    fakes: 1,
                    lifts: 1,
                    ..Default::default()
                },
            ),
            (
                Some("1=1"),
                ArrowStats {
                    total_arrows: 1,
                    left: 1,
                    total_steps: 1,
                    fakes: 3,
                    lifts: 1,
                    ..Default::default()
                },
            ),
        ] {
            assert_eq!(
                compute_no_hold_stats(data, 10, &timing(fakes), &[0.0, 1.0, 2.0]),
                expected
            );
        }
        assert_eq!(
            compute_no_hold_stats(
                b"2000\nM000\n3000",
                4,
                &timing(Some("0=4")),
                &[0.0, 1.0, 2.0]
            ),
            ArrowStats {
                fakes: 1,
                ..Default::default()
            }
        );
    }

    #[test]
    fn timing_holds_support_mask_limit_and_wide_rows() {
        let timing = timing(Some("10=1"));
        assert_eq!(
            compute_timing_aware_stats_from_rows_with_row_to_beat(
                &[[b'2'; 16], [b'3'; 16], [b'1'; 16]],
                &timing,
                &[0.0, 1.0, 2.0],
            ),
            ArrowStats {
                total_arrows: 32,
                left: 8,
                down: 8,
                up: 8,
                right: 8,
                total_steps: 2,
                jumps: 2,
                hands: 2,
                holds: 16,
                ..Default::default()
            }
        );
        assert_eq!(
            compute_timing_aware_stats_from_rows_with_row_to_beat(
                &[[b'2'; 17], [b'3'; 17], [b'1'; 17]],
                &timing,
                &[0.0, 1.0, 2.0],
            ),
            ArrowStats {
                total_arrows: 34,
                left: 10,
                down: 8,
                up: 8,
                right: 8,
                total_steps: 2,
                jumps: 2,
                hands: 2,
                holds: 17,
                ..Default::default()
            }
        );
    }
}
