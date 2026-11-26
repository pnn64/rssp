use crate::routine::RoutineChart;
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
        self.notes.reserve(capacity);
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
        let mut keysounds = self.keysounds.positions.iter().peekable();
        self.notes.drain(..).map(move |raw| {
            let mut note = ParsedChartNote::from(raw);
            let at = (note.row_index, note.column);
            // An annotation can be on an empty cell or a discarded hold head.
            while keysounds
                .peek()
                .is_some_and(|key| (key.row, key.column) < at)
            {
                keysounds.next();
            }
            note.keysound_index = keysounds
                .next_if(|key| (key.row, key.column) == at)
                .map(|key| key.index);
            note
        })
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

#[inline(always)]
fn tap_mask4(line: &[u8]) -> Option<u8> {
    let a = line[0].wrapping_sub(b'0');
    let b = line[1].wrapping_sub(b'0');
    let c = line[2].wrapping_sub(b'0');
    let d = line[3].wrapping_sub(b'0');
    ((a | b | c | d) <= 1).then_some(a | (b << 1) | (c << 2) | (d << 3))
}

#[inline(always)]
fn tap_mask8(line: &[u8]) -> Option<u8> {
    let lo = tap_mask4(line)?;
    let hi = tap_mask4(&line[4..])?;
    Some(lo | (hi << 4))
}

#[inline(always)]
fn byte_hits(word: u64, byte: u8) -> u64 {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let x = word ^ (u64::from(byte) * LO);
    x.wrapping_sub(LO) & !x & HI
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
fn find_byte(slice: &[u8], needle: u8) -> Option<usize> {
    let mut i = 0usize;
    let (chunks, rem) = slice.as_chunks::<8>();
    for chunk in chunks {
        let hits = byte_hits(u64::from_le_bytes(*chunk), needle);
        if hits != 0 {
            return Some(i + hits.trailing_zeros() as usize / 8);
        }
        i += 8;
    }
    for (j, &b) in rem.iter().enumerate() {
        if b == needle {
            return Some(i + j);
        }
    }
    None
}

// First newline, delimiter, or slash. Each needle's lowest SWAR hit is exact,
// so the lowest combined hit is too.
#[inline(always)]
fn find_line_stop(slice: &[u8]) -> Option<usize> {
    let (chunks, rem) = slice.as_chunks::<8>();
    for (i, chunk) in chunks.iter().enumerate() {
        let word = u64::from_le_bytes(*chunk);
        let hits = byte_hits(word, b'\n')
            | byte_hits(word, b',')
            | byte_hits(word, b';')
            | byte_hits(word, b'/');
        if hits != 0 {
            return Some(i * 8 + hits.trailing_zeros() as usize / 8);
        }
    }
    let tail = rem
        .iter()
        .position(|b| matches!(b, b'\n' | b',' | b';' | b'/'));
    tail.map(|rel| chunks.len() * 8 + rel)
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
    while let Some(rel) = find_line_stop(&rest[pos..]) {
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
                let end = find_byte(&rest[stop..], b'\n').map_or(rest.len(), |rel| stop + rel);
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

#[inline(always)]
fn count_line<const L: usize>(
    line: &[u8; L],
    stats: &mut ArrowStats,
    holds_started: &mut u32,
    ends_seen: &mut u32,
    phantom_depths: &mut [u32; L],
    has_phantom: &mut bool,
    object_depths: &mut [u32; L],
) -> RowCount {
    if let Some(row_count) = count_tap_line(line, stats, phantom_depths, has_phantom, object_depths)
    {
        return row_count;
    }

    count_line_slow(
        line,
        stats,
        holds_started,
        ends_seen,
        phantom_depths,
        has_phantom,
        object_depths,
        &mut |_, _| {},
    )
}

#[inline(always)]
fn count_line_notes<const L: usize>(
    line: &[u8; L],
    stats: &mut ArrowStats,
    holds_started: &mut u32,
    ends_seen: &mut u32,
    phantom_depths: &mut [u32; L],
    has_phantom: &mut bool,
    object_depths: &mut [u32; L],
    chart_notes: &mut ChartNotesScratch,
) -> RowCount {
    if let Some(mask) = tap_line_mask(line) {
        let row_count = count_tap_mask(mask, stats, phantom_depths, has_phantom, object_depths);
        let mut note_mask = mask;
        while note_mask != 0 {
            let column = note_mask.trailing_zeros() as usize;
            chart_notes.push_cell(column, ChartNoteCell::Tap);
            note_mask &= note_mask - 1;
        }
        chart_notes.finish_row();
        return row_count;
    }

    let row_count = count_line_slow(
        line,
        stats,
        holds_started,
        ends_seen,
        phantom_depths,
        has_phantom,
        object_depths,
        &mut |column, cell| chart_notes.push_cell(column, cell),
    );
    chart_notes.finish_row();
    row_count
}

#[inline(always)]
// The slow fallback is a byte-classification state machine.
#[allow(clippy::too_many_lines)]
fn count_line_slow<const L: usize>(
    line: &[u8; L],
    stats: &mut ArrowStats,
    holds_started: &mut u32,
    ends_seen: &mut u32,
    phantom_depths: &mut [u32; L],
    has_phantom: &mut bool,
    object_depths: &mut [u32; L],
    visit: &mut impl FnMut(usize, ChartNoteCell),
) -> RowCount {
    let (mut notes, mut new_holds, mut ends) = (0u32, 0i32, 0i32);
    let mut object = false;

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
                visit(i, ChartNoteCell::Mine);
                stats.mines += 1;
            }
            b'l' => {
                visit(i, ChartNoteCell::Lift);
                stats.lifts += 1;
            }
            b'f' => {
                visit(i, ChartNoteCell::Fake);
                stats.fakes += 1;
            }
            _ => {}
        }
    }

    *holds_started += new_holds as u32;
    *ends_seen += ends as u32;
    let active = stats.holding;

    if notes == 0 {
        stats.holding = (stats.holding - ends).max(0);
        return RowCount {
            density: false,
            object,
        };
    }

    stats.total_steps += 1;
    if notes >= 2 {
        stats.jumps += 1;
    }
    if notes as i32 + active >= 3 {
        stats.hands += 1;
    }
    stats.holding = (stats.holding + new_holds - ends).max(0);
    RowCount {
        density: true,
        object,
    }
}

#[inline(always)]
fn count_tap_line<const L: usize>(
    line: &[u8; L],
    stats: &mut ArrowStats,
    phantom_depths: &[u32; L],
    has_phantom: &mut bool,
    object_depths: &mut [u32; L],
) -> Option<RowCount> {
    let mask = tap_line_mask(line)?;
    Some(count_tap_mask(
        mask,
        stats,
        phantom_depths,
        has_phantom,
        object_depths,
    ))
}

#[inline(always)]
fn tap_line_mask<const L: usize>(line: &[u8; L]) -> Option<u8> {
    match L {
        4 => tap_mask4(line),
        8 => tap_mask8(line),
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

#[inline(always)]
fn count_tap_mask<const L: usize>(
    mask: u8,
    stats: &mut ArrowStats,
    phantom_depths: &[u32; L],
    has_phantom: &mut bool,
    object_depths: &mut [u32; L],
) -> RowCount {
    if mask == 0 {
        return RowCount {
            density: false,
            object: false,
        };
    }

    let mut active_mask = mask;
    while active_mask != 0 {
        let c = active_mask.trailing_zeros() as usize;
        object_depths[c] = 0;
        *has_phantom |= phantom_depths[c] != 0;
        active_mask &= active_mask - 1;
    }

    let holding = stats.holding;
    add_tap_counts(stats, mask, holding);
    RowCount {
        density: true,
        object: true,
    }
}

// Counts a nonempty tap-only row against `active` held arrows.
#[inline(always)]
fn add_tap_counts(stats: &mut ArrowStats, mask: u8, active: i32) {
    let counts = u32::from(TAP_MASK_COUNTS[mask as usize]);
    let notes = counts & 0x0f;
    stats.total_arrows += notes;
    stats.left += (counts >> 4) & 0x03;
    stats.down += (counts >> 6) & 0x03;
    stats.up += (counts >> 8) & 0x03;
    stats.right += (counts >> 10) & 0x03;
    stats.total_steps += 1;
    if notes >= 2 {
        stats.jumps += 1;
    }
    if notes as i32 + active >= 3 {
        stats.hands += 1;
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

fn reduce_rows<const L: usize>(m: &mut [[u8; L]]) -> usize {
    let shift = measure_reduce_shift(m);
    if shift == 0 {
        return m.len();
    }

    let step = 1usize << shift;
    let len = m.len() >> shift;
    for i in 1..len {
        m[i] = m[i * step];
    }
    len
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

#[inline(always)]
fn append_row_beats(beats: &mut Vec<f32>, midx: usize, rows: usize) {
    if rows == 0 {
        return;
    }
    let (start, step) = (midx as f32 * 4.0, 4.0 / rows as f32);
    for r in 0..rows {
        beats.push((r as f32).mul_add(step, start));
    }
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

fn finalize_measure<const L: usize, const KEEP: bool, R, N, C>(
    m: &mut Vec<[u8; L]>,
    start: usize,
    idx: usize,
    output: &mut Vec<u8>,
    densities: &mut Vec<usize>,
    on_rows: &mut R,
    on_line: &mut N,
    on_count: &mut C,
) -> usize
where
    R: FnMut(usize, usize),
    N: FnMut(&[u8; L], usize, usize, usize, bool),
    C: FnMut(&[u8; L]) -> RowCount,
{
    if start == m.len() {
        densities.push(0);
        return 0;
    }
    let rows = reduce_rows(&mut m[start..]);
    m.truncate(start + rows);
    on_rows(idx, rows);
    let mut density = 0;
    for (i, line) in m[start..].iter().enumerate() {
        let row_count = on_count(line);
        on_line(line, idx, i, rows, row_count.object);
        if row_count.density {
            density += 1;
        }
        output.extend_from_slice(line);
        output.push(b'\n');
    }
    if !KEEP {
        m.clear();
    }
    densities.push(density);
    rows
}

// Parser state machine: KEEP retains minimized measures in the typed-row output
// itself, so typed analysis needs no separate measure allocation or row copy.
fn minimize_chart_core<const L: usize, const KEEP: bool, const NOTES: bool, R, N, C>(
    data: &[u8],
    measure: &mut Vec<[u8; L]>,
    on_rows: &mut R,
    on_line: &mut N,
    on_count: &mut C,
    keysounds: &mut KeysoundPositions,
) -> (Vec<u8>, Vec<usize>)
where
    R: FnMut(usize, usize),
    N: FnMut(&[u8; L], usize, usize, usize, bool),
    C: FnMut(&[u8; L]) -> RowCount,
{
    let mut output = Vec::with_capacity(data.len());
    measure.clear();
    if !KEEP {
        measure.reserve(64);
    }
    let mut densities = Vec::with_capacity(data.len() / ((L + 1) * 4) + 1);
    let (mut midx, mut done) = (0usize, false);
    let mut start = 0;

    let mut line_off = 0usize;
    while let Some(raw) = next_line(data, &mut line_off) {
        let line = skip_ws(raw);
        if line.is_empty() || line[0] == b'/' {
            continue;
        }

        match line[0] {
            b',' | b';' => {
                let source_rows = measure.len() - start;
                let kept_rows = finalize_measure::<L, KEEP, _, _, _>(
                    measure,
                    start,
                    midx,
                    &mut output,
                    &mut densities,
                    on_rows,
                    on_line,
                    on_count,
                );
                if NOTES {
                    keysounds.finish_measure(source_rows, kept_rows);
                }
                if line[0] == b';' {
                    done = true;
                    break;
                }
                output.extend_from_slice(b",\n");
                start = measure.len();
                midx += 1;
            }
            _ => {
                let row = if NOTES {
                    keysounds.parse_row(line, measure.len() - start)
                } else {
                    parse_note_row(line)
                };
                measure.push(row);
            }
        }
    }

    if !done {
        let source_rows = measure.len() - start;
        let kept_rows = finalize_measure::<L, KEEP, _, _, _>(
            measure,
            start,
            midx,
            &mut output,
            &mut densities,
            on_rows,
            on_line,
            on_count,
        );
        if NOTES {
            keysounds.finish_measure(source_rows, kept_rows);
        }
    }

    (output, densities)
}

fn process_chart<const L: usize, R, N>(
    data: &[u8],
    on_rows: &mut R,
    on_line: &mut N,
) -> (Vec<u8>, ArrowStats, Vec<usize>)
where
    R: FnMut(usize, usize),
    N: FnMut(&[u8; L], usize, usize, usize, bool),
{
    let mut measure = Vec::with_capacity(64);
    process_chart_in(data, &mut measure, on_rows, on_line)
}

fn process_chart_in<const L: usize, R, N>(
    data: &[u8],
    measure: &mut Vec<[u8; L]>,
    on_rows: &mut R,
    on_line: &mut N,
) -> (Vec<u8>, ArrowStats, Vec<usize>)
where
    R: FnMut(usize, usize),
    N: FnMut(&[u8; L], usize, usize, usize, bool),
{
    let mut chart_notes = ChartNotesScratch::default();
    process_chart_in_impl::<L, false, false, _, _>(
        ChartRows::Text(data),
        measure,
        on_rows,
        on_line,
        &mut chart_notes,
    )
}

#[derive(Clone, Copy)]
enum ChartRows<'a> {
    Text(&'a [u8]),
    Routine(&'a RoutineChart),
}

fn minimize_routine_core<const L: usize, const KEEP: bool, R, N, C>(
    chart: &RoutineChart,
    rows: &mut Vec<[u8; L]>,
    on_rows: &mut R,
    on_line: &mut N,
    on_count: &mut C,
) -> (Vec<u8>, Vec<usize>)
where
    R: FnMut(usize, usize),
    N: FnMut(&[u8; L], usize, usize, usize, bool),
    C: FnMut(&[u8; L]) -> RowCount,
{
    let mut output = Vec::new();
    let mut densities = Vec::with_capacity(chart.measure_count().max(1));
    rows.clear();
    for measure in 0..chart.measure_count() {
        if measure != 0 {
            output.extend_from_slice(b",\n");
        }
        let start = rows.len();
        chart.append_measure(measure, None, rows);
        finalize_measure::<L, KEEP, _, _, _>(
            rows,
            start,
            measure,
            &mut output,
            &mut densities,
            on_rows,
            on_line,
            on_count,
        );
    }
    if densities.is_empty() {
        densities.push(0);
    }
    (output, densities)
}

fn process_chart_in_impl<const L: usize, const NOTES: bool, const KEEP: bool, R, N>(
    input: ChartRows<'_>,
    measure: &mut Vec<[u8; L]>,
    on_rows: &mut R,
    on_line: &mut N,
    chart_notes: &mut ChartNotesScratch,
) -> (Vec<u8>, ArrowStats, Vec<usize>)
where
    R: FnMut(usize, usize),
    N: FnMut(&[u8; L], usize, usize, usize, bool),
{
    let mut stats = ArrowStats::default();
    let (mut holds, mut ends) = (0u32, 0u32);
    let mut phantom_depths = [0u32; L];
    let mut object_depths = [0u32; L];
    let mut has_phantom = false;
    let mut keysounds = std::mem::take(&mut chart_notes.keysounds);
    let mut count = |line: &[u8; L]| {
        if NOTES {
            count_line_notes(
                line,
                &mut stats,
                &mut holds,
                &mut ends,
                &mut phantom_depths,
                &mut has_phantom,
                &mut object_depths,
                chart_notes,
            )
        } else {
            count_line(
                line,
                &mut stats,
                &mut holds,
                &mut ends,
                &mut phantom_depths,
                &mut has_phantom,
                &mut object_depths,
            )
        }
    };
    let (output, densities) = match input {
        ChartRows::Text(data) => minimize_chart_core::<L, KEEP, NOTES, _, _, _>(
            data,
            measure,
            on_rows,
            on_line,
            &mut count,
            &mut keysounds,
        ),
        ChartRows::Routine(chart) => {
            minimize_routine_core::<L, KEEP, _, _, _>(chart, measure, on_rows, on_line, &mut count)
        }
    };
    has_phantom |= phantom_depths.iter().any(|&d| d != 0);

    // Fix phantom holds
    if holds > 0 && (holds != ends || has_phantom) {
        let step_count = stats.total_steps;
        stats = if KEEP {
            recalc_phantom_stats(measure)
        } else {
            recalc_phantom_stats(&parse_minimized_rows::<L>(&output))
        };
        stats.total_steps = step_count;
    }

    if NOTES {
        chart_notes.keysounds = keysounds;
        chart_notes.finish();
    }

    (output, stats, densities)
}

#[must_use]
pub fn minimize_chart_and_count_with_lanes(
    data: &[u8],
    lanes: usize,
) -> (Vec<u8>, ArrowStats, Vec<usize>) {
    let (chart, stats, densities, _, _) = match lanes {
        5 => minimize_rows_direct::<5, false>(data),
        8 => minimize_rows_direct::<8, false>(data),
        10 => minimize_rows_direct::<10, false>(data),
        _ => minimize_rows_direct::<4, false>(data),
    };
    (chart, stats, densities)
}

#[must_use]
pub fn minimize_chart_count_rows(
    data: &[u8],
    lanes: usize,
) -> (Vec<u8>, ArrowStats, Vec<usize>, Vec<f32>, f64) {
    match lanes {
        5 => minimize_rows_direct::<5, true>(data),
        8 => minimize_rows_direct::<8, true>(data),
        10 => minimize_rows_direct::<10, true>(data),
        _ => minimize_rows_direct::<4, true>(data),
    }
}

/// Minimizes chart data and emits resolved note events without materializing rows.
pub fn minimize_chart_count_rows_notes(
    data: &[u8],
    lanes: usize,
    chart_notes: &mut ChartNotesScratch,
) -> (Vec<u8>, ArrowStats, Vec<usize>, Vec<f32>, f64) {
    match lanes {
        5 => minimize_rows_direct_notes::<5, true>(data, chart_notes),
        8 => minimize_rows_direct_notes::<8, true>(data, chart_notes),
        10 => minimize_rows_direct_notes::<10, true>(data, chart_notes),
        _ => minimize_rows_direct_notes::<4, true>(data, chart_notes),
    }
}

fn reduce_output_measure<const L: usize>(output: &mut Vec<u8>, start: usize, rows: usize) -> usize {
    let stride = L + 1;
    let mut shift = 0usize;
    let mut step = 2usize;
    for _ in 0..rows.trailing_zeros() {
        let mut row = step / 2;
        while row < rows {
            let offset = start + row * stride;
            if output[offset..offset + L] != [b'0'; L] {
                return compact_output_rows::<L>(output, start, rows, shift);
            }
            row += step;
        }
        shift += 1;
        step <<= 1;
    }
    compact_output_rows::<L>(output, start, rows, shift)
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
    for row in 1..len {
        let src = start + row * step * stride;
        let dst = start + row * stride;
        output.copy_within(src..src + stride, dst);
    }
    output.truncate(start + len * stride);
    len
}

// Parser state machine: rows are written directly into their retained output
// buffer, then compacted in place when each measure ends.
fn minimize_rows_direct<const L: usize, const BEATS: bool>(
    data: &[u8],
) -> (Vec<u8>, ArrowStats, Vec<usize>, Vec<f32>, f64) {
    let mut chart_notes = ChartNotesScratch::default();
    minimize_rows_direct_impl::<L, BEATS, false>(data, &mut chart_notes)
}

fn minimize_rows_direct_notes<const L: usize, const BEATS: bool>(
    data: &[u8],
    chart_notes: &mut ChartNotesScratch,
) -> (Vec<u8>, ArrowStats, Vec<usize>, Vec<f32>, f64) {
    chart_notes.begin(L, data.len() / (L + 1));
    minimize_rows_direct_impl::<L, BEATS, true>(data, chart_notes)
}

// The row minimizer is a state machine that shares one pass and output buffer.
#[allow(clippy::too_many_lines)]
fn minimize_rows_direct_impl<const L: usize, const BEATS: bool, const NOTES: bool>(
    data: &[u8],
    chart_notes: &mut ChartNotesScratch,
) -> (Vec<u8>, ArrowStats, Vec<usize>, Vec<f32>, f64) {
    let mut output = Vec::with_capacity(data.len());
    let mut densities = Vec::with_capacity(data.len() / ((L + 1) * 4) + 1);
    let mut beats = if BEATS {
        Vec::with_capacity(data.len() / (L + 1))
    } else {
        Vec::new()
    };
    let mut stats = ArrowStats::default();
    let (mut holds, mut ends) = (0u32, 0u32);
    let mut phantom_depths = [0u32; L];
    let mut object_depths = [0u32; L];
    let mut has_phantom = false;
    let (mut last_m, mut last_r, mut last_rows) = (None, 0, 0);
    let (mut midx, mut measure_rows, mut done) = (0usize, 0usize, false);
    let mut measure_start = 0usize;
    let mut keysounds = std::mem::take(&mut chart_notes.keysounds);

    {
        let mut finish_measure =
            |output: &mut Vec<u8>,
             measure_start: usize,
             source_rows: usize,
             measure: usize,
             keysounds: &mut KeysoundPositions| {
                if source_rows == 0 {
                    densities.push(0);
                    return;
                }
                let rows = reduce_output_measure::<L>(output, measure_start, source_rows);
                if NOTES {
                    keysounds.finish_measure(source_rows, rows);
                }
                if BEATS {
                    append_row_beats(&mut beats, measure, rows);
                }
                let mut density = 0usize;
                for row in 0..rows {
                    let offset = measure_start + row * (L + 1);
                    // The parser appends exactly L note bytes followed by one newline.
                    let line: &[u8; L] = output[offset..offset + L]
                        .try_into()
                        .expect("minimized row width should match its lane count");
                    let count = if NOTES {
                        count_line_notes(
                            line,
                            &mut stats,
                            &mut holds,
                            &mut ends,
                            &mut phantom_depths,
                            &mut has_phantom,
                            &mut object_depths,
                            chart_notes,
                        )
                    } else {
                        count_line(
                            line,
                            &mut stats,
                            &mut holds,
                            &mut ends,
                            &mut phantom_depths,
                            &mut has_phantom,
                            &mut object_depths,
                        )
                    };
                    density += usize::from(count.density);
                    if count.object {
                        (last_m, last_r, last_rows) = (Some(measure), row, rows);
                    }
                }
                densities.push(density);
            };

        let mut line_off = 0usize;
        while let Some(raw) = next_line(data, &mut line_off) {
            let line = skip_ws(raw);
            if line.is_empty() || line[0] == b'/' {
                continue;
            }
            match line[0] {
                b',' | b';' => {
                    finish_measure(
                        &mut output,
                        measure_start,
                        measure_rows,
                        midx,
                        &mut keysounds,
                    );
                    if line[0] == b';' {
                        done = true;
                        break;
                    }
                    output.extend_from_slice(b",\n");
                    midx += 1;
                    measure_rows = 0;
                    measure_start = output.len();
                }
                _ => {
                    let row: [u8; L] = if NOTES {
                        keysounds.parse_row(line, measure_rows)
                    } else {
                        parse_note_row(line)
                    };
                    output.extend_from_slice(&row);
                    output.push(b'\n');
                    measure_rows += 1;
                }
            }
        }
        if !done {
            finish_measure(
                &mut output,
                measure_start,
                measure_rows,
                midx,
                &mut keysounds,
            );
        }
    }

    has_phantom |= phantom_depths.iter().any(|&depth| depth != 0);
    if holds > 0 && (holds != ends || has_phantom) {
        let rows = parse_minimized_rows::<L>(&output);
        let step_count = stats.total_steps;
        stats = recalc_phantom_stats(&rows);
        stats.total_steps = step_count;
    }

    if NOTES {
        chart_notes.keysounds = keysounds;
        chart_notes.finish();
    }

    let last = calc_last_beat(last_m, last_r, last_rows);
    (output, stats, densities, beats, last)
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
}

impl<const L: usize> TypedRowsScratch<L> {
    /// Minimized typed rows from the latest call.
    #[must_use]
    pub fn rows(&self) -> &[[u8; L]] {
        &self.rows
    }

    /// Clears prior rows while retaining their allocation.
    pub fn clear(&mut self) {
        self.rows.clear();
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
) -> (Vec<u8>, ArrowStats, Vec<usize>, Vec<f32>, f64) {
    let mut chart_notes = ChartNotesScratch::default();
    minimize_rows_typed_in_impl::<L, false>(ChartRows::Text(data), scratch, &mut chart_notes)
}

/// Minimizes typed rows and emits resolved note events while reusing storage.
pub fn minimize_rows_typed_in_notes<const L: usize>(
    data: &[u8],
    scratch: &mut TypedRowsScratch<L>,
    chart_notes: &mut ChartNotesScratch,
) -> (Vec<u8>, ArrowStats, Vec<usize>, Vec<f32>, f64) {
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
) -> (Vec<u8>, ArrowStats, Vec<usize>, Vec<f32>, f64) {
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

pub(crate) fn minimize_routine(
    data: &[u8],
    lanes: usize,
) -> (Vec<u8>, ArrowStats, Vec<usize>, Vec<f32>, f64) {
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
) -> (Vec<u8>, ArrowStats, Vec<usize>, Vec<f32>, f64) {
    let capacity = match input {
        ChartRows::Text(data) => data.len() / (L + 1),
        ChartRows::Routine(chart) => chart.measure_count() * 3,
    };
    scratch.clear();
    let TypedRowsScratch { rows } = scratch;
    rows.reserve(capacity);
    let mut beats = Vec::with_capacity(capacity);
    let (mut last_m, mut last_r, mut last_rows) = (None, 0, 0);

    let mut on_rows = |m, r| append_row_beats(&mut beats, m, r);
    let mut on_line = |_: &[u8; L], m, r, row_count, has_object| {
        if has_object {
            (last_m, last_r, last_rows) = (Some(m), r, row_count);
        }
    };

    let (out, stats, dens) = process_chart_in_impl::<L, NOTES, true, _, _>(
        input,
        rows,
        &mut on_rows,
        &mut on_line,
        chart_notes,
    );
    let last = calc_last_beat(last_m, last_r, last_rows);
    (out, stats, dens, beats, last)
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
    let mut beats = Vec::with_capacity(data.len() / 5);
    let mut rows = Vec::with_capacity(beats.capacity());
    let mut bits = Vec::with_capacity(beats.capacity());
    let (mut last_m, mut last_r, mut last_rows) = (None, 0, 0);

    let mut on_rows = |m, r| append_row_beats(&mut beats, m, r);
    let mut on_line = |line: &[u8; 4], m, r, row_count, has_object| {
        rows.push(*line);
        let mask = u8::from(is_note(line[0]))
            | (u8::from(is_note(line[1])) << 1)
            | (u8::from(is_note(line[2])) << 2)
            | (u8::from(is_note(line[3])) << 3);
        bits.push(mask);
        if has_object {
            (last_m, last_r, last_rows) = (Some(m), r, row_count);
        }
    };

    let (out, stats, dens) = process_chart::<4, _, _>(data, &mut on_rows, &mut on_line);
    let last = calc_last_beat(last_m, last_r, last_rows);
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
            output.extend_from_slice(line);
            output.push(b'\n');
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
    let mut measure = Vec::with_capacity(64);
    for_each_minimized_measure_in(data, &mut measure, &mut on_measure);
}

pub(crate) fn for_each_minimized_measure_in<const L: usize, F>(
    data: &[u8],
    measure: &mut Vec<[u8; L]>,
    mut on_measure: F,
) where
    F: FnMut(usize, &[[u8; L]], bool),
{
    measure.clear();
    measure.reserve(64);
    let (mut measure_idx, mut done) = (0usize, false);

    let mut line_off = 0usize;
    while let Some(raw) = next_line(data, &mut line_off) {
        let line = skip_ws(raw);
        if line.is_empty() || line[0] == b'/' {
            continue;
        }

        match line[0] {
            b',' => {
                minimize_measure(measure);
                on_measure(measure_idx, measure.as_slice(), true);
                measure.clear();
                measure_idx += 1;
            }
            b';' => {
                minimize_measure(measure);
                on_measure(measure_idx, measure.as_slice(), false);
                done = true;
                break;
            }
            _ => measure.push(parse_note_row(line)),
        }
    }

    if !done {
        minimize_measure(measure);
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

fn visit_spacing_impl<const L: usize, E, F>(data: &[u8], mut visit: F) -> Result<(), E>
where
    F: FnMut(bool) -> Result<(), E>,
{
    let (mut spaced, mut done) = (true, false);
    let mut line_off = 0usize;
    while let Some(raw) = next_line(data, &mut line_off) {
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
                add_tap_counts(&mut stats, mask, active);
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
