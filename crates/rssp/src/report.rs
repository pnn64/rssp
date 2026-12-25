use rssp_core::scan::find_any;
use std::fmt::{self, Write as _};
use std::io::{self, Write};
use std::mem::MaybeUninit;
use std::sync::Arc;
use std::time::Duration;

use crate::bpm::{actual_bpm_range_raw_f32, normalize_float_digits, resolve_display_bpm_bounds};
use crate::math::{
    round_dp, round_sig_figs_6, round_sig_figs_itg, round_ties_even_f64_small, roundtrip_bpm_itg,
};
use crate::patterns::{CustomPatternSummary, PatternCounts, PatternVariant};
use crate::stats::{
    ArrowStats, RADAR_CATEGORY_COUNT, StreamCounts, visit_measure_spacing, visit_stream_sequences,
};
use crate::step_parity::{RowAnnotation, TechCounts};
use crate::timing::{
    SpeedUnit, TimingFormat, TimingSegments, beat_to_note_row, format_bpm_segments_f32_like_itg,
    normalize_scrolls_like_itg, normalize_speeds_like_itg, note_row_to_beat, steps_timing_allowed,
    write_native_bpms,
};

#[inline(always)]
fn compute_stream_percentages(
    total_streams: u32,
    total_breaks: u32,
    total_measures: usize,
) -> (f64, f64, f64) {
    let adj_stream_percent = if total_streams + total_breaks > 0 {
        (f64::from(total_streams) / f64::from(total_streams + total_breaks)) * 100.0
    } else {
        0.0
    };

    let stream_percent = if total_measures > 0 {
        (f64::from(total_streams) / total_measures as f64) * 100.0
    } else {
        0.0
    };

    let break_percent = 100.0 - adj_stream_percent;

    (
        round_dp(stream_percent, 2),
        round_dp(adj_stream_percent, 2),
        round_dp(break_percent, 2),
    )
}

#[inline(always)]
#[allow(clippy::cast_possible_truncation)] // ITG serializes timing values through f32.
fn timing_fixed_6(value: f64) -> f64 {
    let value = f64::from(value as f32);
    if !value.is_finite() || value.abs() >= 8_388_608.0 {
        return value;
    }
    round_ties_even_f64_small(value * 1_000_000.0) / 1_000_000.0
}

#[derive(Clone, Copy)]
struct BoxParts {
    lr: u32,
    ud: u32,
    ld: u32,
    lu: u32,
    rd: u32,
    ru: u32,
}

#[inline(always)]
const fn compute_box_parts(patterns: &PatternCounts) -> BoxParts {
    BoxParts {
        lr: patterns[PatternVariant::BoxLR as usize],
        ud: patterns[PatternVariant::BoxUD as usize],
        ld: patterns[PatternVariant::BoxCornerLD as usize],
        lu: patterns[PatternVariant::BoxCornerLU as usize],
        rd: patterns[PatternVariant::BoxCornerRD as usize],
        ru: patterns[PatternVariant::BoxCornerRU as usize],
    }
}

#[derive(Clone, Copy)]
struct StairParts {
    left: u32,
    right: u32,
    left_inv: u32,
    right_inv: u32,
}

#[inline(always)]
const fn compute_stair_parts(
    patterns: &PatternCounts,
    left: PatternVariant,
    right: PatternVariant,
    left_inv: PatternVariant,
    right_inv: PatternVariant,
) -> StairParts {
    StairParts {
        left: patterns[left as usize],
        right: patterns[right as usize],
        left_inv: patterns[left_inv as usize],
        right_inv: patterns[right_inv as usize],
    }
}

#[derive(Clone, Copy)]
struct SweepParts {
    left: u32,
    right: u32,
    left_inv: u32,
    right_inv: u32,
}

#[inline(always)]
const fn compute_sweep_parts(
    patterns: &PatternCounts,
    left: PatternVariant,
    right: PatternVariant,
    left_inv: PatternVariant,
    right_inv: PatternVariant,
) -> SweepParts {
    SweepParts {
        left: patterns[left as usize],
        right: patterns[right as usize],
        left_inv: patterns[left_inv as usize],
        right_inv: patterns[right_inv as usize],
    }
}

#[derive(Clone, Copy)]
struct TowerParts {
    lr: u32,
    ud: u32,
    ld: u32,
    lu: u32,
    rd: u32,
    ru: u32,
}

#[inline(always)]
const fn compute_tower_parts(patterns: &PatternCounts) -> TowerParts {
    TowerParts {
        lr: patterns[PatternVariant::TowerLR as usize],
        ud: patterns[PatternVariant::TowerUD as usize],
        ld: patterns[PatternVariant::TowerCornerLD as usize],
        lu: patterns[PatternVariant::TowerCornerLU as usize],
        rd: patterns[PatternVariant::TowerCornerRD as usize],
        ru: patterns[PatternVariant::TowerCornerRU as usize],
    }
}

#[derive(Clone, Copy)]
struct TriangleParts {
    ldl: u32,
    lul: u32,
    rdr: u32,
    rur: u32,
}

#[inline(always)]
const fn compute_triangle_parts(patterns: &PatternCounts) -> TriangleParts {
    TriangleParts {
        ldl: patterns[PatternVariant::TriangleLDL as usize],
        lul: patterns[PatternVariant::TriangleLUL as usize],
        rdr: patterns[PatternVariant::TriangleRDR as usize],
        rur: patterns[PatternVariant::TriangleRUR as usize],
    }
}

#[derive(Clone, Copy)]
struct SimpleQuadParts {
    a: u32,
    b: u32,
    c: u32,
    d: u32,
}

#[inline(always)]
const fn compute_simple_quad_parts(
    patterns: &PatternCounts,
    a: PatternVariant,
    b: PatternVariant,
    c: PatternVariant,
    d: PatternVariant,
) -> SimpleQuadParts {
    SimpleQuadParts {
        a: patterns[a as usize],
        b: patterns[b as usize],
        c: patterns[c as usize],
        d: patterns[d as usize],
    }
}

// Make the struct and its fields public
#[derive(Debug, Clone)]
pub struct ChartSummary {
    pub step_type_str: String,
    pub step_artist_str: String,
    pub description_str: String,
    pub chart_name_str: String,
    pub chart_style_str: String,
    pub difficulty_str: String,
    pub rating_str: String,
    pub matrix_rating: f64,
    pub matrix_profile: crate::matrix::MatrixProfile,
    pub tech_notation_str: String,
    pub tier_bpm: f64,
    pub stats: ArrowStats,
    pub stream_counts: StreamCounts,
    pub total_measures: usize,
    pub total_streams: u32,
    /// Mines that are actually judgable (not inside warps or #FAKES).
    pub mines_nonfake: u32,
    pub sn_detailed_breakdown: String,
    pub sn_partial_breakdown: String,
    pub sn_simple_breakdown: String,
    pub detailed_breakdown: String,
    pub partial_breakdown: String,
    pub simple_breakdown: String,
    pub max_nps: f64,
    pub median_nps: f64,
    pub duration_seconds: f64,
    pub detected_patterns: PatternCounts,
    pub anchor_left: u32,
    pub anchor_down: u32,
    pub anchor_up: u32,
    pub anchor_right: u32,
    pub facing_left: u32,
    pub facing_right: u32,
    pub mono_total: u32,
    pub mono_percent: f64,
    pub candle_total: u32,
    pub candle_percent: f64,
    pub tech_counts: TechCounts,
    pub note_annotations: Option<Vec<RowAnnotation>>,
    pub custom_patterns: Vec<CustomPatternSummary>,
    pub short_hash: String,
    pub bpm_neutral_hash: String,
    pub elapsed: Duration,
    pub measure_densities: Vec<usize>,
    pub measure_nps_vec: Vec<f64>,
    pub row_to_beat: Vec<f32>,
    pub timing_segments: Arc<TimingSegments>,
    pub chart_offset_seconds: f64,
    pub chart_has_own_timing: bool,
    pub minimized_note_data: Vec<u8>,
    /// The two minimized Routine participant blocks used for hashing and serialization.
    pub routine_note_data: Option<Vec<u8>>,
    pub music_path: String,
    pub chart_attacks: Option<String>,
    // TODO: remove this property, don't populate chart_attacks from global attacks,
    // and update deadsync_gameplay to combine global & chart attacks like SM5 / ITGm
    pub chart_has_own_attacks: bool,
    pub chart_stops: Option<String>,
    pub chart_speeds: Option<String>,
    pub chart_scrolls: Option<String>,
    pub chart_bpms: Option<String>,
    pub chart_bpms_norm: Option<String>,
    pub chart_delays: Option<String>,
    pub chart_warps: Option<String>,
    pub chart_fakes: Option<String>,
    pub chart_display_bpm: Option<String>,
    pub chart_time_signatures: Option<String>,
    pub chart_labels: Option<String>,
    pub chart_tickcounts: Option<String>,
    pub chart_combos: Option<String>,
    pub cached_radar_values: Option<[f32; RADAR_CATEGORY_COUNT]>,
}

// Make the struct and its fields public
#[derive(Debug, Clone)] // Add Debug for easier use in the engine
pub struct SimfileSummary {
    pub title_str: String,
    pub subtitle_str: String,
    pub artist_str: String,
    pub genre_str: String,
    pub titletranslit_str: String,
    pub subtitletranslit_str: String,
    pub artisttranslit_str: String,
    pub origin_str: String,
    pub credit_str: String,
    pub offset: f64,
    pub normalized_bpms: String,
    pub normalized_stops: String,
    pub normalized_delays: String,
    pub normalized_speeds: String,
    pub normalized_scrolls: String,
    pub normalized_fakes: String,
    pub normalized_time_signatures: String,
    pub normalized_labels: String,
    pub normalized_tickcounts: String,
    pub normalized_combos: String,
    pub normalized_bgchanges: String,
    pub normalized_fgchanges: String,
    pub normalized_keysounds: String,
    pub normalized_attacks: String,
    pub last_second_hint: Option<f64>,
    pub ssc_version: f32,
    pub timing_format: TimingFormat,
    pub banner_path: String,
    pub background_path: String,
    pub cdtitle_path: String,
    pub jacket_path: String,
    pub music_path: String,
    pub previewvid_path: String,
    pub cdimage_path: String,
    pub discimage_path: String,
    pub lyrics_path: String,
    pub selectable: bool,
    pub display_bpm_str: String,
    pub sample_start: f64,
    pub sample_length: f64,
    pub min_bpm: f64,
    pub max_bpm: f64,
    pub normalized_warps: String,
    pub median_bpm: f64,
    pub average_bpm: f64,
    pub total_length: i32,
    pub global_timing_segments: Arc<TimingSegments>,
    pub pattern_counts_enabled: bool,
    pub tech_counts_enabled: bool,
    pub charts: Vec<ChartSummary>,
    pub total_elapsed: Duration,
}

#[derive(Debug)]
pub struct CourseEntrySummary {
    pub song: String,
    pub song_dir: String,
    pub step_type: String,
    pub difficulty: String,
    pub rating: String,
    pub sha1: String,
    pub bpm_neutral_sha1: String,
}

#[derive(Debug)]
pub struct CourseSummary {
    pub course: String,
    pub course_difficulty: String,
    pub step_type: String,
    pub total_length: i32,
    pub entries: Vec<CourseEntrySummary>,
    pub chart: ChartSummary,
    pub sha1_hashes: Vec<String>,
    pub bpm_neutral_sha1_hashes: Vec<String>,
    pub pattern_counts_enabled: bool,
    pub tech_counts_enabled: bool,
    pub total_elapsed: Duration,
}

#[derive(Debug, Clone)]
pub struct TimingSnapshot {
    pub beat0_offset_seconds: f64,
    pub beat0_group_offset_seconds: f64,
    pub bpms: Vec<(f64, f64)>,
    pub bpms_formatted: String,
    pub bpm_min_raw: f64,
    pub bpm_max_raw: f64,
    pub stops: Vec<(f64, f64)>,
    pub delays: Vec<(f64, f64)>,
    pub time_signatures: Vec<(f64, i32, i32)>,
    pub warps: Vec<(f64, f64)>,
    pub labels: Vec<(f64, String)>,
    pub tickcounts: Vec<(f64, i32)>,
    pub combos: Vec<(f64, i32, i32)>,
    pub speeds: Vec<(f64, f64, f64, i32)>,
    pub scrolls: Vec<(f64, f64)>,
    pub fakes: Vec<(f64, f64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputMode {
    Full,
    Pretty,
    JSON,
    CSV,
}

/// Writes a simfile report in `mode`.
///
/// # Errors
///
/// Returns the first I/O error produced by `writer`.
pub fn write_reports<W: Write>(
    simfile: &SimfileSummary,
    mode: OutputMode,
    writer: &mut W,
) -> io::Result<()> {
    match mode {
        OutputMode::Full => write_full_all(writer, simfile),
        OutputMode::Pretty => write_pretty_all(writer, simfile),
        OutputMode::JSON => write_json_all(simfile, writer),
        OutputMode::CSV => write_csv_all(writer, simfile),
    }
}

/// Writes a course report in `mode`.
///
/// # Errors
///
/// Returns the first I/O error produced by `writer`.
pub fn write_course_reports<W: Write>(
    course: &CourseSummary,
    mode: OutputMode,
    writer: &mut W,
) -> io::Result<()> {
    match mode {
        OutputMode::Full => write_full_course(writer, course),
        OutputMode::Pretty => write_pretty_course(writer, course),
        OutputMode::JSON => write_json_course(course, writer),
        OutputMode::CSV => write_csv_course(writer, course),
    }
}

#[inline(always)]
#[must_use]
pub fn format_json_float(value: f64) -> String {
    format!("{value:.2}")
}

struct DurationDisplay(i32);

impl fmt::Display for DurationDisplay {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let minutes = self.0 / 60;
        let seconds = self.0 % 60;
        write!(formatter, "{minutes}m {seconds:02}s")
    }
}

const fn format_duration(seconds: i32) -> DurationDisplay {
    DurationDisplay(seconds)
}

// Only chart writers consume this placeholder; song metadata is unused.
fn dummy_simfile_for_course(course: &CourseSummary) -> SimfileSummary {
    SimfileSummary {
        title_str: String::new(),
        subtitle_str: String::new(),
        artist_str: String::new(),
        genre_str: String::new(),
        titletranslit_str: String::new(),
        subtitletranslit_str: String::new(),
        artisttranslit_str: String::new(),
        origin_str: String::new(),
        credit_str: String::new(),
        offset: 0.0,
        normalized_bpms: String::new(),
        normalized_stops: String::new(),
        normalized_delays: String::new(),
        normalized_speeds: String::new(),
        normalized_scrolls: String::new(),
        normalized_fakes: String::new(),
        normalized_time_signatures: String::new(),
        normalized_labels: String::new(),
        normalized_tickcounts: String::new(),
        normalized_combos: String::new(),
        normalized_bgchanges: String::new(),
        normalized_fgchanges: String::new(),
        normalized_keysounds: String::new(),
        normalized_attacks: String::new(),
        last_second_hint: None,
        ssc_version: f32::NAN,
        timing_format: TimingFormat::Sm,
        banner_path: String::new(),
        background_path: String::new(),
        cdtitle_path: String::new(),
        jacket_path: String::new(),
        music_path: String::new(),
        previewvid_path: String::new(),
        cdimage_path: String::new(),
        discimage_path: String::new(),
        lyrics_path: String::new(),
        selectable: true,
        display_bpm_str: String::new(),
        sample_start: 0.0,
        sample_length: 0.0,
        min_bpm: 0.0,
        max_bpm: 0.0,
        normalized_warps: String::new(),
        median_bpm: 0.0,
        average_bpm: 0.0,
        total_length: course.total_length,
        global_timing_segments: Arc::clone(&course.chart.timing_segments),
        pattern_counts_enabled: course.pattern_counts_enabled,
        tech_counts_enabled: course.tech_counts_enabled,
        charts: Vec::new(),
        total_elapsed: course.total_elapsed,
    }
}

fn write_pretty_course<W: Write>(writer: &mut W, course: &CourseSummary) -> io::Result<()> {
    writeln!(writer, "--- Course Details ---")?;
    writeln!(writer, "Course: {}", course.course)?;
    writeln!(writer, "Difficulty: {}", course.course_difficulty)?;
    writeln!(writer, "StepsType: {}", course.step_type)?;
    writeln!(writer, "Length: {}", format_duration(course.total_length))?;
    writeln!(writer, "Entries: {}", course.entries.len())?;

    if !course.entries.is_empty() {
        writeln!(writer, "\n--- Entries ---")?;
        for (i, entry) in course.entries.iter().enumerate() {
            writeln!(
                writer,
                "{:2}. {} ({}) {} {}",
                i + 1,
                entry.song,
                entry.song_dir,
                entry.difficulty,
                entry.rating
            )?;
        }
    }

    let dummy = dummy_simfile_for_course(course);
    write_pretty_chart(writer, &course.chart, &dummy)?;
    Ok(())
}

fn write_full_course<W: Write>(writer: &mut W, course: &CourseSummary) -> io::Result<()> {
    writeln!(writer, "--- Course Details ---")?;
    writeln!(writer, "Course: {}", course.course)?;
    writeln!(writer, "Difficulty: {}", course.course_difficulty)?;
    writeln!(writer, "StepsType: {}", course.step_type)?;
    writeln!(writer, "Length: {}", format_duration(course.total_length))?;
    writeln!(writer, "Entries: {}", course.entries.len())?;

    if !course.entries.is_empty() {
        writeln!(writer, "\n--- Entries ---")?;
        for (i, entry) in course.entries.iter().enumerate() {
            writeln!(
                writer,
                "{:2}. {} ({}) {} {}",
                i + 1,
                entry.song,
                entry.song_dir,
                entry.difficulty,
                entry.rating
            )?;
            writeln!(writer, "    sha1: {}", entry.sha1)?;
            writeln!(writer, "    bpm_neutral_sha1: {}", entry.bpm_neutral_sha1)?;
        }
    }

    let dummy = dummy_simfile_for_course(course);
    write_full_chart(writer, &course.chart, &dummy)?;
    writeln!(writer, "\nElapsed Time: {:?}", course.total_elapsed)?;
    Ok(())
}
fn write_json_course_hashes<W: Write>(writer: &mut W, hashes: &[String]) -> io::Result<()> {
    write_json_scalar_iter(writer, hashes, |writer, hash| {
        write_json_string(writer, hash)
    })
}

fn write_json_course_entry<W: Write>(
    writer: &mut W,
    entry: &CourseEntrySummary,
    indent: usize,
) -> io::Result<()> {
    let mut object = JsonObjectWriter::new(writer, indent)?;
    object.field_string("song", &entry.song)?;
    object.field_string("song_dir", &entry.song_dir)?;
    object.field_string("step_type", &entry.step_type)?;
    object.field_string("difficulty", &entry.difficulty)?;
    object.field_string("rating", &entry.rating)?;
    object.field_string("sha1", &entry.sha1)?;
    object.field_string("bpm_neutral_sha1", &entry.bpm_neutral_sha1)?;
    object.finish()
}

fn write_json_course<W: Write>(course: &CourseSummary, writer: &mut W) -> io::Result<()> {
    let mut storage = [MaybeUninit::<u8>::uninit(); 8192];
    let mut out = StackWriter::new(writer, &mut storage);
    write_json_course_inner(course, &mut out)?;
    out.flush()
}

fn write_json_course_inner<W: Write>(course: &CourseSummary, writer: &mut W) -> io::Result<()> {
    let mut root = JsonObjectWriter::new(writer, 0)?;
    root.field_string("course", &course.course)?;
    root.field_string("course_difficulty", &course.course_difficulty)?;
    root.field_string("step_type", &course.step_type)?;
    root.field_i32_string("length", course.total_length)?;
    root.field_with("sha1_hashes", |writer, _| {
        write_json_course_hashes(writer, &course.sha1_hashes)
    })?;
    root.field_with("bpm_neutral_sha1_hashes", |writer, _| {
        write_json_course_hashes(writer, &course.bpm_neutral_sha1_hashes)
    })?;
    root.field_with("entries", |writer, indent| {
        write_json_multiline_array(
            writer,
            course.entries.len(),
            indent,
            |writer, index, item_indent| {
                write_json_course_entry(writer, &course.entries[index], item_indent)
            },
        )
    })?;

    let dummy = dummy_simfile_for_course(course);
    root.field_with("chart", |writer, indent| {
        write_json_chart(writer, &course.chart, &dummy, indent)
    })?;
    root.finish()?;
    writer.write_all(b"\n")
}
const COURSE_CSV_HEADER: &[u8] = concat!(
    "Course,Difficulty,StepsType,Length,Entries,sha1_hashes,",
    "bpm_neutral_sha1_hashes,total_arrows,total_steps,jumps,hands,",
    "holds,rolls,mines,lifts,fakes,total_streams,total_breaks,max_nps,",
    "median_nps"
)
.as_bytes();

fn write_csv_hashes<W: Write>(writer: &mut W, hashes: &[String]) -> io::Result<()> {
    for (index, hash) in hashes.iter().enumerate() {
        if index != 0 {
            writer.write_all(b"|")?;
        }
        writer.write_all(hash.as_bytes())?;
    }
    Ok(())
}

fn write_csv_course<W: Write>(writer: &mut W, course: &CourseSummary) -> io::Result<()> {
    let mut storage = [MaybeUninit::<u8>::uninit(); 4096];
    let mut out = StackWriter::new(writer, &mut storage);
    write_csv_course_inner(&mut out, course)?;
    out.flush()
}

fn write_csv_course_inner<W: Write>(writer: &mut W, course: &CourseSummary) -> io::Result<()> {
    writer.write_all(COURSE_CSV_HEADER)?;
    writer.write_all(b"\n")?;
    write!(
        writer,
        "{},{},{},",
        course.course, course.course_difficulty, course.step_type
    )?;
    write_duration(writer, course.total_length)?;
    write!(writer, ",{},", course.entries.len())?;
    write_csv_hashes(writer, &course.sha1_hashes)?;
    writer.write_all(b",")?;
    write_csv_hashes(writer, &course.bpm_neutral_sha1_hashes)?;

    let chart = &course.chart;
    writeln!(
        writer,
        ",{},{},{},{},{},{},{},{},{},{},{},{:.6},{:.2}",
        chart.stats.total_arrows,
        chart.stats.total_steps,
        chart.stats.jumps,
        chart.stats.hands,
        chart.stats.holds,
        chart.stats.rolls,
        chart.stats.mines,
        chart.stats.lifts,
        chart.stats.fakes,
        chart.total_streams,
        chart.stream_counts.total_breaks,
        chart.max_nps,
        chart.median_nps
    )
}

const fn count(counts: &PatternCounts, variant: PatternVariant) -> u32 {
    counts[variant as usize]
}

fn chart_or_global<'a>(
    allow_chart: bool,
    chart_has_own_timing: bool,
    chart_value: Option<&'a str>,
    global_value: &'a str,
) -> Option<&'a str> {
    if allow_chart && chart_has_own_timing {
        return chart_value.filter(|s| !s.is_empty());
    }

    if allow_chart
        && let Some(s) = chart_value
        && !s.is_empty()
    {
        return Some(s);
    }

    if global_value.is_empty() {
        None
    } else {
        Some(global_value)
    }
}

// Keep the insertion and neighbor-merge state machine together.
fn add_segment_by<T>(
    segments: &mut Vec<T>,
    mut segment: T,
    get_beat: impl Fn(&T) -> f64,
    same_value: impl Fn(&T, &T) -> bool,
    set_beat: impl Fn(&mut T, f64),
) {
    let row = beat_to_note_row(get_beat(&segment));
    let beat = note_row_to_beat(row);
    set_beat(&mut segment, beat);
    if segments.is_empty() {
        segments.push(segment);
        return;
    }

    // Stored beats are already i32 rows divided by 48. Their ordering and
    // equality match the rows, so searches need no repeated quantization.
    // Most timing text is ordered; append/coalesce without binary searches.
    let last = &segments[segments.len() - 1];
    if beat > get_beat(last) {
        if !same_value(last, &segment) {
            segments.push(segment);
        }
        return;
    }

    let pos = segments.partition_point(|item| get_beat(item) <= beat);
    let idx = if pos == 0 { 0 } else { pos - 1 };
    let b_on_same_row = get_beat(&segments[idx]) == beat;
    let prev_idx = if b_on_same_row && idx > 0 {
        idx - 1
    } else {
        idx
    };

    if idx + 1 < segments.len() {
        let next_idx = idx + 1;
        if same_value(&segments[next_idx], &segment) {
            if same_value(&segments[prev_idx], &segment) {
                segments.remove(next_idx);
                if prev_idx != idx {
                    segments.remove(idx);
                }
                return;
            }
            set_beat(&mut segments[next_idx], beat);
            if prev_idx != idx {
                segments.remove(idx);
            }
            return;
        }
        if same_value(&segments[prev_idx], &segment) {
            if prev_idx != idx {
                segments.remove(idx);
            }
            return;
        }
    } else if same_value(&segments[prev_idx], &segment) {
        if prev_idx != idx {
            segments.remove(idx);
        }
        return;
    }

    if b_on_same_row && same_value(&segments[idx], &segment) {
        return;
    }

    if b_on_same_row {
        segments[idx] = segment;
    } else {
        segments.insert(pos, segment);
    }
}

fn add_indefinite_segment<T: PartialEq>(segments: &mut Vec<(f64, T)>, beat: f64, value: T) {
    add_segment_by(
        segments,
        (beat, value),
        |segment| segment.0,
        |left, right| left.1 == right.1,
        |segment, beat| segment.0 = beat,
    );
}

const DEFAULT_TICKCOUNTS: &[(f64, i32)] = &[(0.0, 4)];
const DEFAULT_TIME_SIGNATURES: &[(f64, i32, i32)] = &[(0.0, 4, 4)];
const DEFAULT_COMBOS: &[(f64, i32, i32)] = &[(0.0, 1, 1)];
const DEFAULT_LABELS: &[(f64, &str)] = &[(0.0, "Song Start")];

enum SmallTiming<T: 'static> {
    Borrowed(&'static [T]),
    One([T; 1]),
    Many(Vec<T>),
}

impl<T: Copy + 'static> SmallTiming<T> {
    #[inline(always)]
    fn as_slice(&self) -> &[T] {
        match self {
            Self::Borrowed(s) => s,
            Self::One(one) => one.as_slice(),
            Self::Many(v) => v.as_slice(),
        }
    }

    fn into_owned(self) -> Vec<T> {
        match self {
            Self::Borrowed(s) => s.to_vec(),
            Self::One([item]) => vec![item],
            Self::Many(v) => v,
        }
    }
}

fn parse_tickcounts_small(opt: Option<&str>) -> SmallTiming<(f64, i32)> {
    let Some(s) = opt else {
        return SmallTiming::Borrowed(DEFAULT_TICKCOUNTS);
    };
    if !s.contains(',') {
        let segment = s.trim();
        if !segment.is_empty() {
            let mut parts = segment.split('=');
            if let (Some(beat_str), Some(count_str)) = (parts.next(), parts.next())
                && let (Ok(beat), Ok(count)) =
                    (beat_str.trim().parse::<f64>(), count_str.trim().parse::<i32>())
            {
                let qbeat = note_row_to_beat(beat_to_note_row(beat));
                return SmallTiming::One([(qbeat, count)]);
            }
        }
        return SmallTiming::Borrowed(DEFAULT_TICKCOUNTS);
    }
    let capacity = estimate_text_segments(s, 6);
    let mut segments = Vec::new();
    for segment in s.split(',') {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let mut parts = segment.split('=');
        let Some(beat_str) = parts.next() else {
            continue;
        };
        let Some(count_str) = parts.next() else {
            continue;
        };
        let Ok(beat) = beat_str.trim().parse::<f64>() else {
            continue;
        };
        let Ok(count) = count_str.trim().parse::<i32>() else {
            continue;
        };
        if segments.is_empty() {
            segments.reserve(capacity);
        }
        add_indefinite_segment(&mut segments, beat, count);
    }

    if segments.is_empty() {
        return SmallTiming::Borrowed(DEFAULT_TICKCOUNTS);
    }

    SmallTiming::Many(segments)
}

#[cfg(test)]
fn parse_tickcounts(opt: Option<&str>) -> Vec<(f64, i32)> {
    parse_tickcounts_small(opt).into_owned()
}

fn estimate_text_segments(text: &str, bytes_per_segment: usize) -> usize {
    // Avoid a delimiter-count pass while bounding corrupt-input over-reservation.
    text.len().div_ceil(bytes_per_segment).clamp(4, 4_096)
}

fn parse_timing_triples_small(
    opt: Option<&str>,
    capacity: usize,
    default_slice: &'static [(f64, i32, i32)],
    prefix_default: bool,
) -> SmallTiming<(f64, i32, i32)> {
    let Some(text) = opt else {
        return SmallTiming::Borrowed(default_slice);
    };
    let default = default_slice[0];
    if !text.contains(',') {
        let segment = text.trim();
        if !segment.is_empty() {
            let mut parts = segment.split('=');
            if let (Some(beat_s), Some(first_s), Some(second_s)) =
                (parts.next(), parts.next(), parts.next())
                && let (Ok(beat), Ok(first), Ok(second)) = (
                    beat_s.trim().parse::<f64>(),
                    first_s.trim().parse::<i32>(),
                    second_s.trim().parse::<i32>(),
                )
            {
                let row = beat_to_note_row(beat);
                if !(prefix_default && row > 0) {
                    return SmallTiming::One([(note_row_to_beat(row), first, second)]);
                }
                if first == default.1 && second == default.2 {
                    return SmallTiming::Borrowed(default_slice);
                }
                return SmallTiming::Many(vec![default, (note_row_to_beat(row), first, second)]);
            }
        }
        return SmallTiming::Borrowed(default_slice);
    }

    let mut segments = Vec::new();
    for segment in text
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let mut parts = segment.split('=');
        let (Some(beat), Some(first), Some(second)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (Ok(beat), Ok(first), Ok(second)) = (
            beat.trim().parse::<f64>(),
            first.trim().parse::<i32>(),
            second.trim().parse::<i32>(),
        ) else {
            continue;
        };
        if segments.is_empty() {
            segments.reserve(capacity);
        }
        // Prefix the first parsed segment, before normalization can reorder it.
        if segments.is_empty() && prefix_default && beat_to_note_row(beat) > 0 {
            segments.push(default);
        }
        add_segment_by(
            &mut segments,
            (beat, first, second),
            |segment| segment.0,
            |left, right| left.1 == right.1 && left.2 == right.2,
            |segment, beat| segment.0 = beat,
        );
    }
    if segments.is_empty() {
        return SmallTiming::Borrowed(default_slice);
    }
    SmallTiming::Many(segments)
}

fn parse_time_signatures_small(opt: Option<&str>) -> SmallTiming<(f64, i32, i32)> {
    let capacity = opt.map_or(0, |text| estimate_text_segments(text, 7) + 1);
    parse_timing_triples_small(opt, capacity, DEFAULT_TIME_SIGNATURES, true)
}

fn parse_combos_small(opt: Option<&str>) -> SmallTiming<(f64, i32, i32)> {
    let capacity = opt.map_or(0, |text| estimate_text_segments(text, 8));
    parse_timing_triples_small(opt, capacity, DEFAULT_COMBOS, false)
}

#[cfg(test)]
fn parse_time_signatures(opt: Option<&str>) -> Vec<(f64, i32, i32)> {
    parse_time_signatures_small(opt).into_owned()
}

#[cfg(test)]
fn parse_combos(opt: Option<&str>) -> Vec<(f64, i32, i32)> {
    parse_combos_small(opt).into_owned()
}

struct NormalizedTimingTables {
    time_signatures: Vec<(f64, i32, i32)>,
    labels: Vec<(f64, String)>,
    tickcounts: Vec<(f64, i32)>,
    combos: Vec<(f64, i32, i32)>,
    speeds: Vec<(f64, f64, f64, i32)>,
    scrolls: Vec<(f64, f64)>,
}

enum TimingLabels<'a> {
    Default,
    One([(f64, &'a str); 1]),
    Parsed(Vec<(f64, &'a str)>),
}

impl TimingLabels<'_> {
    #[inline(always)]
    fn as_slice(&self) -> &[(f64, &str)] {
        match self {
            Self::Default => DEFAULT_LABELS,
            Self::One(one) => one.as_slice(),
            Self::Parsed(items) => items.as_slice(),
        }
    }

    fn into_owned(self) -> Vec<(f64, String)> {
        match self {
            Self::Default => vec![(0.0, "Song Start".to_string())],
            Self::One([(beat, label)]) => vec![(beat, label.to_owned())],
            Self::Parsed(items) => items
                .into_iter()
                .map(|(beat, label)| (beat, label.to_owned()))
                .collect(),
        }
    }
}

struct TimingTextTables<'a> {
    time_signatures: SmallTiming<(f64, i32, i32)>,
    labels: TimingLabels<'a>,
    tickcounts: SmallTiming<(f64, i32)>,
    combos: SmallTiming<(f64, i32, i32)>,
}

fn parse_labels_borrowed<'a>(opt: Option<&'a str>) -> TimingLabels<'a> {
    let Some(s) = opt else {
        return TimingLabels::Default;
    };
    if !s.contains(',') {
        if let Some((beat_str, label_raw)) = s.split_once('=')
            && let Ok(beat) = beat_str.trim().parse::<f64>()
        {
            let label = label_raw.trim();
            if !label.is_empty() {
                return TimingLabels::One([(note_row_to_beat(beat_to_note_row(beat)), label)]);
            }
        }
        return TimingLabels::Default;
    }
    let capacity = estimate_text_segments(s, 16);
    let mut segments: Vec<(f64, &'a str)> = Vec::new();
    for segment in s.split(',') {
        let Some((beat_str, label_raw)) = segment.split_once('=') else {
            continue;
        };
        let Ok(beat) = beat_str.trim().parse::<f64>() else {
            continue;
        };
        let label = label_raw.trim();
        if label.is_empty() {
            continue;
        }
        if segments.is_empty() {
            segments.reserve(capacity);
        }
        add_indefinite_segment(&mut segments, beat, label);
    }

    if segments.is_empty() {
        return TimingLabels::Default;
    }

    TimingLabels::Parsed(segments)
}

fn build_timing_text_tables<'a>(
    chart: &'a ChartSummary,
    simfile: &'a SimfileSummary,
) -> TimingTextTables<'a> {
    let allow_steps_timing = steps_timing_allowed(simfile.ssc_version, simfile.timing_format);
    let finalize = |value: f64| timing_fixed_6(value);

    let mut time_signatures = parse_time_signatures_small(chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_time_signatures.as_deref(),
        &simfile.normalized_time_signatures,
    ));
    match time_signatures {
        SmallTiming::Borrowed(_) => {}
        SmallTiming::One(ref mut one) => one[0].0 = finalize(one[0].0),
        SmallTiming::Many(ref mut items) => {
            for (beat, _, _) in items {
                *beat = finalize(*beat);
            }
        }
    }
    let mut labels = parse_labels_borrowed(chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_labels.as_deref(),
        &simfile.normalized_labels,
    ));
    match labels {
        TimingLabels::Default => {}
        TimingLabels::One(ref mut one) => one[0].0 = finalize(one[0].0),
        TimingLabels::Parsed(ref mut items) => {
            for (beat, _) in items {
                *beat = finalize(*beat);
            }
        }
    }
    let mut tickcounts = parse_tickcounts_small(chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_tickcounts.as_deref(),
        &simfile.normalized_tickcounts,
    ));
    match tickcounts {
        SmallTiming::Borrowed(_) => {}
        SmallTiming::One(ref mut one) => one[0].0 = finalize(one[0].0),
        SmallTiming::Many(ref mut items) => {
            for (beat, _) in items {
                *beat = finalize(*beat);
            }
        }
    }
    let mut combos = parse_combos_small(chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_combos.as_deref(),
        &simfile.normalized_combos,
    ));
    match combos {
        SmallTiming::Borrowed(_) => {}
        SmallTiming::One(ref mut one) => one[0].0 = finalize(one[0].0),
        SmallTiming::Many(ref mut items) => {
            for (beat, _, _) in items {
                *beat = finalize(*beat);
            }
        }
    }

    TimingTextTables {
        time_signatures,
        labels,
        tickcounts,
        combos,
    }
}

fn build_normalized_timing_tables(
    chart: &ChartSummary,
    simfile: &SimfileSummary,
) -> NormalizedTimingTables {
    let timing = &chart.timing_segments;
    let finalize = |value: f64| timing_fixed_6(value);
    let mut speeds = normalize_speeds_like_itg(
        timing
            .speeds
            .iter()
            .map(|(beat, ratio, delay, unit)| {
                let unit = i32::from(*unit == SpeedUnit::Seconds);
                (f64::from(*beat), f64::from(*ratio), f64::from(*delay), unit)
            })
            .collect(),
    );
    for (beat, ratio, delay, _) in &mut speeds {
        *beat = finalize(*beat);
        *ratio = finalize(*ratio);
        *delay = finalize(*delay);
    }
    let mut scrolls = normalize_scrolls_like_itg(
        timing
            .scrolls
            .iter()
            .map(|(beat, ratio)| (f64::from(*beat), f64::from(*ratio)))
            .collect(),
    );
    for (beat, ratio) in &mut scrolls {
        *beat = finalize(*beat);
        *ratio = finalize(*ratio);
    }
    let TimingTextTables {
        time_signatures,
        labels,
        tickcounts,
        combos,
    } = build_timing_text_tables(chart, simfile);

    NormalizedTimingTables {
        time_signatures: time_signatures.into_owned(),
        labels: labels.into_owned(),
        tickcounts: tickcounts.into_owned(),
        combos: combos.into_owned(),
        speeds,
        scrolls,
    }
}

#[must_use]
pub fn build_timing_snapshot(chart: &ChartSummary, simfile: &SimfileSummary) -> TimingSnapshot {
    let timing = &chart.timing_segments;
    // The local harness serializes timing tables as ITG float values with fixed
    // six decimal places, not six significant digits.
    let finalize = |value: f64| timing_fixed_6(value);
    let bpms_formatted = format_bpm_segments_f32_like_itg(&timing.bpms);
    let (bpm_min_raw, bpm_max_raw) = actual_bpm_range_raw_f32(&timing.bpms);
    let bpms = timing
        .bpms
        .iter()
        .map(|(beat, bpm)| {
            (
                finalize(f64::from(*beat)),
                finalize(roundtrip_bpm_itg(f64::from(*bpm))),
            )
        })
        .collect();
    let stops = timing
        .stops
        .iter()
        .map(|(beat, duration)| (finalize(f64::from(*beat)), finalize(f64::from(*duration))))
        .collect();
    let delays = timing
        .delays
        .iter()
        .map(|(beat, duration)| (finalize(f64::from(*beat)), finalize(f64::from(*duration))))
        .collect();
    let warps = timing
        .warps
        .iter()
        .map(|(beat, length)| (finalize(f64::from(*beat)), finalize(f64::from(*length))))
        .collect();
    let fakes = timing
        .fakes
        .iter()
        .map(|(beat, length)| (finalize(f64::from(*beat)), finalize(f64::from(*length))))
        .collect();

    let tables = build_normalized_timing_tables(chart, simfile);

    TimingSnapshot {
        beat0_offset_seconds: finalize(
            chart.chart_offset_seconds + f64::from(timing.beat0_offset_adjust),
        ),
        beat0_group_offset_seconds: 0.0,
        bpms,
        bpms_formatted,
        bpm_min_raw,
        bpm_max_raw,
        stops,
        delays,
        time_signatures: tables.time_signatures,
        warps,
        labels: tables.labels,
        tickcounts: tables.tickcounts,
        combos: tables.combos,
        speeds: tables.speeds,
        scrolls: tables.scrolls,
        fakes,
    }
}

#[cfg(test)]
fn parse_labels(opt: Option<&str>) -> Vec<(f64, String)> {
    parse_labels_borrowed(opt).into_owned()
}

fn count_timing_segments_from_str(s: &str) -> u32 {
    s.split(',').filter(|part| !part.trim().is_empty()).count() as u32
}

fn count_timing_segments(opt: Option<&str>) -> u32 {
    opt.map_or(0, count_timing_segments_from_str)
}

fn count_gimmick_speed_segments(opt: Option<&str>) -> u32 {
    let Some(s) = opt else {
        return 0;
    };

    s.split(',')
        .filter_map(|segment| {
            let segment = segment.trim();
            if segment.is_empty() {
                return None;
            }

            let mut parts = segment.split('=');
            let _beat = parts.next();
            let factor_str = parts.next()?;
            let factor = factor_str.trim().parse::<f64>().ok()?;

            if (factor - 1.0).abs() > 1e-6 {
                Some(())
            } else {
                None
            }
        })
        .count() as u32
}

fn count_gimmick_scroll_segments(opt: Option<&str>) -> u32 {
    let Some(s) = opt else {
        return 0;
    };

    s.split(',')
        .filter_map(|segment| {
            let segment = segment.trim();
            if segment.is_empty() {
                return None;
            }

            let mut parts = segment.split('=');
            let _beat = parts.next();
            let value_str = parts.next()?;
            let value = value_str.trim().parse::<f64>().ok()?;

            if (value - 1.0).abs() > 1e-6 {
                Some(())
            } else {
                None
            }
        })
        .count() as u32
}

#[inline]
const fn chart_mine_fake_counts(chart: &ChartSummary) -> (u32, u32) {
    (chart.stats.mines, chart.stats.fakes)
}

fn write_gimmicks<W: Write>(
    writer: &mut W,
    chart: &ChartSummary,
    simfile: &SimfileSummary,
) -> io::Result<()> {
    let has_lifts = chart.stats.lifts > 0;
    let (_, fakes) = chart_mine_fake_counts(chart);
    let has_fakes = fakes > 0;
    let allow_steps_timing = steps_timing_allowed(simfile.ssc_version, simfile.timing_format);
    let stops = chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_stops.as_deref(),
        &simfile.normalized_stops,
    );
    let delays = chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_delays.as_deref(),
        &simfile.normalized_delays,
    );
    let warps = chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_warps.as_deref(),
        &simfile.normalized_warps,
    );
    let speeds = chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_speeds.as_deref(),
        &simfile.normalized_speeds,
    );
    let scrolls = chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_scrolls.as_deref(),
        &simfile.normalized_scrolls,
    );

    let stop_count = count_timing_segments(stops);
    let delay_count = count_timing_segments(delays);
    let warp_count = count_timing_segments(warps);
    let speed_count = count_gimmick_speed_segments(speeds);
    let scroll_count = count_gimmick_scroll_segments(scrolls);

    if !has_lifts
        && !has_fakes
        && stop_count == 0
        && delay_count == 0
        && warp_count == 0
        && speed_count == 0
        && scroll_count == 0
    {
        return Ok(());
    }

    writeln!(writer, "\n--- Gimmicks ---")?;
    if has_lifts {
        writeln!(writer, "Lifts: {}", chart.stats.lifts)?;
    }
    if has_fakes {
        writeln!(writer, "Fakes: {fakes}")?;
    }
    if stop_count > 0 {
        writeln!(writer, "Stops/Freezes: {stop_count}")?;
    }
    if speed_count > 0 {
        writeln!(writer, "Speeds: {speed_count}")?;
    }
    if scroll_count > 0 {
        writeln!(writer, "Scrolls: {scroll_count}")?;
    }
    if delay_count > 0 {
        writeln!(writer, "Delays: {delay_count}")?;
    }
    if warp_count > 0 {
        writeln!(writer, "Warps: {warp_count}")?;
    }

    Ok(())
}

fn write_chart_header<W: Write>(writer: &mut W, chart: &ChartSummary) -> io::Result<()> {
    const DASHES: &[u8; 64] = b"----------------------------------------------------------------";

    writeln!(
        writer,
        "\n{} {} : {}",
        chart.difficulty_str, chart.rating_str, chart.step_artist_str
    )?;
    let mut remaining =
        chart.difficulty_str.len() + chart.rating_str.len() + chart.step_artist_str.len() + 4;
    while remaining >= DASHES.len() {
        writer.write_all(DASHES)?;
        remaining -= DASHES.len();
    }
    writer.write_all(&DASHES[..remaining])?;
    writer.write_all(b"\n")
}

fn write_pretty_all<W: Write>(writer: &mut W, simfile: &SimfileSummary) -> io::Result<()> {
    writeln!(writer, "--- Song Details ---")?;
    write!(writer, "Title: {}", simfile.title_str)?;
    if !simfile.subtitle_str.is_empty() {
        write!(writer, " {}", simfile.subtitle_str)?;
    }
    writeln!(writer, " by {}", simfile.artist_str)?;
    writeln!(writer, "Length: {}", format_duration(simfile.total_length))?;
    if (simfile.min_bpm - simfile.max_bpm).abs() < f64::EPSILON {
        writeln!(writer, "BPM: {:.0}", simfile.min_bpm)?;
    } else {
        writeln!(writer, "BPM: {:.0}-{:.0}", simfile.min_bpm, simfile.max_bpm)?;
        writeln!(writer, "Median BPM: {:.0}", simfile.median_bpm)?;
        writeln!(writer, "Average BPM: {:.0}", simfile.average_bpm)?;
    }

    for chart in &simfile.charts {
        write_pretty_chart(writer, chart, simfile)?;
    }

    Ok(())
}

// Report writers stay linear so output order remains obvious and allocation-free.
#[allow(clippy::too_many_lines)]
fn write_pretty_chart<W: Write>(
    writer: &mut W,
    chart: &ChartSummary,
    simfile: &SimfileSummary,
) -> io::Result<()> {
    write_chart_header(writer, chart)?;

    if (chart.median_nps - chart.max_nps).abs() < f64::EPSILON {
        writeln!(writer, "NPS: {:.2} Median/Peak", chart.median_nps)?;
    } else {
        writeln!(
            writer,
            "NPS: {:.2} Median, {:.2} Peak",
            chart.median_nps, chart.max_nps
        )?;
    }

    let total_stream = chart.total_streams;
    let total_break = chart.stream_counts.total_breaks;
    let total_measures = chart.total_measures;
    let (stream_percent, adjusted_stream_percent, break_percent) =
        compute_stream_percentages(total_stream, total_break, total_measures);

    writeln!(
        writer,
        "Total Stream: {total_stream} ({stream_percent:.2}%/{adjusted_stream_percent:.2}% Adj.)"
    )?;
    writeln!(writer, "Total Break: {total_break} ({break_percent:.2}%)")?;

    writeln!(writer, "\n--- Chart Info ---")?;
    writeln!(
        writer,
        "Steps: {} ({} arrows)",
        chart.stats.total_steps, chart.stats.total_arrows
    )?;
    writeln!(writer, "Jumps: {}", chart.stats.jumps)?;
    writeln!(writer, "Hands: {}", chart.stats.hands)?;
    writeln!(writer, "Holds: {}", chart.stats.holds)?;
    writeln!(writer, "Rolls: {}", chart.stats.rolls)?;
    let (mines_judgable, _) = chart_mine_fake_counts(chart);
    writeln!(writer, "Mines: {mines_judgable}")?;

    write_gimmicks(writer, chart, simfile)?;
    if simfile.pattern_counts_enabled {
        writeln!(writer, "\n--- Pattern Analysis ---")?;
        let candle_left = chart.detected_patterns[PatternVariant::CandleLeft as usize];
        let candle_right = chart.detected_patterns[PatternVariant::CandleRight as usize];
        writeln!(
            writer,
            "Candles: {} ({} left, {} right)",
            candle_left + candle_right,
            candle_left,
            candle_right
        )?;
        writeln!(writer, "Candle%: {:.2}%", chart.candle_percent)?;
        writeln!(
            writer,
            "Mono: {} ({} left-facing, {} right-facing)",
            chart.mono_total, chart.facing_left, chart.facing_right
        )?;
        writeln!(writer, "Mono%: {:.2}%", chart.mono_percent)?;

        let box_parts = compute_box_parts(&chart.detected_patterns);
        let box_corners = box_parts.ld + box_parts.lu + box_parts.rd + box_parts.ru;
        writeln!(
            writer,
            "Boxes: {} ({} LRLR, {} UDUD, {} corner)",
            box_parts.lr + box_parts.ud + box_corners,
            box_parts.lr,
            box_parts.ud,
            box_corners
        )?;

        let anchor_total =
            chart.anchor_left + chart.anchor_down + chart.anchor_up + chart.anchor_right;
        writeln!(
            writer,
            "Anchors: {} ({} left, {} down, {} up, {} right)",
            anchor_total, chart.anchor_left, chart.anchor_down, chart.anchor_up, chart.anchor_right
        )?;
    }

    if simfile.tech_counts_enabled {
        writeln!(writer, "\n--- Step Parity Analysis ---")?;
        writeln!(writer, "Crossovers: {}", chart.tech_counts.crossovers)?;
        writeln!(
            writer,
            "Footswitches: {} ({} up, {} down)",
            chart.tech_counts.footswitches,
            chart.tech_counts.up_footswitches,
            chart.tech_counts.down_footswitches
        )?;
        writeln!(writer, "Sideswitches: {}", chart.tech_counts.sideswitches)?;
        writeln!(writer, "Jacks: {}", chart.tech_counts.jacks)?;
        writeln!(writer, "Brackets: {}", chart.tech_counts.brackets)?;
        writeln!(writer, "Doublesteps: {}", chart.tech_counts.doublesteps)?;
    }

    if simfile.pattern_counts_enabled && !chart.custom_patterns.is_empty() {
        writeln!(writer, "\n--- Custom Patterns ---")?;
        for cp in &chart.custom_patterns {
            writeln!(writer, "{}: {}", cp.pattern, cp.count)?;
        }
    }

    if !chart.detailed_breakdown.is_empty() {
        writeln!(writer, "\n--- Detailed Breakdown ---")?;
        writeln!(writer, "{}", chart.detailed_breakdown)?;
        writeln!(writer, "--- Partial Breakdown ---")?;
        writeln!(writer, "{}", chart.partial_breakdown)?;
        writeln!(writer, "--- Simple Breakdown ---")?;
        writeln!(writer, "{}", chart.simple_breakdown)?;
    }

    if !chart.sn_detailed_breakdown.is_empty() {
        writeln!(writer, "\n--- SN Detailed Breakdown ---")?;
        writeln!(writer, "{}", chart.sn_detailed_breakdown)?;
        writeln!(writer, "--- SN Partially Simplified ---")?;
        writeln!(writer, "{}", chart.sn_partial_breakdown)?;
        writeln!(writer, "--- SN Simplified Breakdown ---")?;
        writeln!(writer, "{}", chart.sn_simple_breakdown)?;
    }

    Ok(())
}

fn write_full_all<W: Write>(writer: &mut W, simfile: &SimfileSummary) -> io::Result<()> {
    writeln!(writer, "--- Song Details ---")?;
    writeln!(writer, "Title: {}", simfile.title_str)?;
    if !simfile.subtitle_str.is_empty() {
        writeln!(writer, "Subtitle: {}", simfile.subtitle_str)?;
    }
    writeln!(writer, "Artist: {}", simfile.artist_str)?;
    if !simfile.titletranslit_str.is_empty() {
        writeln!(writer, "Title trans: {}", simfile.titletranslit_str)?;
    }
    if !simfile.subtitletranslit_str.is_empty() {
        writeln!(writer, "Subtitle trans: {}", simfile.subtitletranslit_str)?;
    }
    if !simfile.artisttranslit_str.is_empty() {
        writeln!(writer, "Artist trans: {}", simfile.artisttranslit_str)?;
    }

    writeln!(writer, "Length: {}", format_duration(simfile.total_length))?;
    if (simfile.min_bpm - simfile.max_bpm).abs() < f64::EPSILON {
        writeln!(writer, "BPM: {:.0}", simfile.min_bpm)?;
    } else {
        writeln!(writer, "BPM: {:.0}-{:.0}", simfile.min_bpm, simfile.max_bpm)?;
    }
    writeln!(writer, "Average BPM: {:.2}", simfile.average_bpm)?;
    writeln!(writer, "Median BPM: {:.2}", simfile.median_bpm)?;
    writeln!(writer, "BPM Data: {}", simfile.normalized_bpms)?;
    writeln!(writer, "Offset: {:.3}", simfile.offset)?;

    for chart in &simfile.charts {
        write_full_chart(writer, chart, simfile)?;
    }
    writeln!(writer, "\nElapsed Time: {:?}", simfile.total_elapsed)?;

    Ok(())
}

// Report writers stay linear so output order remains obvious and allocation-free.
#[allow(clippy::too_many_lines)]
fn write_full_chart<W: Write>(
    writer: &mut W,
    chart: &ChartSummary,
    simfile: &SimfileSummary,
) -> io::Result<()> {
    write_chart_header(writer, chart)?;

    writeln!(writer, "Step Type: {}", chart.step_type_str)?;
    writeln!(writer, "Matrix Rating: {:.4}", chart.matrix_rating)?;
    writeln!(writer, "Tier BPM: {}", chart.tier_bpm)?;
    if !chart.tech_notation_str.is_empty() {
        writeln!(writer, "Tech Notations: {}", chart.tech_notation_str)?;
    }
    writeln!(writer, "SHA1 Hash: {}", chart.short_hash)?;
    writeln!(
        writer,
        "BPM Neutral SHA1 Hash: {}\n",
        chart.bpm_neutral_hash
    )?;

    if (chart.median_nps - chart.max_nps).abs() < f64::EPSILON {
        writeln!(writer, "NPS: {:.2} Median/Peak", chart.median_nps)?;
    } else {
        writeln!(
            writer,
            "NPS: {:.2} Median, {:.2} Peak",
            chart.median_nps, chart.max_nps
        )?;
    }
    let total_stream = chart.total_streams;
    let total_break = chart.stream_counts.total_breaks;
    let total_measures = chart.total_measures;
    let (stream_percent, adjusted_stream_percent, break_percent) =
        compute_stream_percentages(total_stream, total_break, total_measures);

    writeln!(
        writer,
        "Total Stream: {total_stream} ({stream_percent:.2}%/{adjusted_stream_percent:.2}% Adj.)"
    )?;
    writeln!(
        writer,
        "    16th_streams: {}",
        chart.stream_counts.run16_streams
    )?;
    writeln!(
        writer,
        "    20th_streams: {}",
        chart.stream_counts.run20_streams
    )?;
    writeln!(
        writer,
        "    24th_streams: {}",
        chart.stream_counts.run24_streams
    )?;
    writeln!(
        writer,
        "    32nd_streams: {}",
        chart.stream_counts.run32_streams
    )?;
    writeln!(writer, "Total Break: {total_break} ({break_percent:.2}%)")?;

    writeln!(writer, "\n--- Chart Info ---")?;
    writeln!(
        writer,
        "Steps: {} ({} arrows) [{} left, {} down, {} up, {} right]",
        chart.stats.total_steps,
        chart.stats.total_arrows,
        chart.stats.left,
        chart.stats.down,
        chart.stats.up,
        chart.stats.right
    )?;
    writeln!(writer, "Jumps: {}", chart.stats.jumps)?;
    writeln!(writer, "Hands: {}", chart.stats.hands)?;
    writeln!(writer, "Holds: {}", chart.stats.holds)?;
    writeln!(writer, "Rolls: {}", chart.stats.rolls)?;
    let (mines_judgable, _) = chart_mine_fake_counts(chart);
    writeln!(writer, "Mines: {mines_judgable}")?;

    write_gimmicks(writer, chart, simfile)?;

    if simfile.pattern_counts_enabled {
        writeln!(writer, "\n--- Pattern Analysis ---")?;
        let candle_left = chart.detected_patterns[PatternVariant::CandleLeft as usize];
        let candle_right = chart.detected_patterns[PatternVariant::CandleRight as usize];
        writeln!(
            writer,
            "Candles: {} ({} left, {} right)",
            candle_left + candle_right,
            candle_left,
            candle_right
        )?;
        writeln!(writer, "Candle%: {:.2}%", chart.candle_percent)?;
        writeln!(
            writer,
            "Mono: {} ({} left-facing, {} right-facing)",
            chart.mono_total, chart.facing_left, chart.facing_right
        )?;
        writeln!(writer, "Mono%: {:.2}%", chart.mono_percent)?;

        let box_parts = compute_box_parts(&chart.detected_patterns);
        let box_corners =
            box_parts.lr + box_parts.ud + box_parts.ld + box_parts.lu + box_parts.rd + box_parts.ru;
        writeln!(
            writer,
            "Boxes: {} ({} LRLR, {} UDUD, {} LDLD, {} LULU, {} RDRD, {} RURU)",
            box_parts.lr + box_parts.ud + box_corners,
            box_parts.lr,
            box_parts.ud,
            box_parts.ld,
            box_parts.lu,
            box_parts.rd,
            box_parts.ru
        )?;

        let anchor_total =
            chart.anchor_left + chart.anchor_down + chart.anchor_up + chart.anchor_right;
        writeln!(
            writer,
            "Anchors: {} ({} left, {} down, {} up, {} right)",
            anchor_total, chart.anchor_left, chart.anchor_down, chart.anchor_up, chart.anchor_right
        )?;
    }

    if simfile.tech_counts_enabled {
        writeln!(writer, "\n--- Step Parity Analysis ---")?;
        writeln!(writer, "Crossovers: {}", chart.tech_counts.crossovers)?;
        writeln!(
            writer,
            "Footswitches: {} ({} up, {} down)",
            chart.tech_counts.footswitches,
            chart.tech_counts.up_footswitches,
            chart.tech_counts.down_footswitches
        )?;
        writeln!(writer, "Sideswitches: {}", chart.tech_counts.sideswitches)?;
        writeln!(writer, "Jacks: {}", chart.tech_counts.jacks)?;
        writeln!(writer, "Brackets: {}", chart.tech_counts.brackets)?;
        writeln!(writer, "Doublesteps: {}", chart.tech_counts.doublesteps)?;
    }

    if !chart.detailed_breakdown.is_empty() {
        writeln!(writer, "\n--- Detailed Breakdown ---")?;
        writeln!(writer, "{}", chart.detailed_breakdown)?;
        writeln!(writer, "--- Partial Breakdown ---")?;
        writeln!(writer, "{}", chart.partial_breakdown)?;
        writeln!(writer, "--- Simple Breakdown ---")?;
        writeln!(writer, "{}", chart.simple_breakdown)?;
    }

    if !chart.sn_detailed_breakdown.is_empty() {
        writeln!(writer, "\n--- SN Detailed Breakdown ---")?;
        writeln!(writer, "{}", chart.sn_detailed_breakdown)?;
        writeln!(writer, "--- SN Partially Simplified ---")?;
        writeln!(writer, "{}", chart.sn_partial_breakdown)?;
        writeln!(writer, "--- SN Simplified Breakdown ---")?;
        writeln!(writer, "{}", chart.sn_simple_breakdown)?;
    }

    if simfile.pattern_counts_enabled {
        write_other_patterns(writer, chart)?;
    }

    Ok(())
}

// Report writers stay linear so output order remains obvious and allocation-free.
#[allow(clippy::too_many_lines)]
fn write_other_patterns<W: Write>(writer: &mut W, chart: &ChartSummary) -> io::Result<()> {
    writeln!(writer, "\n--- Other Patterns ---")?;
    let tower_parts = compute_tower_parts(&chart.detected_patterns);
    let corner_towers = tower_parts.ld + tower_parts.lu + tower_parts.rd + tower_parts.ru;
    let total_towers = tower_parts.lr + tower_parts.ud + corner_towers;
    writeln!(
        writer,
        "Total Towers: {} ({} LR, {} UD, {} LD, {} LU, {} RD, {} RU)",
        total_towers,
        tower_parts.lr,
        tower_parts.ud,
        tower_parts.ld,
        tower_parts.lu,
        tower_parts.rd,
        tower_parts.ru
    )?;

    // Triangles
    let triangle_parts = compute_triangle_parts(&chart.detected_patterns);
    let total_triangles =
        triangle_parts.ldl + triangle_parts.lul + triangle_parts.rdr + triangle_parts.rur;
    writeln!(
        writer,
        "Total Triangles: {} ({} LDL, {} LUL, {} RDR, {} RUR)",
        total_triangles,
        triangle_parts.ldl,
        triangle_parts.lul,
        triangle_parts.rdr,
        triangle_parts.rur
    )?;

    // Staircases
    let stairs = compute_stair_parts(
        &chart.detected_patterns,
        PatternVariant::StaircaseLeft,
        PatternVariant::StaircaseRight,
        PatternVariant::StaircaseInvLeft,
        PatternVariant::StaircaseInvRight,
    );
    let total_staircases = stairs.left + stairs.right + stairs.left_inv + stairs.right_inv;
    writeln!(
        writer,
        "Staircases: {} ({} Left, {} Right, {} Left Inv, {} Right Inv)",
        total_staircases, stairs.left, stairs.right, stairs.left_inv, stairs.right_inv
    )?;

    // Alternate Staircases
    let alt_stairs = compute_stair_parts(
        &chart.detected_patterns,
        PatternVariant::AltStaircasesLeft,
        PatternVariant::AltStaircasesRight,
        PatternVariant::AltStaircasesInvLeft,
        PatternVariant::AltStaircasesInvRight,
    );
    let total_alt = alt_stairs.left + alt_stairs.right + alt_stairs.left_inv + alt_stairs.right_inv;
    writeln!(
        writer,
        "Alt Staircases: {} ({} Left, {} Right, {} Left Inv, {} Right Inv)",
        total_alt, alt_stairs.left, alt_stairs.right, alt_stairs.left_inv, alt_stairs.right_inv
    )?;

    // Double Staircases
    let double_stairs = compute_stair_parts(
        &chart.detected_patterns,
        PatternVariant::DStaircaseLeft,
        PatternVariant::DStaircaseRight,
        PatternVariant::DStaircaseInvLeft,
        PatternVariant::DStaircaseInvRight,
    );
    let total_double =
        double_stairs.left + double_stairs.right + double_stairs.left_inv + double_stairs.right_inv;
    writeln!(
        writer,
        "Double Staircases: {} ({} Left, {} Right, {} Left Inv, {} Right Inv)",
        total_double,
        double_stairs.left,
        double_stairs.right,
        double_stairs.left_inv,
        double_stairs.right_inv
    )?;

    // Sweeps
    let sweeps = compute_sweep_parts(
        &chart.detected_patterns,
        PatternVariant::SweepLeft,
        PatternVariant::SweepRight,
        PatternVariant::SweepInvLeft,
        PatternVariant::SweepInvRight,
    );
    let total_sweeps = sweeps.left + sweeps.right + sweeps.left_inv + sweeps.right_inv;
    writeln!(
        writer,
        "Sweeps: {} ({} Left, {} Right, {} Left Inv, {} Right Inv)",
        total_sweeps, sweeps.left, sweeps.right, sweeps.left_inv, sweeps.right_inv
    )?;

    // Candle Sweeps
    let candle_sweeps = compute_sweep_parts(
        &chart.detected_patterns,
        PatternVariant::SweepCandleLeft,
        PatternVariant::SweepCandleRight,
        PatternVariant::SweepCandleInvLeft,
        PatternVariant::SweepCandleInvRight,
    );
    let total_candle_sweeps =
        candle_sweeps.left + candle_sweeps.right + candle_sweeps.left_inv + candle_sweeps.right_inv;
    writeln!(
        writer,
        "Candle Sweeps: {} ({} Left, {} Right, {} Left Inv, {} Right Inv)",
        total_candle_sweeps,
        candle_sweeps.left,
        candle_sweeps.right,
        candle_sweeps.left_inv,
        candle_sweeps.right_inv
    )?;

    // Copters
    let copters = compute_simple_quad_parts(
        &chart.detected_patterns,
        PatternVariant::CopterLeft,
        PatternVariant::CopterRight,
        PatternVariant::CopterInvLeft,
        PatternVariant::CopterInvRight,
    );
    let total_copters = copters.a + copters.b + copters.c + copters.d;
    writeln!(
        writer,
        "Copters: {} ({} Left, {} Right, {} Left Inv, {} Right Inv)",
        total_copters, copters.a, copters.b, copters.c, copters.d
    )?;

    // Spirals
    let spirals = compute_simple_quad_parts(
        &chart.detected_patterns,
        PatternVariant::SpiralLeft,
        PatternVariant::SpiralRight,
        PatternVariant::SpiralInvLeft,
        PatternVariant::SpiralInvRight,
    );
    let total_spirals = spirals.a + spirals.b + spirals.c + spirals.d;
    writeln!(
        writer,
        "Spirals: {} ({} Left, {} Right, {} Left Inv, {} Right Inv)",
        total_spirals, spirals.a, spirals.b, spirals.c, spirals.d
    )?;

    // Turbo Candles
    let turbo_candles = compute_simple_quad_parts(
        &chart.detected_patterns,
        PatternVariant::TurboCandleLeft,
        PatternVariant::TurboCandleRight,
        PatternVariant::TurboCandleInvLeft,
        PatternVariant::TurboCandleInvRight,
    );
    let total_turbo_candles = turbo_candles.a + turbo_candles.b + turbo_candles.c + turbo_candles.d;
    writeln!(
        writer,
        "Turbo Candles: {} ({} Left, {} Right, {} Left Inv, {} Right Inv)",
        total_turbo_candles, turbo_candles.a, turbo_candles.b, turbo_candles.c, turbo_candles.d
    )?;

    // Hip Breakers
    let hip_breakers = compute_simple_quad_parts(
        &chart.detected_patterns,
        PatternVariant::HipBreakerLeft,
        PatternVariant::HipBreakerRight,
        PatternVariant::HipBreakerInvLeft,
        PatternVariant::HipBreakerInvRight,
    );
    let total_hip_breakers = hip_breakers.a + hip_breakers.b + hip_breakers.c + hip_breakers.d;
    writeln!(
        writer,
        "Hip Breakers: {} ({} Left, {} Right, {} Left Inv, {} Right Inv)",
        total_hip_breakers, hip_breakers.a, hip_breakers.b, hip_breakers.c, hip_breakers.d
    )?;

    // Doritos
    let doritos = compute_simple_quad_parts(
        &chart.detected_patterns,
        PatternVariant::DoritoLeft,
        PatternVariant::DoritoRight,
        PatternVariant::DoritoInvLeft,
        PatternVariant::DoritoInvRight,
    );
    let total_doritos = doritos.a + doritos.b + doritos.c + doritos.d;
    writeln!(
        writer,
        "Doritos: {} ({} Left, {} Right, {} Left Inv, {} Right Inv)",
        total_doritos, doritos.a, doritos.b, doritos.c, doritos.d
    )?;

    // Luchis
    let luchis = compute_simple_quad_parts(
        &chart.detected_patterns,
        PatternVariant::LuchiLeftDU,
        PatternVariant::LuchiLeftUD,
        PatternVariant::LuchiRightDU,
        PatternVariant::LuchiRightUD,
    );
    let total_luchis = luchis.a + luchis.b + luchis.c + luchis.d;
    writeln!(
        writer,
        "Luchis: {} ({} Left DU, {} Left UD, {} Right DU, {} Right UD)",
        total_luchis, luchis.a, luchis.b, luchis.c, luchis.d
    )?;

    if !chart.custom_patterns.is_empty() {
        writeln!(writer, "\n--- Custom Patterns ---")?;
        for cp in &chart.custom_patterns {
            writeln!(writer, "{}: {}", cp.pattern, cp.count)?;
        }
    }

    Ok(())
}
fn write_indent<W: Write>(writer: &mut W, mut indent: usize) -> io::Result<()> {
    const SPACES: [u8; 64] = [b' '; 64];
    while indent != 0 {
        let len = indent.min(SPACES.len());
        writer.write_all(&SPACES[..len])?;
        indent -= len;
    }
    Ok(())
}

fn write_json_string<W: Write>(writer: &mut W, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    let mut needs_escape = false;
    for &b in bytes {
        if b < 0x20 || b == b'"' || b == b'\\' {
            needs_escape = true;
            break;
        }
    }

    writer.write_all(b"\"")?;
    if !needs_escape {
        writer.write_all(bytes)?;
        writer.write_all(b"\"")?;
        return Ok(());
    }

    let hex = |value: u8| -> u8 {
        if value < 10 {
            b'0' + value
        } else {
            b'a' + (value - 10)
        }
    };

    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let escape = match b {
            b'"' => Some(b"\\\"".as_slice()),
            b'\\' => Some(b"\\\\".as_slice()),
            b'\n' => Some(b"\\n".as_slice()),
            b'\r' => Some(b"\\r".as_slice()),
            b'\t' => Some(b"\\t".as_slice()),
            b'\x08' => Some(b"\\b".as_slice()),
            b'\x0c' => Some(b"\\f".as_slice()),
            0x00..=0x1F => None,
            _ => continue,
        };

        if start < i {
            writer.write_all(&bytes[start..i])?;
        }

        if let Some(escape) = escape {
            writer.write_all(escape)?;
        } else {
            let mut buf = *b"\\u0000";
            buf[4] = hex((b >> 4) & 0x0f);
            buf[5] = hex(b & 0x0f);
            writer.write_all(&buf)?;
        }

        start = i + 1;
    }

    if start < bytes.len() {
        writer.write_all(&bytes[start..])?;
    }
    writer.write_all(b"\"")
}

struct StackText<'a, const N: usize> {
    bytes: &'a mut [MaybeUninit<u8>; N],
    len: usize,
}

impl<'a, const N: usize> StackText<'a, N> {
    const fn new(bytes: &'a mut [MaybeUninit<u8>; N]) -> Self {
        Self { bytes, len: 0 }
    }

    fn as_bytes(&self) -> &[u8] {
        // SAFETY: `bytes[..self.len]` was initialized before `self.len` was incremented.
        unsafe { std::slice::from_raw_parts(self.bytes.as_ptr().cast::<u8>(), self.len) }
    }
}

impl<const N: usize> std::fmt::Write for StackText<'_, N> {
    fn write_str(&mut self, value: &str) -> std::fmt::Result {
        if value.len() > N - self.len {
            return Err(std::fmt::Error);
        }
        // SAFETY: `value.len() <= N - self.len` and `MaybeUninit<u8>` has `u8` layout.
        unsafe {
            std::ptr::copy_nonoverlapping(
                value.as_ptr(),
                self.bytes.as_mut_ptr().cast::<u8>().add(self.len),
                value.len(),
            );
        }
        self.len += value.len();
        Ok(())
    }
}

struct StackWriter<'a, W, const N: usize> {
    writer: &'a mut W,
    buf: &'a mut [MaybeUninit<u8>; N],
    len: usize,
}

impl<'a, W: Write, const N: usize> StackWriter<'a, W, N> {
    const fn new(writer: &'a mut W, buf: &'a mut [MaybeUninit<u8>; N]) -> Self {
        Self { writer, buf, len: 0 }
    }

    #[inline(always)]
    fn push_bytes(&mut self, src: &[u8]) -> io::Result<()> {
        if src.len() > N - self.len {
            self.flush()?;
            if src.len() > N {
                return self.writer.write_all(src);
            }
        }
        // SAFETY: `src.len() <= N - self.len`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                src.as_ptr(),
                self.buf.as_mut_ptr().cast::<u8>().add(self.len),
                src.len(),
            );
        }
        self.len += src.len();
        Ok(())
    }

    #[inline(always)]
    fn push_byte(&mut self, byte: u8) -> io::Result<()> {
        if self.len == N {
            self.flush()?;
        }
        self.buf[self.len].write(byte);
        self.len += 1;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.len == 0 {
            return Ok(());
        }
        // SAFETY: `buf[..self.len]` was initialized before `self.len` grew.
        let bytes = unsafe { std::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>(), self.len) };
        self.len = 0;
        self.writer.write_all(bytes)
    }
}

impl<W: Write, const N: usize> Write for StackWriter<'_, W, N> {
    #[inline(always)]
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.push_bytes(buf)?;
        Ok(buf.len())
    }

    #[inline(always)]
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.push_bytes(buf)
    }

    #[inline]
    fn flush(&mut self) -> io::Result<()> {
        StackWriter::flush(self)
    }
}

const DEC_DIGITS_LUT: &[u8; 200] = b"\
    0001020304050607080910111213141516171819\
    2021222324252627282930313233343536373839\
    4041424344454647484950515253545556575859\
    6061626364656667686970717273747576777879\
    8081828384858687888990919293949596979899";

#[inline(always)]
fn fmt_u32_into(mut value: u32, buf: &mut [u8; 12]) -> usize {
    let mut pos = buf.len();
    while value >= 100 {
        let rem = ((value % 100) * 2) as usize;
        value /= 100;
        pos -= 2;
        buf[pos] = DEC_DIGITS_LUT[rem];
        buf[pos + 1] = DEC_DIGITS_LUT[rem + 1];
    }
    if value >= 10 {
        let rem = (value * 2) as usize;
        pos -= 2;
        buf[pos] = DEC_DIGITS_LUT[rem];
        buf[pos + 1] = DEC_DIGITS_LUT[rem + 1];
    } else {
        pos -= 1;
        buf[pos] = b'0' + value as u8;
    }
    pos
}

#[inline(always)]
fn write_i32<W: Write>(writer: &mut W, value: i32) -> io::Result<()> {
    let mut buf = [0u8; 12];
    let neg = value < 0;
    let abs = value.unsigned_abs();
    let mut pos = fmt_u32_into(abs, &mut buf);
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    writer.write_all(&buf[pos..])
}

const TWO52: f64 = 4_503_599_627_370_496.0;

/// Formats finite `value` identically to `{value:.0}` when safely away from `.5` ties.
#[inline]
fn write_f64_fixed0<W: Write>(writer: &mut W, value: f64) -> io::Result<()> {
    let abs = value.abs();
    if abs < 1_000_000_000.0 {
        let sum = abs + TWO52;
        let rounded = sum - TWO52;
        if (abs - rounded).abs() < 0.4999 {
            let mut buf = [0u8; 12];
            // Low 32 bits of `TWO52` are 0 and `rounded <= 1e9 < 2^32`.
            let mut pos = fmt_u32_into(sum.to_bits() as u32, &mut buf);
            if value.is_sign_negative() {
                pos -= 1;
                buf[pos] = b'-';
            }
            return writer.write_all(&buf[pos..]);
        }
    }
    write!(writer, "{value:.0}")
}

/// Formats finite `value` identically to `{value:.2}` when safely away from halfway ties.
#[inline]
fn write_f64_fixed2<W: Write>(writer: &mut W, value: f64) -> io::Result<()> {
    let abs = value.abs();
    if abs < 1_000_000.0 {
        let scaled = abs * 100.0;
        let sum = scaled + TWO52;
        let rounded = sum - TWO52;
        // For `abs < 1e6`, `scaled < 1e8` has ULP <= 2^-26 < 1.5e-8, so `|scaled - rounded| < 0.4999`
        // guarantees exact `abs * 100` cannot cross any `.5` rounding boundary.
        if (scaled - rounded).abs() < 0.4999 {
            let n = sum.to_bits() as u32;
            let whole = n / 100;
            let frac = ((n % 100) * 2) as usize;
            let mut buf = [0u8; 16];
            let mut pos = buf.len();
            pos -= 2;
            buf[pos] = DEC_DIGITS_LUT[frac];
            buf[pos + 1] = DEC_DIGITS_LUT[frac + 1];
            pos -= 1;
            buf[pos] = b'.';
            let mut w = whole;
            while w >= 100 {
                let rem = ((w % 100) * 2) as usize;
                w /= 100;
                pos -= 2;
                buf[pos] = DEC_DIGITS_LUT[rem];
                buf[pos + 1] = DEC_DIGITS_LUT[rem + 1];
            }
            if w >= 10 {
                let rem = (w * 2) as usize;
                pos -= 2;
                buf[pos] = DEC_DIGITS_LUT[rem];
                buf[pos + 1] = DEC_DIGITS_LUT[rem + 1];
            } else {
                pos -= 1;
                buf[pos] = b'0' + w as u8;
            }
            if value.is_sign_negative() {
                pos -= 1;
                buf[pos] = b'-';
            }
            return writer.write_all(&buf[pos..]);
        }
    }
    write!(writer, "{value:.2}")
}

/// Formats finite `value` identically to `{value:.3}` when safely away from halfway ties.
#[inline]
fn write_f64_fixed3<W: Write>(writer: &mut W, value: f64) -> io::Result<()> {
    let abs = value.abs();
    if abs < 1_000_000.0 {
        let scaled = abs * 1000.0;
        let sum = scaled + TWO52;
        let rounded = sum - TWO52;
        // For `abs < 1e6`, `scaled < 1e9` has ULP <= 2^-22 < 2.4e-7, so `|scaled - rounded| < 0.4999`
        // guarantees exact `abs * 1000` cannot cross any `.5` rounding boundary.
        if (scaled - rounded).abs() < 0.4999 {
            let n = sum.to_bits() as u32;
            let whole = n / 1000;
            let frac = n % 1000;
            let mut buf = [0u8; 16];
            let mut pos = buf.len();
            let lo2 = ((frac % 100) * 2) as usize;
            pos -= 3;
            buf[pos] = b'0' + (frac / 100) as u8;
            buf[pos + 1] = DEC_DIGITS_LUT[lo2];
            buf[pos + 2] = DEC_DIGITS_LUT[lo2 + 1];
            pos -= 1;
            buf[pos] = b'.';
            let mut w = whole;
            while w >= 100 {
                let rem = ((w % 100) * 2) as usize;
                w /= 100;
                pos -= 2;
                buf[pos] = DEC_DIGITS_LUT[rem];
                buf[pos + 1] = DEC_DIGITS_LUT[rem + 1];
            }
            if w >= 10 {
                let rem = (w * 2) as usize;
                pos -= 2;
                buf[pos] = DEC_DIGITS_LUT[rem];
                buf[pos + 1] = DEC_DIGITS_LUT[rem + 1];
            } else {
                pos -= 1;
                buf[pos] = b'0' + w as u8;
            }
            if value.is_sign_negative() {
                pos -= 1;
                buf[pos] = b'-';
            }
            return writer.write_all(&buf[pos..]);
        }
    }
    write!(writer, "{value:.3}")
}

fn write_json_native_bpms<W: Write>(writer: &mut W, bpms: &[(f32, f32)]) -> io::Result<()> {
    writer.write_all(b"\"")?;
    write_native_bpms(writer, bpms)?;
    writer.write_all(b"\"")
}

fn write_json_number<W: Write>(writer: &mut W, key: &str, f: f64) -> io::Result<()> {
    if !f.is_finite() {
        return writer.write_all(b"null");
    }
    match key {
        "offset" => write_f64_fixed3(writer, f),
        "beat0_offset_seconds"
        | "beat0_group_offset_seconds"
        | "duration_seconds"
        | "max_nps"
        | "bpm_min"
        | "bpm_max"
        | "display_bpm_min"
        | "display_bpm_max"
        | "bpm" => write_json_raw_f64(writer, f),
        _ if f.to_bits() == 0 => writer.write_all(b"0.00"),
        _ => write_f64_fixed2(writer, f),
    }
}
struct JsonObjectWriter<'a, W> {
    writer: &'a mut W,
    indent: usize,
    first: bool,
}

impl<'a, W: Write> JsonObjectWriter<'a, W> {
    fn new(writer: &'a mut W, indent: usize) -> io::Result<Self> {
        writer.write_all(b"{\n")?;
        Ok(Self {
            writer,
            indent,
            first: true,
        })
    }

    #[inline(always)]
    fn begin_field(&mut self) -> io::Result<usize> {
        const COMMA_NL_SPACES: &[u8; 66] =
            b",\n                                                                ";
        let value_indent = self.indent + 2;
        if self.first {
            self.first = false;
            write_indent(self.writer, value_indent)?;
        } else if value_indent <= 64 {
            self.writer.write_all(&COMMA_NL_SPACES[..2 + value_indent])?;
        } else {
            self.writer.write_all(b",\n")?;
            write_indent(self.writer, value_indent)?;
        }
        Ok(value_indent)
    }

    fn field_with(
        &mut self,
        key: &'static str,
        write_value: impl FnOnce(&mut W, usize) -> io::Result<()>,
    ) -> io::Result<()> {
        let value_indent = self.begin_field()?;
        // Schema keys are fixed ASCII identifiers; custom names use escaping below.
        self.writer.write_all(b"\"")?;
        self.writer.write_all(key.as_bytes())?;
        self.writer.write_all(b"\": ")?;
        write_value(self.writer, value_indent)
    }
    fn field_string(&mut self, key: &'static str, value: &str) -> io::Result<()> {
        self.field_with(key, |writer, _| write_json_string(writer, value))
    }

    fn field_i32_string(&mut self, key: &'static str, value: i32) -> io::Result<()> {
        self.field_with(key, |writer, _| {
            writer.write_all(b"\"")?;
            write_i32(writer, value)?;
            writer.write_all(b"\"")
        })
    }

    fn field_f64(&mut self, key: &'static str, value: f64) -> io::Result<()> {
        self.field_with(key, |writer, _| write_json_number(writer, key, value))
    }

    fn field_u32(&mut self, key: &'static str, value: u32) -> io::Result<()> {
        self.field_with(key, |writer, _| write_u32(writer, value))
    }

    fn field_bool(&mut self, key: &'static str, value: bool) -> io::Result<()> {
        self.field_with(key, |writer, _| {
            writer.write_all(if value { b"true" } else { b"false" })
        })
    }

    #[inline(always)]
    fn finish(self) -> io::Result<()> {
        const NL_SPACES: &[u8; 65] =
            b"\n                                                                ";
        if !self.first {
            if self.indent <= 64 {
                self.writer.write_all(&NL_SPACES[..=self.indent])?;
                return self.writer.write_all(b"}");
            }
            self.writer.write_all(b"\n")?;
        }
        write_indent(self.writer, self.indent)?;
        self.writer.write_all(b"}")
    }
}

fn write_json_u32_object<W: Write>(
    writer: &mut W,
    indent: usize,
    fields: &[(&'static str, u32)],
) -> io::Result<()> {
    let mut object = JsonObjectWriter::new(writer, indent)?;
    for &(key, value) in fields {
        object.field_u32(key, value)?;
    }
    object.finish()
}

#[inline(always)]
fn write_u32<W: Write>(writer: &mut W, value: u32) -> io::Result<()> {
    let mut buffer = [0u8; 12];
    let start = fmt_u32_into(value, &mut buffer);
    writer.write_all(&buffer[start..])
}

fn write_json_chart_info<W: Write>(
    writer: &mut W,
    chart: &ChartSummary,
    indent: usize,
) -> io::Result<()> {
    let mut object = JsonObjectWriter::new(writer, indent)?;
    object.field_string("step_type", &chart.step_type_str)?;
    object.field_string("difficulty", &chart.difficulty_str)?;
    object.field_f64("tier_bpm", chart.tier_bpm)?;
    object.field_string("rating", &chart.rating_str)?;
    object.field_f64("matrix_rating", chart.matrix_rating)?;
    object.field_string("step_artists", &chart.step_artist_str)?;
    object.field_string("tech_notation", &chart.tech_notation_str)?;
    object.field_string("sha1", &chart.short_hash)?;
    object.field_string("bpm_neutral_sha1", &chart.bpm_neutral_hash)?;
    object.finish()
}

fn write_json_arrow_stats<W: Write>(
    writer: &mut W,
    chart: &ChartSummary,
    indent: usize,
) -> io::Result<()> {
    let (mines_judgable, _) = chart_mine_fake_counts(chart);
    write_json_u32_object(
        writer,
        indent,
        &[
            ("total_arrows", chart.stats.total_arrows),
            ("left_arrows", chart.stats.left),
            ("down_arrows", chart.stats.down),
            ("up_arrows", chart.stats.up),
            ("right_arrows", chart.stats.right),
            ("total_steps", chart.stats.total_steps),
            ("jumps", chart.stats.jumps),
            ("hands", chart.stats.hands),
            ("holds", chart.stats.holds),
            ("rolls", chart.stats.rolls),
            ("mines", mines_judgable),
        ],
    )
}

fn write_json_gimmicks<W: Write>(
    writer: &mut W,
    chart: &ChartSummary,
    simfile: &SimfileSummary,
    indent: usize,
) -> io::Result<()> {
    let (_, fakes) = chart_mine_fake_counts(chart);
    let allow_steps_timing = steps_timing_allowed(simfile.ssc_version, simfile.timing_format);
    let stops = chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_stops.as_deref(),
        &simfile.normalized_stops,
    );
    let delays = chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_delays.as_deref(),
        &simfile.normalized_delays,
    );
    let warps = chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_warps.as_deref(),
        &simfile.normalized_warps,
    );
    let speeds = chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_speeds.as_deref(),
        &simfile.normalized_speeds,
    );
    let scrolls = chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_scrolls.as_deref(),
        &simfile.normalized_scrolls,
    );
    write_json_u32_object(
        writer,
        indent,
        &[
            ("lifts", chart.stats.lifts),
            ("fakes", fakes),
            ("stops_freezes", count_timing_segments(stops)),
            ("speeds", count_gimmick_speed_segments(speeds)),
            ("scrolls", count_gimmick_scroll_segments(scrolls)),
            ("delays", count_timing_segments(delays)),
            ("warps", count_timing_segments(warps)),
        ],
    )
}

fn write_json_stream_segment<W: Write>(
    writer: &mut W,
    indent: usize,
    start: usize,
    end: usize,
    is_break: bool,
) -> io::Result<()> {
    let mut object = JsonObjectWriter::new(writer, indent)?;
    object.field_u32("stream_start", start as u32)?;
    object.field_u32("stream_end", end as u32)?;
    object.field_bool("is_break", is_break)?;
    object.finish()
}

fn write_json_stream_sequences<W: Write>(
    writer: &mut W,
    measures: &[usize],
    indent: usize,
) -> io::Result<()> {
    writer.write_all(b"[")?;
    let item_indent = indent + 2;
    let mut first = true;
    visit_stream_sequences(measures, |segment| {
        if first {
            writer.write_all(b"\n")?;
            first = false;
        } else {
            writer.write_all(b",\n")?;
        }
        write_indent(writer, item_indent)?;
        write_json_stream_segment(
            writer,
            item_indent,
            segment.start,
            segment.end,
            segment.is_break,
        )
    })?;
    if first {
        return writer.write_all(b"]");
    }
    writer.write_all(b"\n")?;
    write_indent(writer, indent)?;
    writer.write_all(b"]")
}

fn write_json_stream_info<W: Write>(
    writer: &mut W,
    chart: &ChartSummary,
    indent: usize,
) -> io::Result<()> {
    let total_stream = chart.total_streams;
    let total_break = chart.stream_counts.total_breaks;
    let (stream_percent, adj_stream_percent, break_percent) =
        compute_stream_percentages(total_stream, total_break, chart.total_measures);

    let mut object = JsonObjectWriter::new(writer, indent)?;
    object.field_u32("total_streams", total_stream)?;
    object.field_u32("16th_streams", chart.stream_counts.run16_streams)?;
    object.field_u32("20th_streams", chart.stream_counts.run20_streams)?;
    object.field_u32("24th_streams", chart.stream_counts.run24_streams)?;
    object.field_u32("32nd_streams", chart.stream_counts.run32_streams)?;
    object.field_u32("total_breaks", total_break)?;
    object.field_u32("sn_breaks", chart.stream_counts.sn_breaks)?;
    object.field_f64("stream_percent", stream_percent)?;
    object.field_f64("adj_stream_percent", adj_stream_percent)?;
    object.field_f64("break_percent", break_percent)?;
    object.field_with("stream_sequences", |writer, indent| {
        write_json_stream_sequences(writer, &chart.measure_densities, indent)
    })?;
    object.finish()
}

fn write_json_sn_breakdown<W: Write>(
    writer: &mut W,
    chart: &ChartSummary,
    indent: usize,
) -> io::Result<()> {
    let mut object = JsonObjectWriter::new(writer, indent)?;
    object.field_string("sn_detailed_breakdown", &chart.sn_detailed_breakdown)?;
    object.field_string("sn_partial_breakdown", &chart.sn_partial_breakdown)?;
    object.field_string("sn_simple_breakdown", &chart.sn_simple_breakdown)?;
    object.finish()
}

fn write_json_stream_breakdown<W: Write>(
    writer: &mut W,
    chart: &ChartSummary,
    indent: usize,
) -> io::Result<()> {
    let mut object = JsonObjectWriter::new(writer, indent)?;
    object.field_string("detailed_breakdown", &chart.detailed_breakdown)?;
    object.field_string("partial_breakdown", &chart.partial_breakdown)?;
    object.field_string("simple_breakdown", &chart.simple_breakdown)?;
    object.finish()
}

fn write_json_mono_candle_stats<W: Write>(
    writer: &mut W,
    chart: &ChartSummary,
    indent: usize,
) -> io::Result<()> {
    let left = count(&chart.detected_patterns, PatternVariant::CandleLeft);
    let right = count(&chart.detected_patterns, PatternVariant::CandleRight);
    let mut object = JsonObjectWriter::new(writer, indent)?;
    object.field_u32("total_candles", left + right)?;
    object.field_u32("left_foot_candles", left)?;
    object.field_u32("right_foot_candles", right)?;
    object.field_f64("candles_percent", chart.candle_percent)?;
    object.field_u32("total_mono", chart.mono_total)?;
    object.field_u32("left_face_mono", chart.facing_left)?;
    object.field_u32("right_face_mono", chart.facing_right)?;
    object.field_f64("mono_percent", chart.mono_percent)?;
    object.finish()
}

fn write_json_tech_counts<W: Write>(
    writer: &mut W,
    chart: &ChartSummary,
    indent: usize,
) -> io::Result<()> {
    write_json_u32_object(
        writer,
        indent,
        &[
            ("crossovers", chart.tech_counts.crossovers),
            ("footswitches", chart.tech_counts.footswitches),
            ("up_footswitches", chart.tech_counts.up_footswitches),
            ("down_footswitches", chart.tech_counts.down_footswitches),
            ("sideswitches", chart.tech_counts.sideswitches),
            ("jacks", chart.tech_counts.jacks),
            ("brackets", chart.tech_counts.brackets),
            ("doublesteps", chart.tech_counts.doublesteps),
        ],
    )
}

// Formats finite `f64` values that are exact integers or exact rationals `n / 1_000_000`
// with `|value| < 1_000_000` identically to Rust's shortest-decimal `Display`, bypassing
// `core::fmt::float`. Preserves `-0.0` by returning `None`.
#[inline]
fn format_fixed6_shortest(value: f64, buf: &mut [u8; 24]) -> Option<&[u8]> {
    if value.to_bits() == 0 {
        buf[0] = b'0';
        return Some(&buf[..1]);
    }
    if !value.is_finite() || value == 0.0 {
        return None;
    }
    let neg = value < 0.0;
    let abs = if neg { -value } else { value };
    if abs >= 1_000_000.0 {
        return None;
    }
    let int_val = abs as u32;
    if f64::from(int_val) == abs {
        let mut pos = buf.len();
        let mut v = int_val;
        loop {
            pos -= 1;
            buf[pos] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        if neg {
            pos -= 1;
            buf[pos] = b'-';
        }
        return Some(&buf[pos..]);
    }
    // Every two distinct <=12-digit decimals differ by >= 1e-12 relative (> 4500 * f64 ULP),
    // and both `scaled < 10^12 < 2^53` and `1_000_000 < 2^53` are exact in `f64`, so
    // `(scaled as f64) / 1_000_000.0 == abs` guarantees `scaled / 1_000_000` (trimmed of
    // trailing fractional zeros) is the exact shortest round-trip decimal.
    let scaled = (abs * 1_000_000.0 + 0.5) as u64;
    if scaled == 0 || (scaled as f64) / 1_000_000.0 != abs {
        return None;
    }
    let whole = (scaled / 1_000_000) as u32;
    let mut frac = (scaled % 1_000_000) as u32;
    let mut pos = buf.len();
    if frac != 0 {
        let mut digits = 6u32;
        while frac.is_multiple_of(10) {
            frac /= 10;
            digits -= 1;
        }
        for _ in 0..digits {
            pos -= 1;
            buf[pos] = b'0' + (frac % 10) as u8;
            frac /= 10;
        }
        pos -= 1;
        buf[pos] = b'.';
    }
    let mut v = whole;
    loop {
        pos -= 1;
        buf[pos] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    Some(&buf[pos..])
}

fn write_json_raw_f64<W: Write>(writer: &mut W, value: f64) -> io::Result<()> {
    let mut buf = [0u8; 24];
    if let Some(text) = format_fixed6_shortest(value, &mut buf) {
        writer.write_all(text)
    } else if value.is_finite() {
        write!(writer, "{value}")
    } else {
        writer.write_all(b"null")
    }
}

fn write_json_scalar_iter<W: Write, T>(
    writer: &mut W,
    values: impl IntoIterator<Item = T>,
    mut write_value: impl FnMut(&mut W, T) -> io::Result<()>,
) -> io::Result<()> {
    writer.write_all(b"[")?;
    for (idx, value) in values.into_iter().enumerate() {
        if idx != 0 {
            writer.write_all(b", ")?;
        }
        write_value(writer, value)?;
    }
    writer.write_all(b"]")
}

fn write_json_multiline_array<W: Write>(
    writer: &mut W,
    len: usize,
    indent: usize,
    mut write_value: impl FnMut(&mut W, usize, usize) -> io::Result<()>,
) -> io::Result<()> {
    if len == 0 {
        return writer.write_all(b"[]");
    }
    writer.write_all(b"[\n")?;
    let item_indent = indent + 2;
    for idx in 0..len {
        if idx != 0 {
            writer.write_all(b",\n")?;
        }
        write_indent(writer, item_indent)?;
        write_value(writer, idx, item_indent)?;
    }
    writer.write_all(b"\n")?;
    write_indent(writer, indent)?;
    writer.write_all(b"]")
}

fn write_json_pair_iter<W: Write>(
    writer: &mut W,
    values: impl IntoIterator<Item = (f64, f64)>,
    indent: usize,
) -> io::Result<()> {
    let mut values = values.into_iter().peekable();
    if values.peek().is_none() {
        return writer.write_all(b"[]");
    }

    writer.write_all(b"[\n")?;
    let item_indent = indent + 2;
    for (index, (a, b)) in values.enumerate() {
        if index != 0 {
            writer.write_all(b",\n")?;
        }
        write_indent(writer, item_indent)?;
        writer.write_all(b"[")?;
        write_json_raw_f64(writer, a)?;
        writer.write_all(b", ")?;
        write_json_raw_f64(writer, b)?;
        writer.write_all(b"]")?;
    }
    writer.write_all(b"\n")?;
    write_indent(writer, indent)?;
    writer.write_all(b"]")
}

fn write_json_speed_iter<W: Write>(
    writer: &mut W,
    values: impl IntoIterator<Item = (f64, f64, f64, i32)>,
    indent: usize,
) -> io::Result<()> {
    let mut values = values.into_iter().peekable();
    if values.peek().is_none() {
        return writer.write_all(b"[]");
    }

    writer.write_all(b"[\n")?;
    let item_indent = indent + 2;
    for (index, (beat, ratio, delay, unit)) in values.enumerate() {
        if index != 0 {
            writer.write_all(b",\n")?;
        }
        write_indent(writer, item_indent)?;
        writer.write_all(b"[")?;
        write_json_raw_f64(writer, beat)?;
        writer.write_all(b", ")?;
        write_json_raw_f64(writer, ratio)?;
        writer.write_all(b", ")?;
        write_json_raw_f64(writer, delay)?;
        writer.write_all(b", ")?;
        write_i32(writer, unit)?;
        writer.write_all(b"]")?;
    }
    writer.write_all(b"\n")?;
    write_indent(writer, indent)?;
    writer.write_all(b"]")
}

fn write_json_native_speeds<W: Write>(
    writer: &mut W,
    speeds: &[(f32, f32, f32, SpeedUnit)],
    indent: usize,
) -> io::Result<()> {
    if speeds.is_empty() {
        return write_json_speed_iter(writer, [(0.0, 1.0, 0.0, 0)], indent);
    }

    writer.write_all(b"[\n")?;
    let item_indent = indent + 2;
    for (index, &(beat, ratio, delay, unit)) in speeds.iter().enumerate() {
        if index != 0 {
            writer.write_all(b",\n")?;
        }
        write_indent(writer, item_indent)?;
        writer.write_all(b"[")?;
        write_json_raw_f64(writer, timing_fixed_6(f64::from(beat)))?;
        writer.write_all(b", ")?;
        write_json_raw_f64(writer, timing_fixed_6(f64::from(ratio)))?;
        writer.write_all(b", ")?;
        write_json_raw_f64(writer, timing_fixed_6(f64::from(delay)))?;
        writer.write_all(if unit == SpeedUnit::Seconds {
            b", 1]"
        } else {
            b", 0]"
        })?;
    }
    writer.write_all(b"\n")?;
    write_indent(writer, indent)?;
    writer.write_all(b"]")
}

fn write_json_native_scrolls<W: Write>(
    writer: &mut W,
    scrolls: &[(f32, f32)],
    indent: usize,
) -> io::Result<()> {
    if scrolls.is_empty() {
        return write_json_pair_iter(writer, [(0.0, 1.0)], indent);
    }

    writer.write_all(b"[\n")?;
    let item_indent = indent + 2;
    for (index, &(beat, ratio)) in scrolls.iter().enumerate() {
        if index != 0 {
            writer.write_all(b",\n")?;
        }
        write_indent(writer, item_indent)?;
        writer.write_all(b"[")?;
        write_json_raw_f64(writer, timing_fixed_6(f64::from(beat)))?;
        writer.write_all(b", ")?;
        write_json_raw_f64(writer, timing_fixed_6(f64::from(ratio)))?;
        writer.write_all(b"]")?;
    }
    writer.write_all(b"\n")?;
    write_indent(writer, indent)?;
    writer.write_all(b"]")
}

// JSON field order is part of the report contract and is kept visible here.
#[allow(clippy::too_many_lines)]
fn write_json_timing<W: Write>(
    writer: &mut W,
    chart: &ChartSummary,
    simfile: &SimfileSummary,
    indent: usize,
) -> io::Result<()> {
    let timing = &chart.timing_segments;
    let beat0_offset_seconds =
        timing_fixed_6(chart.chart_offset_seconds + f64::from(timing.beat0_offset_adjust));
    let beat0_group_offset_seconds = 0.0;
    let (bpm_min_raw, bpm_max_raw) = actual_bpm_range_raw_f32(&timing.bpms);
    let tables = build_timing_text_tables(chart, simfile);
    let time_signatures = tables.time_signatures.as_slice();
    let labels = tables.labels.as_slice();
    let tickcounts = tables.tickcounts.as_slice();
    let combos = tables.combos.as_slice();

    let bpm_min = round_sig_figs_6(round_sig_figs_itg(bpm_min_raw));
    let bpm_max = round_sig_figs_6(round_sig_figs_itg(bpm_max_raw));
    let display_tag = chart
        .chart_display_bpm
        .as_deref()
        .filter(|s| !s.trim().is_empty());
    let (display_bpm_min_raw, display_bpm_max_raw) =
        resolve_display_bpm_bounds(display_tag, bpm_min_raw, bpm_max_raw, 1.0);
    let display_bpm_min = round_sig_figs_6(round_sig_figs_itg(display_bpm_min_raw));
    let display_bpm_max = round_sig_figs_6(round_sig_figs_itg(display_bpm_max_raw));
    let hash_bpms_cached = chart
        .chart_bpms_norm
        .as_deref()
        .filter(|value| !value.is_empty());
    let hash_bpms_owned = hash_bpms_cached
        .is_none()
        .then(|| chart.chart_bpms.as_deref().map(normalize_float_digits))
        .flatten()
        .filter(|value| !value.is_empty());
    let hash_bpms = hash_bpms_cached
        .or(hash_bpms_owned.as_deref())
        .unwrap_or(&simfile.normalized_bpms);

    let mut object = JsonObjectWriter::new(writer, indent)?;
    object.field_f64("beat0_offset_seconds", beat0_offset_seconds)?;
    object.field_f64("beat0_group_offset_seconds", beat0_group_offset_seconds)?;
    object.field_string("hash_bpms", hash_bpms)?;
    object.field_with("bpms_formatted", |writer, _| {
        write_json_native_bpms(writer, &timing.bpms)
    })?;
    object.field_f64("bpm_min", bpm_min)?;
    object.field_f64("bpm_max", bpm_max)?;
    object.field_with("display_bpm", |writer, _| {
        writer.write_all(b"\"")?;
        write_f64_fixed0(writer, display_bpm_min_raw)?;
        if display_bpm_min_raw != display_bpm_max_raw {
            writer.write_all(b" - ")?;
            write_f64_fixed0(writer, display_bpm_max_raw)?;
        }
        writer.write_all(b"\"")
    })?;
    object.field_f64("display_bpm_min", display_bpm_min)?;
    object.field_f64("display_bpm_max", display_bpm_max)?;
    object.field_with("bpms", |writer, indent| {
        write_json_pair_iter(
            writer,
            timing.bpms.iter().map(|(beat, bpm)| {
                (
                    timing_fixed_6(f64::from(*beat)),
                    timing_fixed_6(roundtrip_bpm_itg(f64::from(*bpm))),
                )
            }),
            indent,
        )
    })?;
    object.field_with("stops", |writer, indent| {
        write_json_pair_iter(
            writer,
            timing.stops.iter().map(|(beat, duration)| {
                (
                    timing_fixed_6(f64::from(*beat)),
                    timing_fixed_6(f64::from(*duration)),
                )
            }),
            indent,
        )
    })?;
    object.field_with("delays", |writer, indent| {
        write_json_pair_iter(
            writer,
            timing.delays.iter().map(|(beat, duration)| {
                (
                    timing_fixed_6(f64::from(*beat)),
                    timing_fixed_6(f64::from(*duration)),
                )
            }),
            indent,
        )
    })?;
    object.field_with("time_signatures", |writer, indent| {
        write_json_multiline_array(writer, time_signatures.len(), indent, |writer, idx, _| {
            let (beat, numerator, denominator) = time_signatures[idx];
            writer.write_all(b"[")?;
            write_json_raw_f64(writer, beat)?;
            writer.write_all(b", ")?;
            write_i32(writer, numerator)?;
            writer.write_all(b", ")?;
            write_i32(writer, denominator)?;
            writer.write_all(b"]")
        })
    })?;
    object.field_with("warps", |writer, indent| {
        write_json_pair_iter(
            writer,
            timing.warps.iter().map(|(beat, length)| {
                (
                    timing_fixed_6(f64::from(*beat)),
                    timing_fixed_6(f64::from(*length)),
                )
            }),
            indent,
        )
    })?;
    object.field_with("labels", |writer, indent| {
        write_json_multiline_array(writer, labels.len(), indent, |writer, idx, _| {
            let &(beat, label) = &labels[idx];
            writer.write_all(b"[")?;
            write_json_raw_f64(writer, beat)?;
            writer.write_all(b", ")?;
            write_json_string(writer, label)?;
            writer.write_all(b"]")
        })
    })?;
    object.field_with("tickcounts", |writer, indent| {
        write_json_multiline_array(writer, tickcounts.len(), indent, |writer, idx, _| {
            let (beat, count) = tickcounts[idx];
            writer.write_all(b"[")?;
            write_json_raw_f64(writer, beat)?;
            writer.write_all(b", ")?;
            write_i32(writer, count)?;
            writer.write_all(b"]")
        })
    })?;
    object.field_with("combos", |writer, indent| {
        write_json_multiline_array(writer, combos.len(), indent, |writer, idx, _| {
            let (beat, combo, miss) = combos[idx];
            writer.write_all(b"[")?;
            write_json_raw_f64(writer, beat)?;
            writer.write_all(b", ")?;
            write_i32(writer, combo)?;
            writer.write_all(b", ")?;
            write_i32(writer, miss)?;
            writer.write_all(b"]")
        })
    })?;
    object.field_with("speeds", |writer, indent| {
        write_json_native_speeds(writer, &timing.speeds, indent)
    })?;
    object.field_with("scrolls", |writer, indent| {
        write_json_native_scrolls(writer, &timing.scrolls, indent)
    })?;
    object.field_with("fakes", |writer, indent| {
        write_json_pair_iter(
            writer,
            timing.fakes.iter().map(|(beat, length)| {
                (
                    timing_fixed_6(f64::from(*beat)),
                    timing_fixed_6(f64::from(*length)),
                )
            }),
            indent,
        )
    })?;
    object.field_f64("duration_seconds", chart.duration_seconds)?;
    object.finish()
}

fn write_json_spacing<W: Write>(writer: &mut W, chart: &ChartSummary) -> io::Result<()> {
    let lanes = crate::step_type_lanes(&chart.step_type_str);
    let mut storage = [MaybeUninit::<u8>::uninit(); 1024];
    let mut out = StackWriter::new(writer, &mut storage);
    out.push_byte(b'[')?;
    let mut first = true;
    visit_measure_spacing(&chart.minimized_note_data, lanes, |value| {
        let bytes: &[u8] = match (first, value) {
            (true, true) => b"true",
            (true, false) => b"false",
            (false, true) => b", true",
            (false, false) => b", false",
        };
        first = false;
        out.push_bytes(bytes)
    })?;
    out.push_byte(b']')?;
    out.flush()
}

fn write_nps_values<W: Write>(writer: &mut W, values: &[f64]) -> io::Result<()> {
    // Constant-density streams can have thousands of identical decimal
    // values. Format once per run, preserving the sign of zero.
    let mut out_storage = [MaybeUninit::<u8>::uninit(); 1024];
    let mut out = StackWriter::new(writer, &mut out_storage);
    out.push_byte(b'[')?;
    let mut first = true;
    let mut num_buf = [0u8; 24];
    for run in values.chunk_by(|a, b| a.to_bits() == b.to_bits()) {
        let value = run[0];
        if let Some(formatted) = format_fixed6_shortest(value, &mut num_buf) {
            if !first {
                out.push_bytes(b", ")?;
            }
            first = false;
            out.push_bytes(formatted)?;
            if run.len() > 1 {
                let mut rep = [0u8; 26];
                rep[0] = b',';
                rep[1] = b' ';
                let rep_len = 2 + formatted.len();
                rep[2..rep_len].copy_from_slice(formatted);
                let repeated = &rep[..rep_len];
                for _ in &run[1..] {
                    out.push_bytes(repeated)?;
                }
            }
            continue;
        }
        if !first {
            out.push_bytes(b", ")?;
        }
        first = false;
        // Even the smallest negative subnormal fits in 327 characters.
        let mut storage = [MaybeUninit::<u8>::uninit(); 330];
        let mut text = StackText::new(&mut storage);
        let repeated = if value.is_finite() {
            write!(&mut text, ", {value}").expect("space for finite f64");
            text.as_bytes()
        } else {
            b", null"
        };
        out.push_bytes(&repeated[2..])?;
        for _ in &run[1..] {
            out.push_bytes(repeated)?;
        }
    }
    out.push_byte(b']')?;
    out.flush()
}

fn write_json_u32_array<W: Write>(writer: &mut W, values: &[usize]) -> io::Result<()> {
    let mut out_storage = [MaybeUninit::<u8>::uninit(); 1024];
    let mut out = StackWriter::new(writer, &mut out_storage);
    out.push_byte(b'[')?;
    let mut buf = [0u8; 12];
    for (idx, &raw) in values.iter().enumerate() {
        let mut start = fmt_u32_into(raw as u32, &mut buf);
        if idx != 0 {
            start -= 2;
            buf[start] = b',';
            buf[start + 1] = b' ';
        }
        out.push_bytes(&buf[start..])?;
    }
    out.push_byte(b']')?;
    out.flush()
}

fn write_json_nps<W: Write>(writer: &mut W, chart: &ChartSummary, indent: usize) -> io::Result<()> {
    let mut object = JsonObjectWriter::new(writer, indent)?;
    object.field_f64("max_nps", chart.max_nps)?;
    object.field_f64("median_nps", chart.median_nps)?;
    object.field_with("notes_per_measure", |writer, _| {
        write_json_u32_array(writer, &chart.measure_densities)
    })?;
    object.field_with("nps_per_measure", |writer, _| {
        write_nps_values(writer, &chart.measure_nps_vec)
    })?;
    object.field_with("equally_spaced_per_measure", |writer, _| {
        write_json_spacing(writer, chart)
    })?;
    object.finish()
}

// JSON field order is part of the report contract and is kept visible here.
#[allow(clippy::too_many_lines)]
fn write_json_pattern_counts<W: Write>(
    writer: &mut W,
    chart: &ChartSummary,
    indent: usize,
) -> io::Result<()> {
    let mut object = JsonObjectWriter::new(writer, indent)?;

    let boxes = compute_box_parts(&chart.detected_patterns);
    let corner_boxes = boxes.ld + boxes.lu + boxes.rd + boxes.ru;
    object.field_with("boxes", |writer, indent| {
        write_json_u32_object(
            writer,
            indent,
            &[
                ("total_boxes", boxes.lr + boxes.ud + corner_boxes),
                ("lr_boxes", boxes.lr),
                ("ud_boxes", boxes.ud),
                ("corner_boxes", corner_boxes),
                ("ld_boxes", boxes.ld),
                ("lu_boxes", boxes.lu),
                ("rd_boxes", boxes.rd),
                ("ru_boxes", boxes.ru),
            ],
        )
    })?;

    object.field_with("anchors", |writer, indent| {
        write_json_u32_object(
            writer,
            indent,
            &[
                (
                    "total_anchors",
                    chart.anchor_left + chart.anchor_down + chart.anchor_up + chart.anchor_right,
                ),
                ("left_anchors", chart.anchor_left),
                ("down_anchors", chart.anchor_down),
                ("up_anchors", chart.anchor_up),
                ("right_anchors", chart.anchor_right),
            ],
        )
    })?;

    let towers = compute_tower_parts(&chart.detected_patterns);
    let corner_towers = towers.ld + towers.lu + towers.rd + towers.ru;
    object.field_with("towers", |writer, indent| {
        write_json_u32_object(
            writer,
            indent,
            &[
                ("total_towers", towers.lr + towers.ud + corner_towers),
                ("lr_towers", towers.lr),
                ("ud_towers", towers.ud),
                ("corner_towers", corner_towers),
                ("ld_towers", towers.ld),
                ("lu_towers", towers.lu),
                ("rd_towers", towers.rd),
                ("ru_towers", towers.ru),
            ],
        )
    })?;

    let triangles = compute_triangle_parts(&chart.detected_patterns);
    object.field_with("triangles", |writer, indent| {
        write_json_u32_object(
            writer,
            indent,
            &[
                (
                    "total_triangles",
                    triangles.ldl + triangles.lul + triangles.rdr + triangles.rur,
                ),
                ("ldl_triangles", triangles.ldl),
                ("lul_triangles", triangles.lul),
                ("rdr_triangles", triangles.rdr),
                ("rur_triangles", triangles.rur),
            ],
        )
    })?;

    let stairs = compute_stair_parts(
        &chart.detected_patterns,
        PatternVariant::StaircaseLeft,
        PatternVariant::StaircaseRight,
        PatternVariant::StaircaseInvLeft,
        PatternVariant::StaircaseInvRight,
    );
    let alt_stairs = compute_stair_parts(
        &chart.detected_patterns,
        PatternVariant::AltStaircasesLeft,
        PatternVariant::AltStaircasesRight,
        PatternVariant::AltStaircasesInvLeft,
        PatternVariant::AltStaircasesInvRight,
    );
    let double_stairs = compute_stair_parts(
        &chart.detected_patterns,
        PatternVariant::DStaircaseLeft,
        PatternVariant::DStaircaseRight,
        PatternVariant::DStaircaseInvLeft,
        PatternVariant::DStaircaseInvRight,
    );
    object.field_with("staircases", |writer, indent| {
        write_json_u32_object(
            writer,
            indent,
            &[
                (
                    "total_staircases",
                    stairs.left + stairs.right + stairs.left_inv + stairs.right_inv,
                ),
                ("left_staircases", stairs.left),
                ("right_staircases", stairs.right),
                ("left_inv_staircases", stairs.left_inv),
                ("right_inv_staircases", stairs.right_inv),
                (
                    "total_alt_staircases",
                    alt_stairs.left + alt_stairs.right + alt_stairs.left_inv + alt_stairs.right_inv,
                ),
                ("left_alt_staircases", alt_stairs.left),
                ("right_alt_staircases", alt_stairs.right),
                ("left_inv_alt_staircases", alt_stairs.left_inv),
                ("right_inv_alt_staircases", alt_stairs.right_inv),
                (
                    "total_double_staircases",
                    double_stairs.left
                        + double_stairs.right
                        + double_stairs.left_inv
                        + double_stairs.right_inv,
                ),
                ("left_double_staircases", double_stairs.left),
                ("right_double_staircases", double_stairs.right),
                ("left_inv_double_staircases", double_stairs.left_inv),
                ("right_inv_double_staircases", double_stairs.right_inv),
            ],
        )
    })?;

    let sweeps = compute_sweep_parts(
        &chart.detected_patterns,
        PatternVariant::SweepLeft,
        PatternVariant::SweepRight,
        PatternVariant::SweepInvLeft,
        PatternVariant::SweepInvRight,
    );
    object.field_with("sweeps", |writer, indent| {
        write_json_u32_object(
            writer,
            indent,
            &[
                (
                    "total_sweeps",
                    sweeps.left + sweeps.right + sweeps.left_inv + sweeps.right_inv,
                ),
                ("left_sweeps", sweeps.left),
                ("right_sweeps", sweeps.right),
                ("left_inv_sweeps", sweeps.left_inv),
                ("right_inv_sweeps", sweeps.right_inv),
            ],
        )
    })?;

    let candle_sweeps = compute_sweep_parts(
        &chart.detected_patterns,
        PatternVariant::SweepCandleLeft,
        PatternVariant::SweepCandleRight,
        PatternVariant::SweepCandleInvLeft,
        PatternVariant::SweepCandleInvRight,
    );
    object.field_with("candle_sweeps", |writer, indent| {
        write_json_u32_object(
            writer,
            indent,
            &[
                (
                    "total_candle_sweeps",
                    candle_sweeps.left
                        + candle_sweeps.right
                        + candle_sweeps.left_inv
                        + candle_sweeps.right_inv,
                ),
                ("left_candle_sweeps", candle_sweeps.left),
                ("right_candle_sweeps", candle_sweeps.right),
                ("left_inv_candle_sweeps", candle_sweeps.left_inv),
                ("right_inv_candle_sweeps", candle_sweeps.right_inv),
            ],
        )
    })?;

    {
        let mut write_quad = |key: &'static str,
                              total_key: &'static str,
                              left_key: &'static str,
                              right_key: &'static str,
                              left_inv_key: &'static str,
                              right_inv_key: &'static str,
                              values: SimpleQuadParts|
         -> io::Result<()> {
            object.field_with(key, |writer, indent| {
                write_json_u32_object(
                    writer,
                    indent,
                    &[
                        (total_key, values.a + values.b + values.c + values.d),
                        (left_key, values.a),
                        (right_key, values.b),
                        (left_inv_key, values.c),
                        (right_inv_key, values.d),
                    ],
                )
            })
        };

        write_quad(
            "copters",
            "total_copters",
            "left_copters",
            "right_copters",
            "left_inv_copters",
            "right_inv_copters",
            compute_simple_quad_parts(
                &chart.detected_patterns,
                PatternVariant::CopterLeft,
                PatternVariant::CopterRight,
                PatternVariant::CopterInvLeft,
                PatternVariant::CopterInvRight,
            ),
        )?;
        write_quad(
            "spirals",
            "total_spirals",
            "left_spirals",
            "right_spirals",
            "left_inv_spirals",
            "right_inv_spirals",
            compute_simple_quad_parts(
                &chart.detected_patterns,
                PatternVariant::SpiralLeft,
                PatternVariant::SpiralRight,
                PatternVariant::SpiralInvLeft,
                PatternVariant::SpiralInvRight,
            ),
        )?;
        write_quad(
            "turbo_candles",
            "total_turbo_candles",
            "left_turbo_candles",
            "right_turbo_candles",
            "left_inv_turbo_candles",
            "right_inv_turbo_candles",
            compute_simple_quad_parts(
                &chart.detected_patterns,
                PatternVariant::TurboCandleLeft,
                PatternVariant::TurboCandleRight,
                PatternVariant::TurboCandleInvLeft,
                PatternVariant::TurboCandleInvRight,
            ),
        )?;
        write_quad(
            "hip_breakers",
            "total_hip_breakers",
            "left_hip_breakers",
            "right_hip_breakers",
            "left_inv_hip_breakers",
            "right_inv_hip_breakers",
            compute_simple_quad_parts(
                &chart.detected_patterns,
                PatternVariant::HipBreakerLeft,
                PatternVariant::HipBreakerRight,
                PatternVariant::HipBreakerInvLeft,
                PatternVariant::HipBreakerInvRight,
            ),
        )?;
        write_quad(
            "doritos",
            "total_doritos",
            "left_doritos",
            "right_doritos",
            "left_inv_doritos",
            "right_inv_doritos",
            compute_simple_quad_parts(
                &chart.detected_patterns,
                PatternVariant::DoritoLeft,
                PatternVariant::DoritoRight,
                PatternVariant::DoritoInvLeft,
                PatternVariant::DoritoInvRight,
            ),
        )?;
        write_quad(
            "luchis",
            "total_luchis",
            "left_du_luchis",
            "left_ud_luchis",
            "right_du_luchis",
            "right_ud_luchis",
            compute_simple_quad_parts(
                &chart.detected_patterns,
                PatternVariant::LuchiLeftDU,
                PatternVariant::LuchiLeftUD,
                PatternVariant::LuchiRightDU,
                PatternVariant::LuchiRightUD,
            ),
        )?;
    }

    if !chart.custom_patterns.is_empty() {
        object.field_with("custom_patterns", |writer, indent| {
            let mut custom = JsonObjectWriter::new(writer, indent)?;
            // Analysis deduplicates names and retains their stable input order,
            // matching serde_json's preserve_order map without rebuilding it.
            for pattern in &chart.custom_patterns {
                custom.begin_field()?;
                write_json_string(custom.writer, &pattern.pattern)?;
                custom.writer.write_all(b": ")?;
                write_u32(custom.writer, pattern.count)?;
            }
            custom.finish()
        })?;
    }
    object.finish()
}

fn write_json_chart<W: Write>(
    writer: &mut W,
    chart: &ChartSummary,
    simfile: &SimfileSummary,
    indent: usize,
) -> io::Result<()> {
    let mut object = JsonObjectWriter::new(writer, indent)?;
    object.field_with("chart_info", |writer, indent| {
        write_json_chart_info(writer, chart, indent)
    })?;
    object.field_with("arrow_stats", |writer, indent| {
        write_json_arrow_stats(writer, chart, indent)
    })?;
    object.field_with("gimmicks", |writer, indent| {
        write_json_gimmicks(writer, chart, simfile, indent)
    })?;
    object.field_with("timing", |writer, indent| {
        write_json_timing(writer, chart, simfile, indent)
    })?;
    object.field_with("stream_info", |writer, indent| {
        write_json_stream_info(writer, chart, indent)
    })?;
    object.field_with("nps", |writer, indent| {
        write_json_nps(writer, chart, indent)
    })?;
    object.field_with("breakdown", |writer, indent| {
        write_json_sn_breakdown(writer, chart, indent)
    })?;
    object.field_with("stream_breakdown", |writer, indent| {
        write_json_stream_breakdown(writer, chart, indent)
    })?;
    if simfile.pattern_counts_enabled {
        object.field_with("mono_candle_stats", |writer, indent| {
            write_json_mono_candle_stats(writer, chart, indent)
        })?;
        object.field_with("pattern_counts", |writer, indent| {
            write_json_pattern_counts(writer, chart, indent)
        })?;
    }
    if simfile.tech_counts_enabled {
        object.field_with("tech_counts", |writer, indent| {
            write_json_tech_counts(writer, chart, indent)
        })?;
    }
    object.finish()
}
/// Writes the complete JSON representation of a simfile analysis.
///
/// # Errors
///
/// Returns the first I/O error produced by `writer`.
pub fn write_json_all<W: Write>(simfile: &SimfileSummary, writer: &mut W) -> io::Result<()> {
    let mut storage = [MaybeUninit::<u8>::uninit(); 8192];
    let mut out = StackWriter::new(writer, &mut storage);
    write_json_all_inner(simfile, &mut out)?;
    out.flush()
}

fn write_json_all_inner<W: Write>(simfile: &SimfileSummary, writer: &mut W) -> io::Result<()> {
    let mut root = JsonObjectWriter::new(writer, 0)?;
    root.field_string("title", &simfile.title_str)?;
    root.field_string("subtitle", &simfile.subtitle_str)?;
    root.field_string("artist", &simfile.artist_str)?;
    root.field_string("title_trans", &simfile.titletranslit_str)?;
    root.field_string("subtitle_trans", &simfile.subtitletranslit_str)?;
    root.field_string("artist_trans", &simfile.artisttranslit_str)?;
    root.field_i32_string("length", simfile.total_length)?;
    if (simfile.min_bpm - simfile.max_bpm).abs() < f64::EPSILON {
        root.field_f64("bpm", simfile.min_bpm)?;
    } else {
        root.field_with("bpm", |writer, _| {
            writer.write_all(b"\"")?;
            write_f64_fixed0(writer, simfile.min_bpm)?;
            writer.write_all(b"-")?;
            write_f64_fixed0(writer, simfile.max_bpm)?;
            writer.write_all(b"\"")
        })?;
    }
    root.field_f64("min_bpm", simfile.min_bpm)?;
    root.field_f64("max_bpm", simfile.max_bpm)?;
    root.field_f64("average_bpm", simfile.average_bpm)?;
    root.field_f64("median_bpm", simfile.median_bpm)?;
    root.field_string("bpm_data", &simfile.normalized_bpms)?;
    root.field_f64("offset", simfile.offset)?;
    root.field_with("charts", |writer, indent| {
        write_json_multiline_array(
            writer,
            simfile.charts.len(),
            indent,
            |writer, idx, item_indent| {
                write_json_chart(writer, &simfile.charts[idx], simfile, item_indent)
            },
        )
    })?;
    root.finish()?;
    writer.write_all(b"\n")
}

const CSV_HEADER_BASE: &str = "Title,Subtitle,Artist,Title trans,Subtitle trans,Artist trans,Length,BPM,BPM Tier,min_bpm,max_bpm,average_bpm,median bpm,BPM-data,offset,file_md5_hash,step_type,difficulty,rating,step_artist,tech_notation,sha1_hash,bpm_neutral_hash,total_arrows,left_arrows,down_arrows,up_arrows,right_arrows,total_steps,jumps,hands,holds,rolls,mines,lifts,fakes,stops_freezes,delays,warps,speeds,scrolls,total_streams,16th_streams,20th_streams,24th_streams,32nd_streams,total_breaks,sn_breaks,stream_percent,adj_stream_percent,max_nps,median_nps,matrix_rating";
const CSV_HEADER_PATTERN_1: &str = "mono_total,total_candles,left_foot_candles,right_foot_candles,candles_percent,total_mono,left_face_mono,right_face_mono,mono_percent,total_boxes,lr_boxes,ud_boxes,corner_boxes,ld_boxes,lu_boxes,rd_boxes,ru_boxes,total_anchors,left_anchors,down_anchors,up_anchors,right_anchors";
const CSV_HEADER_BREAKDOWNS: &str = "sn_detailed_breakdown,sn_partial_breakdown,sn_simple_breakdown,detailed_breakdown,partial_breakdown,simple_breakdown";
const CSV_HEADER_PATTERN_2: &str = "total_towers,lr_towers,ud_towers,corner_towers,ld_towers,lu_towers,rd_towers,ru_towers,total_triangles,ldl_triangles,lul_triangles,rdr_triangles,rur_triangles";
const CSV_HEADER_TECH: &str = "crossovers,half_crossovers,full_crossovers,footswitches,up_footswitches,down_footswitches,sideswitches,jacks,brackets,doublesteps";
const CSV_HEADER_PATTERN_3: &str = "total staircases,left_staircases,right_staircases,left_inv_staircases,right_inv_staircases,total_alt_staircases,left_alt_staircases,right_alt_staircases,left_inv_alt_staircases,right_inv_alt_staircases,total_double_staircases,left_double_staircases,right_double_staircases,left_inv_double_staircases,right_inv_double_staircases,total_sweeps,left_sweeps,right_sweeps,left_inv_sweeps,right_inv_sweeps,total_candle_sweeps,left_candle_sweeps,right_candle_sweeps,left_inv_candle_sweeps,right_inv_candle_sweeps,total copters,left_copters,right_copters,left_inv_copters,right_inv_copters,total_spirals,left_spirals,right_spirals,left_inv_spirals,right_inv_spirals,total_turbo_candles,left_turbo_candles,right_turbo_candles,left_inv_turbo_candles,right_inv_turbo_candles,total_hip_breakers,left_hip_breakers,right_hip_breakers,left_inv_hip_breakers,right_inv_hip_breakers,total_doritos,left_doritos,right_doritos,left_inv_doritos,right_inv_doritos,total_luchis,left_du_luchis,left_ud_luchis,right_du_luchis,right_ud_luchis";

fn write_csv_all<W: Write>(writer: &mut W, simfile: &SimfileSummary) -> io::Result<()> {
    let mut storage = [MaybeUninit::<u8>::uninit(); 8192];
    let mut out = StackWriter::new(writer, &mut storage);
    write_csv_all_inner(&mut out, simfile)?;
    out.flush()
}

fn write_csv_all_inner<W: Write>(writer: &mut W, simfile: &SimfileSummary) -> io::Result<()> {
    writer.write_all(CSV_HEADER_BASE.as_bytes())?;
    if simfile.pattern_counts_enabled {
        writer.write_all(b",")?;
        writer.write_all(CSV_HEADER_PATTERN_1.as_bytes())?;
    }
    writer.write_all(b",")?;
    writer.write_all(CSV_HEADER_BREAKDOWNS.as_bytes())?;
    if simfile.pattern_counts_enabled {
        writer.write_all(b",")?;
        writer.write_all(CSV_HEADER_PATTERN_2.as_bytes())?;
    }
    if simfile.tech_counts_enabled {
        writer.write_all(b",")?;
        writer.write_all(CSV_HEADER_TECH.as_bytes())?;
    }
    if simfile.pattern_counts_enabled {
        writer.write_all(b",")?;
        writer.write_all(CSV_HEADER_PATTERN_3.as_bytes())?;
        if let Some(first_chart) = simfile.charts.first() {
            for cp in &first_chart.custom_patterns {
                writer.write_all(b",custom_pattern_")?;
                writer.write_all(cp.pattern.as_bytes())?;
            }
        }
    }

    writer.write_all(b"\n")?;

    for chart in &simfile.charts {
        write_csv_row(writer, simfile, chart)?;
    }

    Ok(())
}

struct CsvRow<'a, W> {
    writer: &'a mut W,
    first: bool,
    error: Option<io::Error>,
}

impl<'a, W: Write> CsvRow<'a, W> {
    fn new(writer: &'a mut W) -> Self {
        Self {
            writer,
            first: true,
            error: None,
        }
    }

    fn write_field(&mut self, write_value: impl FnOnce(&mut W) -> io::Result<()>) {
        if self.error.is_some() {
            return;
        }
        let result = (|| {
            if self.first {
                self.first = false;
            } else {
                self.writer.write_all(b",")?;
            }
            write_value(self.writer)
        })();
        if let Err(error) = result {
            self.error = Some(error);
        }
    }

    fn finish(self) -> io::Result<()> {
        if let Some(error) = self.error {
            return Err(error);
        }
        self.writer.write_all(b"\n")
    }
}

fn push_str<W: Write>(out: &mut CsvRow<'_, W>, value: &str) {
    out.write_field(|writer| {
        let bytes = value.as_bytes();
        let Some(first) = find_any(bytes, *b"\",") else {
            return writer.write_all(bytes);
        };
        writer.write_all(b"\"")?;
        writer.write_all(&bytes[..first])?;
        let mut rest = &bytes[first..];
        while let Some(quote) = find_any(rest, *b"\"") {
            writer.write_all(&rest[..quote])?;
            writer.write_all(b"\"\"")?;
            rest = &rest[quote + 1..];
        }
        writer.write_all(rest)?;
        writer.write_all(b"\"")
    });
}

#[inline(always)]
fn write_csv_f64<W: Write>(writer: &mut W, value: f64) -> io::Result<()> {
    let mut buf = [0u8; 24];
    if let Some(text) = format_fixed6_shortest(value, &mut buf) {
        writer.write_all(text)
    } else {
        write!(writer, "{value}")
    }
}

#[inline(always)]
fn push_f64<W: Write>(out: &mut CsvRow<'_, W>, value: f64) {
    out.write_field(|writer| write_csv_f64(writer, value));
}

#[inline(always)]
fn push_count<W: Write>(out: &mut CsvRow<'_, W>, value: u32) {
    out.write_field(|writer| write_u32(writer, value));
}

fn write_duration<W: Write>(writer: &mut W, seconds: i32) -> io::Result<()> {
    if seconds < 0 {
        let minutes = seconds / 60;
        let rem = seconds % 60;
        return write!(writer, "{minutes}m {rem:02}s");
    }
    let minutes = (seconds / 60) as u32;
    let rem = ((seconds % 60) * 2) as usize;
    let mut buf = [0u8; 16];
    let mut pos = buf.len();
    pos -= 5;
    buf[pos] = b'm';
    buf[pos + 1] = b' ';
    buf[pos + 2] = DEC_DIGITS_LUT[rem];
    buf[pos + 3] = DEC_DIGITS_LUT[rem + 1];
    buf[pos + 4] = b's';
    let mut m = minutes;
    while m >= 100 {
        let r = ((m % 100) * 2) as usize;
        m /= 100;
        pos -= 2;
        buf[pos] = DEC_DIGITS_LUT[r];
        buf[pos + 1] = DEC_DIGITS_LUT[r + 1];
    }
    if m >= 10 {
        let r = (m * 2) as usize;
        pos -= 2;
        buf[pos] = DEC_DIGITS_LUT[r];
        buf[pos + 1] = DEC_DIGITS_LUT[r + 1];
    } else {
        pos -= 1;
        buf[pos] = b'0' + m as u8;
    }
    writer.write_all(&buf[pos..])
}

fn push_duration<W: Write>(out: &mut CsvRow<'_, W>, seconds: i32) {
    out.write_field(|writer| write_duration(writer, seconds));
}

fn push_bpm_range<W: Write>(out: &mut CsvRow<'_, W>, min_bpm: f64, max_bpm: f64) {
    out.write_field(|writer| {
        write_csv_f64(writer, min_bpm)?;
        writer.write_all(b"-")?;
        write_csv_f64(writer, max_bpm)
    });
}

// CSV column order is part of the report contract and is kept visible here.
#[allow(clippy::too_many_lines)]
fn write_csv_row<W: Write>(
    writer: &mut W,
    simfile: &SimfileSummary,
    chart: &ChartSummary,
) -> io::Result<()> {
    let mut row = CsvRow::new(writer);

    push_str(&mut row, &simfile.title_str);
    push_str(&mut row, &simfile.subtitle_str);
    push_str(&mut row, &simfile.artist_str);
    push_str(&mut row, &simfile.titletranslit_str);
    push_str(&mut row, &simfile.subtitletranslit_str);
    push_str(&mut row, &simfile.artisttranslit_str);
    push_duration(&mut row, simfile.total_length);

    if (simfile.min_bpm - simfile.max_bpm).abs() < f64::EPSILON {
        push_f64(&mut row, simfile.min_bpm);
    } else {
        push_bpm_range(&mut row, simfile.min_bpm, simfile.max_bpm);
    }

    push_f64(&mut row, simfile.min_bpm);
    push_f64(&mut row, simfile.max_bpm);
    push_f64(&mut row, simfile.average_bpm);
    push_f64(&mut row, simfile.median_bpm);
    push_str(&mut row, &simfile.normalized_bpms);
    push_f64(&mut row, simfile.offset);
    push_str(&mut row, "");

    push_str(&mut row, &chart.step_type_str);
    push_str(&mut row, &chart.difficulty_str);
    push_str(&mut row, &chart.rating_str);
    push_str(&mut row, &chart.step_artist_str);
    push_str(&mut row, &chart.tech_notation_str);
    push_str(&mut row, &chart.short_hash);
    push_str(&mut row, &chart.bpm_neutral_hash);

    push_count(&mut row, chart.stats.total_arrows);
    push_count(&mut row, chart.stats.left);
    push_count(&mut row, chart.stats.down);
    push_count(&mut row, chart.stats.up);
    push_count(&mut row, chart.stats.right);

    let (mines_judgable, fakes) = chart_mine_fake_counts(chart);

    push_count(&mut row, chart.stats.total_steps);
    push_count(&mut row, chart.stats.jumps);
    push_count(&mut row, chart.stats.hands);
    push_count(&mut row, chart.stats.holds);
    push_count(&mut row, chart.stats.rolls);
    push_count(&mut row, mines_judgable);
    push_count(&mut row, chart.stats.lifts);
    push_count(&mut row, fakes);

    let allow_steps_timing = steps_timing_allowed(simfile.ssc_version, simfile.timing_format);
    let stops = chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_stops.as_deref(),
        &simfile.normalized_stops,
    );
    let delays = chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_delays.as_deref(),
        &simfile.normalized_delays,
    );
    let warps = chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_warps.as_deref(),
        &simfile.normalized_warps,
    );
    let speeds = chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_speeds.as_deref(),
        &simfile.normalized_speeds,
    );
    let scrolls = chart_or_global(
        allow_steps_timing,
        chart.chart_has_own_timing,
        chart.chart_scrolls.as_deref(),
        &simfile.normalized_scrolls,
    );

    let stop_count = count_timing_segments(stops);
    let delay_count = count_timing_segments(delays);
    let warp_count = count_timing_segments(warps);
    let speed_count = count_gimmick_speed_segments(speeds);
    let scroll_count = count_gimmick_scroll_segments(scrolls);

    push_count(&mut row, stop_count);
    push_count(&mut row, delay_count);
    push_count(&mut row, warp_count);
    push_count(&mut row, speed_count);
    push_count(&mut row, scroll_count);

    let total_streams = chart.total_streams;
    let total_breaks = chart.stream_counts.total_breaks;
    let (_stream_percent, adj_stream_percent, _break_percent) =
        compute_stream_percentages(total_streams, total_breaks, chart.total_measures);

    push_count(&mut row, total_streams);
    push_count(&mut row, chart.stream_counts.run16_streams);
    push_count(&mut row, chart.stream_counts.run20_streams);
    push_count(&mut row, chart.stream_counts.run24_streams);
    push_count(&mut row, chart.stream_counts.run32_streams);
    push_count(&mut row, total_breaks);
    push_count(&mut row, chart.stream_counts.sn_breaks);
    push_f64(&mut row, adj_stream_percent);
    push_str(&mut row, "");

    push_f64(&mut row, chart.max_nps);
    push_f64(&mut row, chart.median_nps);
    push_f64(&mut row, chart.matrix_rating);

    if simfile.pattern_counts_enabled {
        push_count(&mut row, chart.mono_total);

        let left_foot_candles = count(&chart.detected_patterns, PatternVariant::CandleLeft);
        let right_foot_candles = count(&chart.detected_patterns, PatternVariant::CandleRight);
        let total_candles = left_foot_candles + right_foot_candles;
        push_count(&mut row, total_candles);
        push_count(&mut row, left_foot_candles);
        push_count(&mut row, right_foot_candles);
        push_f64(&mut row, chart.candle_percent);

        push_count(&mut row, chart.mono_total);
        push_count(&mut row, chart.facing_left);
        push_count(&mut row, chart.facing_right);
        push_f64(&mut row, chart.mono_percent);

        let box_parts = compute_box_parts(&chart.detected_patterns);
        let corner_boxes = box_parts.ld + box_parts.lu + box_parts.rd + box_parts.ru;
        let total_boxes = box_parts.lr + box_parts.ud + corner_boxes;
        push_count(&mut row, total_boxes);
        push_count(&mut row, box_parts.lr);
        push_count(&mut row, box_parts.ud);
        push_count(&mut row, corner_boxes);
        push_count(&mut row, box_parts.ld);
        push_count(&mut row, box_parts.lu);
        push_count(&mut row, box_parts.rd);
        push_count(&mut row, box_parts.ru);

        let total_anchors =
            chart.anchor_left + chart.anchor_down + chart.anchor_up + chart.anchor_right;
        push_count(&mut row, total_anchors);
        push_count(&mut row, chart.anchor_left);
        push_count(&mut row, chart.anchor_down);
        push_count(&mut row, chart.anchor_up);
        push_count(&mut row, chart.anchor_right);
    }

    push_str(&mut row, &chart.sn_detailed_breakdown);
    push_str(&mut row, &chart.sn_partial_breakdown);
    push_str(&mut row, &chart.sn_simple_breakdown);
    push_str(&mut row, &chart.detailed_breakdown);
    push_str(&mut row, &chart.partial_breakdown);
    push_str(&mut row, &chart.simple_breakdown);

    if simfile.pattern_counts_enabled {
        let tower_parts = compute_tower_parts(&chart.detected_patterns);
        let corner_towers = tower_parts.ld + tower_parts.lu + tower_parts.rd + tower_parts.ru;
        let total_towers = tower_parts.lr + tower_parts.ud + corner_towers;
        push_count(&mut row, total_towers);
        push_count(&mut row, tower_parts.lr);
        push_count(&mut row, tower_parts.ud);
        push_count(&mut row, corner_towers);
        push_count(&mut row, tower_parts.ld);
        push_count(&mut row, tower_parts.lu);
        push_count(&mut row, tower_parts.rd);
        push_count(&mut row, tower_parts.ru);

        let triangle_parts = compute_triangle_parts(&chart.detected_patterns);
        let total_triangles =
            triangle_parts.ldl + triangle_parts.lul + triangle_parts.rdr + triangle_parts.rur;
        push_count(&mut row, total_triangles);
        push_count(&mut row, triangle_parts.ldl);
        push_count(&mut row, triangle_parts.lul);
        push_count(&mut row, triangle_parts.rdr);
        push_count(&mut row, triangle_parts.rur);
    }

    if simfile.tech_counts_enabled {
        push_count(&mut row, chart.tech_counts.crossovers);
        push_count(&mut row, chart.tech_counts.footswitches);
        push_count(&mut row, chart.tech_counts.up_footswitches);
        push_count(&mut row, chart.tech_counts.down_footswitches);
        push_count(&mut row, chart.tech_counts.sideswitches);
        push_count(&mut row, chart.tech_counts.jacks);
        push_count(&mut row, chart.tech_counts.brackets);
        push_count(&mut row, chart.tech_counts.doublesteps);
    }

    if simfile.pattern_counts_enabled {
        let stairs = compute_stair_parts(
            &chart.detected_patterns,
            PatternVariant::StaircaseLeft,
            PatternVariant::StaircaseRight,
            PatternVariant::StaircaseInvLeft,
            PatternVariant::StaircaseInvRight,
        );
        let total_staircases = stairs.left + stairs.right + stairs.left_inv + stairs.right_inv;
        push_count(&mut row, total_staircases);
        push_count(&mut row, stairs.left);
        push_count(&mut row, stairs.right);
        push_count(&mut row, stairs.left_inv);
        push_count(&mut row, stairs.right_inv);

        let alt_stairs = compute_stair_parts(
            &chart.detected_patterns,
            PatternVariant::AltStaircasesLeft,
            PatternVariant::AltStaircasesRight,
            PatternVariant::AltStaircasesInvLeft,
            PatternVariant::AltStaircasesInvRight,
        );
        let total_alt =
            alt_stairs.left + alt_stairs.right + alt_stairs.left_inv + alt_stairs.right_inv;

        let double_stairs = compute_stair_parts(
            &chart.detected_patterns,
            PatternVariant::DStaircaseLeft,
            PatternVariant::DStaircaseRight,
            PatternVariant::DStaircaseInvLeft,
            PatternVariant::DStaircaseInvRight,
        );
        let total_double = double_stairs.left
            + double_stairs.right
            + double_stairs.left_inv
            + double_stairs.right_inv;

        push_count(&mut row, total_alt);
        push_count(&mut row, alt_stairs.left);
        push_count(&mut row, alt_stairs.right);
        push_count(&mut row, alt_stairs.left_inv);
        push_count(&mut row, alt_stairs.right_inv);
        push_count(&mut row, total_double);
        push_count(&mut row, double_stairs.left);
        push_count(&mut row, double_stairs.right);
        push_count(&mut row, double_stairs.left_inv);
        push_count(&mut row, double_stairs.right_inv);

        let sweeps = compute_sweep_parts(
            &chart.detected_patterns,
            PatternVariant::SweepLeft,
            PatternVariant::SweepRight,
            PatternVariant::SweepInvLeft,
            PatternVariant::SweepInvRight,
        );
        let total_sweeps = sweeps.left + sweeps.right + sweeps.left_inv + sweeps.right_inv;
        push_count(&mut row, total_sweeps);
        push_count(&mut row, sweeps.left);
        push_count(&mut row, sweeps.right);
        push_count(&mut row, sweeps.left_inv);
        push_count(&mut row, sweeps.right_inv);

        let candle_sweeps = compute_sweep_parts(
            &chart.detected_patterns,
            PatternVariant::SweepCandleLeft,
            PatternVariant::SweepCandleRight,
            PatternVariant::SweepCandleInvLeft,
            PatternVariant::SweepCandleInvRight,
        );
        let total_candle_sweeps = candle_sweeps.left
            + candle_sweeps.right
            + candle_sweeps.left_inv
            + candle_sweeps.right_inv;
        push_count(&mut row, total_candle_sweeps);
        push_count(&mut row, candle_sweeps.left);
        push_count(&mut row, candle_sweeps.right);
        push_count(&mut row, candle_sweeps.left_inv);
        push_count(&mut row, candle_sweeps.right_inv);

        let copters = compute_simple_quad_parts(
            &chart.detected_patterns,
            PatternVariant::CopterLeft,
            PatternVariant::CopterRight,
            PatternVariant::CopterInvLeft,
            PatternVariant::CopterInvRight,
        );
        let total_copters = copters.a + copters.b + copters.c + copters.d;
        push_count(&mut row, total_copters);
        push_count(&mut row, copters.a);
        push_count(&mut row, copters.b);
        push_count(&mut row, copters.c);
        push_count(&mut row, copters.d);

        let spirals = compute_simple_quad_parts(
            &chart.detected_patterns,
            PatternVariant::SpiralLeft,
            PatternVariant::SpiralRight,
            PatternVariant::SpiralInvLeft,
            PatternVariant::SpiralInvRight,
        );
        let total_spirals = spirals.a + spirals.b + spirals.c + spirals.d;
        push_count(&mut row, total_spirals);
        push_count(&mut row, spirals.a);
        push_count(&mut row, spirals.b);
        push_count(&mut row, spirals.c);
        push_count(&mut row, spirals.d);

        let turbo_candles = compute_simple_quad_parts(
            &chart.detected_patterns,
            PatternVariant::TurboCandleLeft,
            PatternVariant::TurboCandleRight,
            PatternVariant::TurboCandleInvLeft,
            PatternVariant::TurboCandleInvRight,
        );
        let total_turbo_candles =
            turbo_candles.a + turbo_candles.b + turbo_candles.c + turbo_candles.d;
        push_count(&mut row, total_turbo_candles);
        push_count(&mut row, turbo_candles.a);
        push_count(&mut row, turbo_candles.b);
        push_count(&mut row, turbo_candles.c);
        push_count(&mut row, turbo_candles.d);

        let hip_breakers = compute_simple_quad_parts(
            &chart.detected_patterns,
            PatternVariant::HipBreakerLeft,
            PatternVariant::HipBreakerRight,
            PatternVariant::HipBreakerInvLeft,
            PatternVariant::HipBreakerInvRight,
        );
        let total_hip_breakers = hip_breakers.a + hip_breakers.b + hip_breakers.c + hip_breakers.d;
        push_count(&mut row, total_hip_breakers);
        push_count(&mut row, hip_breakers.a);
        push_count(&mut row, hip_breakers.b);
        push_count(&mut row, hip_breakers.c);
        push_count(&mut row, hip_breakers.d);

        let doritos = compute_simple_quad_parts(
            &chart.detected_patterns,
            PatternVariant::DoritoLeft,
            PatternVariant::DoritoRight,
            PatternVariant::DoritoInvLeft,
            PatternVariant::DoritoInvRight,
        );
        let total_doritos = doritos.a + doritos.b + doritos.c + doritos.d;
        push_count(&mut row, total_doritos);
        push_count(&mut row, doritos.a);
        push_count(&mut row, doritos.b);
        push_count(&mut row, doritos.c);
        push_count(&mut row, doritos.d);

        let luchis = compute_simple_quad_parts(
            &chart.detected_patterns,
            PatternVariant::LuchiLeftDU,
            PatternVariant::LuchiLeftUD,
            PatternVariant::LuchiRightDU,
            PatternVariant::LuchiRightUD,
        );
        let total_luchis = luchis.a + luchis.b + luchis.c + luchis.d;
        push_count(&mut row, total_luchis);
        push_count(&mut row, luchis.a);
        push_count(&mut row, luchis.b);
        push_count(&mut row, luchis.c);
        push_count(&mut row, luchis.d);

        for cp in &chart.custom_patterns {
            push_count(&mut row, cp.count);
        }
    }

    row.finish()
}

#[cfg(test)]
#[path = "../benches/support/report_perf.rs"]
mod perf;

#[cfg(test)]
mod tests {
    use std::io::{self, Write};

    use super::{timing_fixed_6, write_json_native_bpms};

    #[test]
    fn nps_run_bytes() {
        let mut out = Vec::new();
        super::write_nps_values(
            &mut out,
            &[
                0.0,
                -0.0,
                -0.0,
                1.125,
                1.125,
                f64::NAN,
                f64::NAN,
                f64::INFINITY,
                f64::INFINITY,
                2.0,
            ],
        )
        .expect("Vec write");
        assert_eq!(out, b"[0, -0, -0, 1.125, 1.125, null, null, null, null, 2]");
    }

    #[test]
    fn json_number_bytes() {
        for (key, value, expected) in [
            ("offset", -0.0, "-0.000"),
            ("bpm", -0.0, "-0"),
            ("bpm", 4294967295.0, "4294967295"),
            ("bpm", 4294967296.0, "4294967296"),
            ("bpm", 1.125, "1.125"),
            ("tier_bpm", 1.125, "1.12"),
            ("tier_bpm", -0.0, "-0.00"),
            ("tier_bpm", 0.0, "0.00"),
            ("tier_bpm", f64::INFINITY, "null"),
            ("offset", f64::NEG_INFINITY, "null"),
            ("bpm", f64::NAN, "null"),
        ] {
            let mut out = Vec::new();
            super::write_json_number(&mut out, key, value).expect("Vec write");
            assert_eq!(out, expected.as_bytes());
        }
    }

    #[test]
    fn json_string_bytes() {
        let controls: String = (0..32).map(char::from).collect();
        for (value, expected) in [
            ("", r#""""#),
            ("plain", r#""plain""#),
            ("日本語 é \u{7f}", "\"日本語 é \u{7f}\""),
            ("\"\\\n\r\t\u{8}\u{c}", r#""\"\\\n\r\t\b\f""#),
            (
                "long clean prefix ends with \"",
                r#""long clean prefix ends with \"""#,
            ),
            (
                controls.as_str(),
                concat!(
                    r#""\u0000\u0001\u0002\u0003\u0004\u0005\u0006\u0007"#,
                    r"\b\t\n\u000b\f\r\u000e\u000f",
                    r"\u0010\u0011\u0012\u0013\u0014\u0015\u0016\u0017",
                    r#"\u0018\u0019\u001a\u001b\u001c\u001d\u001e\u001f""#,
                ),
            ),
        ] {
            let mut actual = Vec::new();
            super::write_json_string(&mut actual, value).expect("Vec write");
            assert_eq!(actual, expected.as_bytes());
        }
    }

    #[test]
    fn csv_string_bytes() {
        for (value, expected) in [
            ("", "\n"),
            ("plain", "plain\n"),
            ("日本語 é", "日本語 é\n"),
            ("line\nbreak\r", "line\nbreak\r\n"),
            ("a,b", "\"a,b\"\n"),
            ("a\"b", "\"a\"\"b\"\n"),
            ("a,b\"c", "\"a,b\"\"c\"\n"),
            ("\"a,b\"", "\"\"\"a,b\"\"\"\n"),
        ] {
            let mut actual = Vec::new();
            let mut row = super::CsvRow::new(&mut actual);
            super::push_str(&mut row, value);
            row.finish().expect("Vec write");
            assert_eq!(actual, expected.as_bytes());
        }
    }

    #[test]
    fn indent_bytes() {
        for indent in [0, 1, 2, 8, 16, 63, 64, 65, 129] {
            let mut actual = b"prefix".to_vec();
            super::write_indent(&mut actual, indent).expect("Vec write");
            assert_eq!(&actual[..6], b"prefix");
            assert_eq!(&actual[6..], vec![b' '; indent]);
        }
    }

    struct PartialWriter {
        bytes: Vec<u8>,
        limit: usize,
        failures: usize,
    }

    impl Write for PartialWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.bytes.len() == self.limit {
                self.failures += 1;
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let len = bytes.len().min(3).min(self.limit - self.bytes.len());
            self.bytes.extend_from_slice(&bytes[..len]);
            Ok(len)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn json_partial_errors() {
        let value = "é prefix \" slash \\ \n \u{1} end";
        let expected = r#""é prefix \" slash \\ \n \u0001 end""#.as_bytes();
        for limit in 0..=expected.len() {
            let mut writer = PartialWriter {
                bytes: Vec::new(),
                limit,
                failures: 0,
            };
            let result = super::write_json_string(&mut writer, value);
            assert_eq!(writer.bytes, expected[..limit]);
            assert_eq!(result.is_ok(), limit == expected.len());
            if let Err(error) = result {
                assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
                assert_eq!(writer.failures, 1);
            }
        }
    }

    #[test]
    fn csv_partial_errors() {
        let expected = b"\"a,b\"\"c\",tail\n";
        for limit in 0..=expected.len() {
            let mut writer = PartialWriter {
                bytes: Vec::new(),
                limit,
                failures: 0,
            };
            let mut row = super::CsvRow::new(&mut writer);
            super::push_str(&mut row, "a,b\"c");
            super::push_str(&mut row, "tail");
            let result = row.finish();
            assert_eq!(writer.bytes, expected[..limit]);
            assert_eq!(result.is_ok(), limit == expected.len());
            if let Err(error) = result {
                assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
                assert_eq!(writer.failures, 1);
            }
        }
    }

    #[test]
    fn indent_partial_errors() {
        for indent in [0, 8, 64, 65, 129] {
            for limit in 0..=indent {
                let mut writer = PartialWriter {
                    bytes: Vec::new(),
                    limit,
                    failures: 0,
                };
                let result = super::write_indent(&mut writer, indent);
                assert_eq!(writer.bytes, vec![b' '; limit]);
                assert_eq!(result.is_ok(), limit == indent);
                if let Err(error) = result {
                    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
                    assert_eq!(writer.failures, 1);
                }
            }
        }
    }

    #[test]
    fn schema_partial_errors() {
        let expected = b"{\n  \"title\": \"a\\\"b\",\n  \"count\": 7\n}";
        for limit in 0..=expected.len() {
            let mut writer = PartialWriter {
                bytes: Vec::new(),
                limit,
                failures: 0,
            };
            let result = super::JsonObjectWriter::new(&mut writer, 0).and_then(|mut object| {
                object.field_string("title", "a\"b")?;
                object.field_u32("count", 7)?;
                object.finish()
            });
            assert_eq!(writer.bytes, expected[..limit]);
            assert_eq!(result.is_ok(), limit == expected.len());
            if let Err(error) = result {
                assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
                assert_eq!(writer.failures, 1);
            }
        }
    }

    #[test]
    fn custom_key_bytes() {
        let mut summary = crate::analyze(
            b"#BPMS:0=120;#NOTES:dance-single::Hard:1::1000;",
            "sm",
            &crate::AnalysisOptions::default(),
        )
        .expect("valid minimal chart");
        let name = "é \" \\ \n \u{1}";
        summary.charts[0].custom_patterns = vec![crate::patterns::CustomPatternSummary {
            pattern: name.to_owned(),
            count: 7,
        }];
        let mut output = Vec::new();
        super::write_json_pattern_counts(&mut output, &summary.charts[0], 0).expect("Vec write");
        let expected = r#"  "custom_patterns": {
    "é \" \\ \n \u0001": 7
  }
}"#;
        assert!(output.ends_with(expected.as_bytes()));
    }

    #[test]
    fn timing_order_and_merges() {
        assert_eq!(
            super::parse_tickcounts(Some("0=4,4=4,8=8,8=12,12=12,16=4")),
            [(0.0, 4), (8.0, 12), (16.0, 4)]
        );
        assert_eq!(
            super::parse_tickcounts(Some("8=4,0=8,4=4,4=12,12=12")),
            [(0.0, 8), (4.0, 12)]
        );
        assert_eq!(
            super::parse_labels(Some("8=A,0=B,4=A,4=C,12=C")),
            [(0.0, "B".to_string()), (4.0, "C".to_string())]
        );
        assert_eq!(
            super::parse_time_signatures(Some("8=3=4,0=5=4,4=3=4")),
            [(0.0, 5, 4), (4.0, 3, 4)]
        );
        assert_eq!(
            super::parse_time_signatures(Some("8=3=4")),
            [(0.0, 4, 4), (8.0, 3, 4)]
        );
        assert_eq!(super::parse_combos(Some("8=3=4")), [(8.0, 3, 4)]);
        assert_eq!(
            super::parse_time_signatures(Some("8=4=4,12=4=4")),
            [(0.0, 4, 4)]
        );
    }

    #[test]
    fn timing_invalid_defaults() {
        for input in [None, Some(""), Some("bad, 1=no, =, 0=, ,")] {
            assert_eq!(super::parse_tickcounts(input), [(0.0, 4)]);
            assert_eq!(super::parse_time_signatures(input), [(0.0, 4, 4)]);
            assert_eq!(super::parse_combos(input), [(0.0, 1, 1)]);
        }
        for input in [None, Some(""), Some("bad, no=label, 0= , ,")] {
            assert_eq!(
                super::parse_labels(input),
                [(0.0, "Song Start".to_string())]
            );
        }
        assert_eq!(
            super::parse_tickcounts(Some("bad, -4=8, 0.001=4, 0.002=12")),
            [(-4.0, 8), (0.0, 12)]
        );
        assert_eq!(
            super::parse_labels(Some("0= 日本語 = A , 4=日本語 = A, 8=End")),
            [(0.0, "日本語 = A".to_string()), (8.0, "End".to_string())]
        );
    }

    #[test]
    fn timing_large_beats() {
        assert_eq!(
            super::parse_tickcounts(Some("40000000=4,-40000000=8,39999999.979166664=8,0=12")),
            [(-40_000_000.0, 8), (0.0, 12), (40_000_000.0, 4)]
        );
    }
    #[test]
    fn timing_fixed_6_matches_harness_style_values() {
        assert_eq!(timing_fixed_6(0.009), 0.009);
        assert_eq!(timing_fixed_6(4231.5625), 4231.5625);
        assert_eq!(timing_fixed_6(171.395_004_272_460_94), 171.395_004);
        assert_eq!(timing_fixed_6(159.789_993_286_132_8), 159.789_993);
    }
    #[test]
    fn streamed_bpm_text_preserves_stack_overflow_output() {
        let bpms: Vec<_> = (0..1_024)
            .map(|index| (index as f32 * 4.0, 90.0 + (index % 211) as f32))
            .collect();
        let formatted = crate::timing::format_bpm_segments_f32_like_itg(&bpms);
        assert!(formatted.len() > 16_384);

        let mut actual = Vec::new();
        write_json_native_bpms(&mut actual, &bpms).expect("BPM text should stream");
        assert_eq!(actual.first(), Some(&b'"'));
        assert_eq!(actual.last(), Some(&b'"'));
        assert_eq!(&actual[1..actual.len() - 1], formatted.as_bytes());
    }

    #[test]
    fn bpm_partial_errors() {
        for bpms in [
            vec![],
            vec![(0.0, 120.0), (0.03, 180.0), (-0.0, 90.0)],
            vec![
                (f32::NAN, f32::INFINITY),
                (f32::NEG_INFINITY, -0.0),
                (f32::MAX, f32::MAX),
            ],
        ] {
            let expected = format!("\"{}\"", crate::timing::native_bpms_display(&bpms));
            for limit in 0..=expected.len() {
                let mut writer = PartialWriter {
                    bytes: Vec::new(),
                    limit,
                    failures: 0,
                };
                let result = write_json_native_bpms(&mut writer, &bpms);
                assert_eq!(writer.bytes, expected.as_bytes()[..limit]);
                assert_eq!(result.is_ok(), limit == expected.len());
                if let Err(error) = result {
                    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
                    assert_eq!(writer.failures, 1);
                }
            }
        }
        let bpms: Vec<_> = (0..1024).map(|index| (index as f32 * 4.0, 120.0)).collect();
        let expected = format!("\"{}\"", crate::timing::native_bpms_display(&bpms));
        for limit in [0, 1, 8191, 16383, expected.len() - 1, expected.len()] {
            let mut writer = PartialWriter {
                bytes: Vec::new(),
                limit,
                failures: 0,
            };
            let result = write_json_native_bpms(&mut writer, &bpms);
            assert_eq!(writer.bytes, expected.as_bytes()[..limit]);
            assert_eq!(result.is_ok(), limit == expected.len());
            if let Err(error) = result {
                assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
                assert_eq!(writer.failures, 1);
            }
        }
    }

    #[test]
    fn native_bpm_size_boundary() {
        // Positive scaling is monotonic; finite extrema stay finite, and the
        // roundtrip maps nonfinite inputs to zero before fixed formatting.
        for bpm in [
            f32::MIN,
            f32::MAX,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ] {
            assert!(crate::math::roundtrip_bpm_itg(f64::from(bpm)).is_finite());
        }
        for count in [910, 911] {
            let bpms = vec![(0.0, f32::NAN); count];
            let expected = format!("\"{}\"", crate::timing::native_bpms_display(&bpms));
            assert_eq!(expected.len(), 18 * count + 1);
            for limit in [0, 1, 8191, expected.len() - 1, expected.len()] {
                let mut writer = PartialWriter {
                    bytes: Vec::new(),
                    limit,
                    failures: 0,
                };
                let result = write_json_native_bpms(&mut writer, &bpms);
                assert_eq!(writer.bytes, expected.as_bytes()[..limit]);
                assert_eq!(result.is_ok(), limit == expected.len());
                if let Err(error) = result {
                    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
                    assert_eq!(writer.failures, 1);
                }
            }
        }
    }

    #[test]
    fn format_fixed6_shortest_matches_display() {
        let mut buf = [0u8; 24];
        let mut check = |v: f64| {
            let mut out = Vec::new();
            super::write_json_raw_f64(&mut out, v).expect("write");
            let expected = if v.is_finite() {
                format!("{v}")
            } else {
                "null".to_string()
            };
            assert_eq!(
                std::str::from_utf8(&out).unwrap(),
                expected,
                "mismatch for {v:?} ({:#018x})",
                v.to_bits()
            );
            if let Some(fast) = super::format_fixed6_shortest(v, &mut buf) {
                assert_eq!(std::str::from_utf8(fast).unwrap(), expected);
            }
        };

        for v in [
            0.0,
            -0.0,
            1e-7,
            5e-7,
            1e-6,
            -1e-6,
            0.00001,
            0.0001,
            0.125,
            1.0 / 3.0,
            1.33333,
            10.6667,
            120.0,
            -0.009,
            999_999.0,
            999_999.999_999,
            1_000_000.0,
            -999_999.999_999,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MIN_POSITIVE,
        ] {
            check(v);
        }
        // Exhaustive check across `round_sig_figs_6` and `timing_fixed_6` outputs.
        for bpm in [60.0, 120.0, 137.5, 175.125, 180.0, 213.333, 240.0, 317.77] {
            for notes in 0..=64 {
                let nps = f64::from(notes) * bpm / 240.0;
                check(crate::math::round_sig_figs_6(nps));
            }
        }
        for i in -5000..=5000 {
            check(timing_fixed_6(f64::from(i) / 192.0));
            check(f64::from(i) / 1_000_000.0);
        }
    }
}

#[cfg(test)]
#[path = "../benches/support/report_edges.rs"]
mod pass_edges;
