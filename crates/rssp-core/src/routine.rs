//! Parse composite SM/SSC note data on the native 48-row-per-beat grid.

use std::borrow::Cow;
use std::collections::BTreeMap;

const ROWS_PER_MEASURE: usize = 192;

#[derive(Clone, Copy)]
pub(crate) struct RoutineCell {
    symbol: u8,
    pub(crate) player: u8,
    pub(crate) keysound_index: Option<u32>,
}

#[doc(hidden)]
pub struct RoutineChart {
    cells: BTreeMap<(usize, usize), RoutineCell>,
    measure_shifts: Vec<[u32; 3]>,
}

impl RoutineChart {
    #[must_use]
    pub fn parse(data: &[u8], lanes: usize) -> Self {
        merge_routine(data, lanes)
    }

    pub(crate) fn cell(&self, row: usize, column: usize) -> RoutineCell {
        self.cells[&(row, column)]
    }

    pub(crate) fn measure_count(&self) -> usize {
        self.measure_shifts.len()
    }

    pub(crate) fn native_rows(&self) -> impl Iterator<Item = usize> + '_ {
        self.measure_shifts
            .iter()
            .enumerate()
            .flat_map(|(measure, shifts)| {
                let start = measure * ROWS_PER_MEASURE;
                (start..start + ROWS_PER_MEASURE).step_by(1 << shifts[0])
            })
    }

    pub(crate) fn append_measure<const L: usize>(
        &self,
        measure: usize,
        player: Option<u8>,
        rows: &mut Vec<[u8; L]>,
    ) {
        let start = measure * ROWS_PER_MEASURE;
        let cells = self.cells.range((start, 0)..(start + ROWS_PER_MEASURE, 0));
        let cells = cells.filter(|(_, cell)| player.is_none_or(|player| player == cell.player));
        let shift =
            self.measure_shifts[measure][player.map_or(0, |player| usize::from(player) + 1)];
        let first = rows.len();
        rows.resize(first + (ROWS_PER_MEASURE >> shift), [b'0'; L]);
        for (&(row, column), cell) in cells {
            rows[first + ((row - start) >> shift)][column] = cell.symbol;
        }
    }

    /// Minimized owner blocks, separated by '&'. Keep the newline at the end
    /// of each block for compatibility with the established Routine score IDs.
    #[must_use]
    pub fn minimized_participants(&self, lanes: usize) -> Vec<u8> {
        match lanes {
            8 => self.participant_bytes::<8>(),
            10 => self.participant_bytes::<10>(),
            _ => unreachable!("unsupported Routine width"),
        }
    }

    fn participant_bytes<const L: usize>(&self) -> Vec<u8> {
        let mut output = Vec::new();
        let mut rows = Vec::<[u8; L]>::new();
        for player in 0..2 {
            if player != 0 {
                output.extend_from_slice(b"&\n");
            }
            for measure in 0..self.measure_count() {
                if measure != 0 {
                    output.extend_from_slice(b",\n");
                }
                self.append_measure(measure, Some(player), &mut rows);
                for row in &rows {
                    output.extend_from_slice(row);
                    output.push(b'\n');
                }
                rows.clear();
            }
        }
        output
    }
}

/// StepMania's NoteData::MAX_NOTE_ROW, the length of a hold awaiting its tail.
const OPEN_HOLD: usize = 1 << 30;

#[derive(Clone, Copy)]
struct TapNote {
    symbol: u8,
    duration: usize,
    owner: u8,
    keysound_index: Option<u32>,
}

type Track = BTreeMap<usize, TapNote>;

fn is_head(note: &TapNote) -> bool {
    matches!(note.symbol, b'2' | b'4')
}

/// NoteData::IsHoldNoteAtRow: the head of a hold whose body covers `row`.
/// A head on `row` itself does not count, and autokeysounds are ignored.
fn hold_head_before(track: &Track, row: usize) -> Option<usize> {
    for (&head, note) in track.range(..row).rev() {
        match note.symbol {
            b'K' => continue,
            _ if is_head(note) => return (head + note.duration >= row).then_some(head),
            _ => return None,
        }
    }
    None
}

/// NoteData::AddHoldNote: absorb overlapping or adjacent holds, then clear the
/// covered rows, including a note sitting on the tail.
fn add_hold(track: &mut Track, mut start: usize, mut end: usize, mut note: TapNote) {
    let mut covered: Vec<usize> = track.range(start..end).map(|(&row, _)| row).collect();
    if let Some((&row, prev)) = track.range(..start).next_back()
        && is_head(prev)
        && row + prev.duration + 1 > start
    {
        covered.push(row);
    }
    if let Some((&row, next)) = track.range(end..).next()
        && is_head(next)
        && row == end
    {
        covered.push(row);
    }
    for row in &covered {
        let other = track[row];
        if is_head(&other) {
            start = start.min(*row);
            end = end.max(row + other.duration);
        }
    }
    for row in covered {
        track.remove(&row);
    }
    track.remove(&end);
    note.duration = end - start;
    track.insert(start, note);
}

/// StepMania's BeatToNoteRow, rounding the float beat with lrint.
fn note_row(measure: usize, line: usize, lines: usize) -> usize {
    let beat = (measure as f32 + line as f32 / lines as f32) * 4.0;
    (beat * 48.0).round_ties_even() as usize
}

fn trim_line(mut line: &[u8]) -> &[u8] {
    while let [b'\r' | b'\n' | b'\t' | b' ', rest @ ..] = line {
        line = rest;
    }
    while let [rest @ .., b'\r' | b'\n' | b'\t' | b' '] = line {
        line = rest;
    }
    line
}

/// NoteDataUtil's LoadFromSMNoteDataStringWithPlayer for one participant.
/// Returns the tracks and the number of measures read.
fn load_participant(part: &[u8], width: usize, owner: u8) -> (Vec<Track>, usize) {
    let mut tracks = vec![Track::new(); width];
    // Empty measures are skipped without advancing the measure index.
    let mut measure_count = 0;
    for (measure, body) in part
        .split(|&b| b == b',')
        .filter(|m| !m.is_empty())
        .enumerate()
    {
        measure_count = measure + 1;
        let lines = body
            .split(|&b| b == b'\n')
            .map(trim_line)
            .filter(|line| !line.is_empty());
        // The authored row grid needs the line count before reading its notes.
        let line_count = lines.clone().count();
        for (index, line) in lines.enumerate() {
            let row = note_row(measure, index, line_count);
            for (track, (symbol, keysound_index)) in
                tracks.iter_mut().zip(crate::parse::note_cells(line))
            {
                let duration = match symbol {
                    b'1' | b'M' | b'K' | b'L' | b'F' => 0,
                    b'2' | b'4' => OPEN_HOLD,
                    b'3' => {
                        // An unmatched tail is ignored.
                        if let Some(head) = hold_head_before(track, row) {
                            track.get_mut(&head).unwrap().duration = row - head;
                        }
                        continue;
                    }
                    _ => continue,
                };
                track.insert(
                    row,
                    TapNote {
                        symbol,
                        duration,
                        owner,
                        keysound_index,
                    },
                );
            }
        }
    }
    // A hold that never found its tail is dropped.
    for track in &mut tracks {
        track.retain(|_, note| note.duration != OPEN_HOLD);
    }
    (tracks, measure_count)
}

/// Resolve overlaps as NoteDataUtil::CombineCompositeNoteData does, so a
/// partner collision never rejects the chart: the second participant replaces
/// a note on the same row and column, notes inside an earlier hold are skipped,
/// and a hold absorbs what it covers. Only the first two participants are read.
fn merge_routine(data: &[u8], width: usize) -> RoutineChart {
    // The added final LF only changes raw measure counts after empty/trailing separators.
    let clean: Cow<'_, [u8]> = if matches!(data.last(), Some(&last) if !matches!(last, b',' | b'&'))
        && crate::scan::find_any(data, *b"/").is_none()
    {
        Cow::Borrowed(data)
    } else {
        // Remove comments before splitting: '&' in a comment is not a participant.
        Cow::Owned(
            data.split(|&b| b == b'\n')
                .flat_map(|line| {
                    let end = line
                        .windows(2)
                        .position(|s| s == b"//")
                        .unwrap_or(line.len());
                    line[..end].iter().copied().chain(std::iter::once(b'\n'))
                })
                .collect(),
        )
    };
    let mut combined = vec![Track::new(); width];
    let mut measure_count = 0;
    for (owner, part) in clean.split(|&b| b == b'&').take(2).enumerate() {
        let (tracks, measures) = load_participant(part, width, owner as u8);
        measure_count = measure_count.max(measures);
        for (out, track) in combined.iter_mut().zip(tracks) {
            for (row, note) in track {
                if hold_head_before(out, row).is_some() {
                    continue;
                }
                if is_head(&note) {
                    add_hold(out, row, row + note.duration, note);
                } else {
                    out.insert(row, note);
                }
            }
        }
    }
    let mut cells = BTreeMap::new();
    for (column, track) in combined.iter().enumerate() {
        // Preserve insertion order when a note replaces an earlier hold tail.
        for (&row, note) in track {
            cells.insert(
                (row, column),
                RoutineCell {
                    symbol: note.symbol,
                    player: note.owner,
                    keysound_index: note.keysound_index,
                },
            );
            if is_head(note) {
                cells.insert(
                    (row + note.duration, column),
                    RoutineCell {
                        symbol: b'3',
                        player: note.owner,
                        keysound_index: None,
                    },
                );
            }
        }
    }
    if let Some((&(row, _), _)) = cells.last_key_value() {
        measure_count = measure_count.max(row / ROWS_PER_MEASURE + 1);
    }
    // Dropping every other zero row repeatedly gives the largest power of two
    // dividing the occupied row offsets and the measure length. Keep strides
    // for the shared grid and each participant's hash.
    let mut measure_shifts = vec![[ROWS_PER_MEASURE.trailing_zeros(); 3]; measure_count];
    for (&(row, _), cell) in &cells {
        let shift = (row % ROWS_PER_MEASURE).trailing_zeros();
        let shifts = &mut measure_shifts[row / ROWS_PER_MEASURE];
        shifts[0] = shifts[0].min(shift);
        let player = usize::from(cell.player) + 1;
        shifts[player] = shifts[player].min(shift);
    }
    RoutineChart {
        cells,
        measure_shifts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routine_merges_different_grids_and_preserves_owners() {
        let chart = merge_routine(
            b"10000000\n00000000\n&\n00000000\n00000001\n00000000\n00000000",
            8,
        );
        assert_eq!(chart.cells.get(&(0, 0)).map(|cell| cell.player), Some(0));
        assert_eq!(chart.cells.get(&(48, 7)).map(|cell| cell.player), Some(1));
        let mut rows = Vec::<[u8; 8]>::new();
        chart.append_measure(0, None, &mut rows);
        assert_eq!(rows.len(), 12);
        assert_eq!(rows[0], *b"10000000");
        assert_eq!(rows[3], *b"00000001");
        assert_eq!(rows.iter().filter(|row| **row != *b"00000000").count(), 2);
    }

    #[test]
    fn routine_skips_partner_note_inside_an_earlier_hold() {
        let chart = merge_routine(b"20000000\n30000000\n&\n00000000\n10000000", 8);
        assert_eq!(chart.cells.len(), 2);
        assert_eq!(chart.cells.get(&(0, 0)).map(|cell| cell.player), Some(0));
        assert_eq!(chart.cells.get(&(96, 0)).map(|cell| cell.player), Some(0));
        assert_eq!(
            chart.cells.get(&(0, 0)).map_or(b'0', |cell| cell.symbol),
            b'2'
        );
        assert_eq!(
            chart.cells.get(&(96, 0)).map_or(b'0', |cell| cell.symbol),
            b'3'
        );
    }

    #[test]
    fn routine_second_participant_replaces_a_same_row_note() {
        let chart = merge_routine(b"M0000000\n&\n10000000", 8);
        assert_eq!(chart.cells.len(), 1);
        assert_eq!(chart.cells.get(&(0, 0)).map(|cell| cell.player), Some(1));
        assert_eq!(
            chart.cells.get(&(0, 0)).map_or(b'0', |cell| cell.symbol),
            b'1'
        );
    }

    #[test]
    fn routine_hold_absorbs_covered_and_adjacent_partner_notes() {
        // The second hold covers the first participant's tap and the hold on its tail.
        let chart = merge_routine(
            b"00000000\n10000000\n20000000\n00000000,\n30000000\n00000000\n00000000\n00000000\n&\n20000000\n00000000\n30000000\n00000000",
            8,
        );
        assert_eq!(chart.cells.len(), 2);
        assert_eq!(chart.cells.get(&(0, 0)).map(|cell| cell.player), Some(1));
        assert_eq!(chart.cells.get(&(192, 0)).map(|cell| cell.player), Some(1));
        assert_eq!(
            chart.cells.get(&(0, 0)).map_or(b'0', |cell| cell.symbol),
            b'2'
        );
        assert_eq!(
            chart.cells.get(&(96, 0)).map_or(b'0', |cell| cell.symbol),
            b'0'
        );
        assert_eq!(
            chart.cells.get(&(192, 0)).map_or(b'0', |cell| cell.symbol),
            b'3'
        );
    }

    #[test]
    fn routine_ignores_participants_after_the_second() {
        let chart = merge_routine(b"10000000\n&\n01000000\n&\n00100000", 8);
        assert_eq!(chart.cells.len(), 2);
        assert!(!chart.cells.contains_key(&(0, 2)));
    }

    #[test]
    fn routine_rows_follow_stepmania_measures_and_rounding() {
        // Empty measures are skipped; a 128th row rounds half to even.
        let mut part = "00000000\n".repeat(128);
        part.replace_range(27..28, "1");
        let chart = merge_routine(format!(",,{part}&\n00000001").as_bytes(), 8);
        assert_eq!(chart.cells.get(&(4, 0)).map(|cell| cell.player), Some(0));
        assert_eq!(chart.cells.get(&(0, 7)).map(|cell| cell.player), Some(1));
    }

    #[test]
    fn routine_comments_do_not_create_participants() {
        let chart = merge_routine(b"10000000 // &\n&\n00000001", 8);
        assert_eq!(chart.cells.get(&(0, 7)).map(|cell| cell.player), Some(1));
    }
}
