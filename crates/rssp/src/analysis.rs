use crate::Instant;
use rssp_core::{meta::routine_stepstype_lanes, routine::RoutineChart};
use std::borrow::Cow;
use std::sync::Arc;

use crate::duration::{self, TimingOffsets};
use crate::report::{ChartSummary, SimfileSummary};
use crate::stats;
use crate::step_parity;

use crate::bpm::{
    clean_and_normalize_float_digits, clean_norm_map_cow, clean_norm_speeds_cow,
    clean_timing_map_cow, compute_bpm_range_and_stats_with_scratch,
    compute_measure_nps_vec_with_timing, compute_tier_bpm, get_nps_stats_with_scratch,
    normalize_float_digits,
};
use crate::hash::compute_chart_hash_pair;
use crate::math::{round_dp, round_sig_figs_6};
use crate::matrix::{MatrixProfile, compute_matrix_profile};
use crate::parse::{
    ParsedChartEntry, ParsedSimfileData, SSC_VERSION_CHART_NAME_TAG, decode_bytes,
    decode_chart_desc, decode_unescape, decode_unescape_trim, extract_sections,
    parse_offset_seconds, parse_version, strip_title_tags,
};
use crate::patterns::{
    CompiledCustomPatterns, PATTERN_COUNT, PatternCounts, PatternVariant,
    analyze_patterns_from_rows_with_scratch, compile_custom_patterns, compiled_custom_empty,
};
use crate::stats::{
    RADAR_CATEGORY_COUNT, StreamCounts, compute_stream_outputs_with_scratch,
    compute_timing_aware_stats_from_rows_with_row_to_beat,
    compute_timing_aware_stats_no_holds_from_rows, compute_timing_aware_stats_with_row_to_beat,
    minimize_rows_typed_in, minimize_rows_typed_in_notes,
};
use crate::tech::parse_tech_notation;
use crate::timing::{
    TimingData, TimingFormat, TimingSegments, compute_timing_segments, get_time_for_beat,
    has_nonjudgable_rows, steps_timing_allowed, timing_data_from_segments, timing_format_from_ext,
};
use crate::{chart_timing_tag_raw, resolve_difficulty_label, supported_stepstype_lanes_bytes};

pub use crate::stats::{ChartNoteType, ParsedChartNote};

/// Options for controlling simfile analysis.
#[derive(Debug, Clone)]
// Public booleans keep common configuration cheap and source-compatible.
#[allow(clippy::struct_excessive_bools)]
pub struct AnalysisOptions {
    pub strip_tags: bool,
    pub mono_threshold: usize,
    pub custom_patterns: Vec<String>,
    pub compute_tech_counts: bool,
    pub compute_note_annotations: bool,
    pub compute_pattern_counts: bool,
    pub translate_markers: bool,
}

impl Default for AnalysisOptions {
    fn default() -> Self {
        Self {
            strip_tags: false,
            mono_threshold: 0,
            custom_patterns: Vec::new(),
            compute_tech_counts: true,
            compute_note_annotations: false,
            compute_pattern_counts: true,
            translate_markers: false,
        }
    }
}

/// Reusable temporary storage for repeated simfile analysis.
///
/// One workspace is single-thread-only and may be reused sequentially across
/// any mix of 4-lane and 8-lane simfiles. It retains the largest parity, BPM,
/// NPS, typed-row, custom-pattern count, and stream-token buffers it has needed;
/// drop it to release that memory.
#[derive(Default)]
pub struct AnalysisScratch {
    parity4: Option<step_parity::TimingRowsScratch<4>>,
    parity8: Option<step_parity::TimingRowsScratch<8>>,
    global_bpm_map: Vec<(f64, f64)>,
    chart_bpm_map: Vec<(f64, f64)>,
    bpm_values: Vec<f64>,
    nps: Vec<f64>,
    rows4: stats::TypedRowsScratch<4>,
    rows8: stats::TypedRowsScratch<8>,
    custom_counts: Vec<u32>,
    stream_tokens: Vec<stats::Token>,
    chart_notes: stats::ChartNotesScratch,
}

impl std::fmt::Debug for AnalysisScratch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnalysisScratch")
            .field("has_parity4", &self.parity4.is_some())
            .field("has_parity8", &self.parity8.is_some())
            .field("global_bpm_capacity", &self.global_bpm_map.capacity())
            .field("chart_bpm_capacity", &self.chart_bpm_map.capacity())
            .field("bpm_value_capacity", &self.bpm_values.capacity())
            .field("nps_capacity", &self.nps.capacity())
            .field("rows4_capacity", &self.rows4.row_capacity())
            .field("rows8_capacity", &self.rows8.row_capacity())
            .field("custom_count_capacity", &self.custom_counts.capacity())
            .field("stream_capacity", &self.stream_tokens.capacity())
            .field("chart_note_capacity", &self.chart_notes.capacity())
            .finish()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ChartTimingKey<'a> {
    offset: Option<&'a [u8]>,
    bpms: Option<&'a [u8]>,
    stops: Option<&'a [u8]>,
    delays: Option<&'a [u8]>,
    warps: Option<&'a [u8]>,
    speeds: Option<&'a [u8]>,
    scrolls: Option<&'a [u8]>,
    fakes: Option<&'a [u8]>,
}

// Caller-thread-owned, single-thread-only cache lasting one analysis call. It
// holds one chart's segments and runtime timing, warms on the first chart with
// local timing, and replaces the entry in O(1) on a miss. It performs no I/O,
// pruning, or background work and is destroyed on the caller thread at return.
// Targeted wall/cycle/allocation benches instrument it; the worst-case hit
// check is eight raw-slice comparisons, while a miss retains the normal build.
#[derive(Default)]
struct ChartTimingCache<'a> {
    key: Option<ChartTimingKey<'a>>,
    segments: Option<Arc<TimingSegments>>,
    timing: Option<TimingData>,
}

fn chart_timing_key<'a>(entry: &'a ParsedChartEntry<'_>) -> ChartTimingKey<'a> {
    ChartTimingKey {
        offset: entry.chart_offset.as_deref(),
        bpms: entry.chart_bpms.as_deref(),
        stops: entry.chart_stops.as_deref(),
        delays: entry.chart_delays.as_deref(),
        warps: entry.chart_warps.as_deref(),
        speeds: entry.chart_speeds.as_deref(),
        scrolls: entry.chart_scrolls.as_deref(),
        fakes: entry.chart_fakes.as_deref(),
    }
}

/// Analysis options with reusable custom-pattern automata.
///
/// Construct this once for a batch of simfiles. Unlike [`AnalysisOptions`],
/// the custom pattern list is compiled during construction rather than once
/// per call to [`analyze`].
#[derive(Debug)]
pub struct PreparedAnalysis {
    options: AnalysisOptions,
    custom_patterns: CompiledCustomPatterns,
}

impl PreparedAnalysis {
    /// Compiles reusable data for `options`.
    #[must_use]
    pub fn new(options: AnalysisOptions) -> Self {
        let custom_patterns =
            if options.compute_pattern_counts && !options.custom_patterns.is_empty() {
                compile_custom_patterns(&options.custom_patterns)
            } else {
                compiled_custom_empty()
            };
        Self {
            options,
            custom_patterns,
        }
    }

    /// Returns the options represented by this prepared analysis.
    #[must_use]
    pub const fn options(&self) -> &AnalysisOptions {
        &self.options
    }
}

#[derive(Debug)]
pub struct ChartHashInfo {
    pub step_type: String,
    pub difficulty: String,
    pub hash: String,
}

#[must_use]
pub fn display_metadata(
    title: &str,
    subtitle: &str,
    artist: &str,
    title_translit: &str,
    subtitle_translit: &str,
    artist_translit: &str,
    show_native: bool,
) -> (String, String, String) {
    if show_native {
        return (title.to_string(), subtitle.to_string(), artist.to_string());
    }
    let title_out = if title_translit.is_empty() {
        title
    } else {
        title_translit
    };
    let subtitle_out = if subtitle_translit.is_empty() {
        subtitle
    } else {
        subtitle_translit
    };
    let artist_out = if artist_translit.is_empty() {
        artist
    } else {
        artist_translit
    };
    (
        title_out.to_string(),
        subtitle_out.to_string(),
        artist_out.to_string(),
    )
}

fn chart_timing_tag_pair(tag: Option<&[u8]>) -> (Option<String>, Option<String>) {
    let Some(bytes) = tag else {
        return (None, None);
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return (None, None);
    };
    let (raw, norm) = clean_and_normalize_float_digits(text);
    let raw = if raw.is_empty() { None } else { Some(raw) };
    let norm = if norm.is_empty() { None } else { Some(norm) };
    (raw, norm)
}

fn chart_display_bpm_tag(tag: Option<&[u8]>) -> Option<String> {
    let bytes = tag?;
    let value = decode_trim_owned(bytes);
    if value.is_empty() { None } else { Some(value) }
}

fn msd_first_param_bytes(bytes: &[u8]) -> &[u8] {
    let mut bs_run = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b':' && bs_run.is_multiple_of(2) {
            return &bytes[..idx];
        }
        if b == b'\\' {
            bs_run += 1;
        } else {
            bs_run = 0;
        }
    }
    bytes
}

fn decode_unescape_owned(bytes: &[u8]) -> String {
    decode_unescape(bytes).into_owned()
}

fn selectable_value(tag: Option<&[u8]>) -> bool {
    tag.is_none_or(|bytes| decode_unescape(bytes) != "NO")
}

fn trim_owned(value: &mut String) {
    let trimmed = value.trim();
    let start = trimmed.as_ptr() as usize - value.as_ptr() as usize;
    let end = start + trimmed.len();
    value.truncate(end);
    if start != 0 {
        value.drain(..start);
    }
}

fn decode_trim_owned(bytes: &[u8]) -> String {
    match decode_bytes(bytes) {
        Cow::Borrowed(value) => value.trim().to_owned(),
        Cow::Owned(mut value) => {
            trim_owned(&mut value);
            value
        }
    }
}

const RADAR_CATEGORY_NOTES: usize = 5;

#[cfg(test)]
#[path = "../benches/support/radar_edges.rs"]
mod pass_edges;

fn parse_radar_values_bytes(
    raw: Option<&[u8]>,
    split_players: bool,
) -> Option<[f32; RADAR_CATEGORY_COUNT]> {
    let bytes = raw?;
    let text = std::str::from_utf8(bytes).ok()?;
    parse_radar_values_str(text, split_players)
}

fn parse_radar_values_str(raw: &str, split_players: bool) -> Option<[f32; RADAR_CATEGORY_COUNT]> {
    let cleaned = clean_timing_map_cow(raw);
    let cleaned = cleaned.as_ref();
    if cleaned.is_empty() {
        return None;
    }

    let mut values = cleaned
        .split(',')
        .filter_map(|part| part.trim().parse::<f32>().ok());
    let mut out = [0.0f32; RADAR_CATEGORY_COUNT];
    for value in &mut out {
        *value = values.next()?;
    }
    if split_players && values.nth(RADAR_CATEGORY_COUNT - 1).is_none() {
        return None;
    }
    if out
        .iter()
        .skip(RADAR_CATEGORY_NOTES)
        .any(|v| !v.is_finite() || *v < 0.0)
    {
        return None;
    }

    Some(out)
}

/// Calculates mono (same-foot patterns) and candle stats.
fn compute_mono_and_candle_stats(
    facing_steps: (u32, u32),
    stats: &stats::ArrowStats,
    detected_patterns: &PatternCounts,
) -> (u32, u32, u32, f64, u32, f64) {
    if stats.total_steps <= 1 {
        return (0, 0, 0, 0.0, 0, 0.0);
    }

    let (facing_left, facing_right) = facing_steps;
    let mono_total = facing_left + facing_right;
    let mono_percent = if stats.total_steps > 0 {
        (f64::from(mono_total) / f64::from(stats.total_steps)) * 100.0
    } else {
        0.0
    };

    let candle_left = detected_patterns[PatternVariant::CandleLeft as usize];
    let candle_right = detected_patterns[PatternVariant::CandleRight as usize];
    let candle_total = candle_left + candle_right;

    let max_candles = (stats.total_steps.saturating_sub(1)) / 2;
    let candle_percent = if max_candles > 0 {
        (f64::from(candle_total) / f64::from(max_candles)) * 100.0
    } else {
        0.0
    };

    (
        facing_left,
        facing_right,
        mono_total,
        mono_percent,
        candle_total,
        candle_percent,
    )
}

// A private helper struct to bundle metrics derived from density and BPMs.
struct DerivedChartMetrics {
    stream_counts: StreamCounts,
    total_streams: u32,
    sn_detailed_breakdown: String,
    sn_partial_breakdown: String,
    sn_simple_breakdown: String,
    detailed_breakdown: String,
    partial_breakdown: String,
    simple_breakdown: String,
    short_hash: String,
    bpm_neutral_hash: String,
    tier_bpm: f64,
    matrix_rating: f64,
    matrix_profile: MatrixProfile,
}

fn parity_scratch<const LANES: usize>(
    scratch: &mut Option<step_parity::TimingRowsScratch<LANES>>,
) -> &mut step_parity::TimingRowsScratch<LANES> {
    if scratch.is_none() {
        *scratch = Some(
            step_parity::timing_rows_scratch::<LANES>()
                .expect("4-lane and 8-lane parity layouts are compiled in"),
        );
    }
    scratch
        .as_mut()
        .expect("parity scratch exists after initialization")
}

#[allow(clippy::too_many_arguments)]
fn parity_outputs<const LANES: usize>(
    rows: &[[u8; LANES]],
    row_to_beat: &[f32],
    timing: &TimingData,
    has_holds: bool,
    scratch: &mut Option<step_parity::TimingRowsScratch<LANES>>,
    entry: &ParsedChartEntry<'_>,
    later: &[ParsedChartEntry<'_>],
    options: &AnalysisOptions,
) -> (
    step_parity::TechCounts,
    Option<Vec<step_parity::RowAnnotation>>,
) {
    match (
        options.compute_tech_counts,
        options.compute_note_annotations,
    ) {
        (true, true) => {
            let (counts, annotations) = step_parity::analyze_and_annotate_timing_rows_known_holds(
                rows,
                row_to_beat,
                timing,
                has_holds,
                parity_scratch_for_simfile(scratch, entry, later),
            );
            (counts, Some(annotations))
        }
        (true, false) => (
            step_parity::analyze_timing_rows_known_holds(
                rows,
                row_to_beat,
                timing,
                has_holds,
                parity_scratch_for_simfile(scratch, entry, later),
            ),
            None,
        ),
        (false, true) => (
            step_parity::TechCounts::default(),
            Some(step_parity::annotate_timing_rows_known_holds(
                rows,
                row_to_beat,
                timing,
                has_holds,
                parity_scratch_for_simfile(scratch, entry, later),
            )),
        ),
        (false, false) => (step_parity::TechCounts::default(), None),
    }
}

// Computes various metrics derived from measure densities and the BPM map.
fn compute_derived_chart_metrics(
    measure_densities: &[usize],
    bpm_map: &[(f64, f64)],
    minimized_chart: &[u8],
    bpms_to_use: &str,
    stream_tokens: &mut Vec<stats::Token>,
) -> DerivedChartMetrics {
    let (stream_counts, sn_breakdowns, standard_breakdowns) =
        compute_stream_outputs_with_scratch(measure_densities, stream_tokens);
    let total_streams = stream_counts.run16_streams
        + stream_counts.run20_streams
        + stream_counts.run24_streams
        + stream_counts.run32_streams;

    let (short_hash, bpm_neutral_hash) = compute_chart_hash_pair(minimized_chart, bpms_to_use);
    if total_streams == 0 {
        let tier_bpm = round_dp(compute_tier_bpm(&[], bpm_map, 4.0), 2);
        let (detailed_breakdown, partial_breakdown, simple_breakdown) = standard_breakdowns;
        return DerivedChartMetrics {
            stream_counts,
            total_streams,
            sn_detailed_breakdown: String::new(),
            sn_partial_breakdown: String::new(),
            sn_simple_breakdown: String::new(),
            detailed_breakdown,
            partial_breakdown,
            simple_breakdown,
            short_hash,
            bpm_neutral_hash,
            tier_bpm,
            matrix_rating: 0.0,
            matrix_profile: MatrixProfile::default(),
        };
    }

    let tier_bpm = round_dp(compute_tier_bpm(measure_densities, bpm_map, 4.0), 2);
    let (sn_detailed_breakdown, sn_partial_breakdown, sn_simple_breakdown) = sn_breakdowns;
    let (detailed_breakdown, partial_breakdown, simple_breakdown) = standard_breakdowns;

    let matrix_profile = compute_matrix_profile(measure_densities, bpm_map);
    let matrix_rating = round_dp(matrix_profile.rating_at_rate(1.0), 2);

    DerivedChartMetrics {
        stream_counts,
        total_streams,
        sn_detailed_breakdown,
        sn_partial_breakdown,
        sn_simple_breakdown,
        detailed_breakdown,
        partial_breakdown,
        simple_breakdown,
        short_hash,
        bpm_neutral_hash,
        tier_bpm,
        matrix_rating,
        matrix_profile,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ChartMetadataStrings {
    step_type: String,
    step_artist: String,
    description: String,
    chart_name: String,
    difficulty: String,
    rating: String,
    tech_notation: String,
}

#[inline(always)]
fn chart_metadata_strings(
    fields: [&[u8]; 5],
    chart_name: Option<&[u8]>,
    timing_format: TimingFormat,
    ssc_version: f32,
    extension: &str,
) -> ChartMetadataStrings {
    let step_type = decode_unescape_trim(fields[0]).into_owned();
    let description_raw = decode_unescape_trim(fields[1]);
    let legacy_ssc = timing_format == TimingFormat::Ssc && ssc_version < SSC_VERSION_CHART_NAME_TAG;
    let (description, chart_name) = if legacy_ssc {
        (String::new(), description_raw.into_owned())
    } else {
        (
            description_raw.into_owned(),
            chart_name
                .map(|bytes| decode_unescape_trim(bytes).into_owned())
                .unwrap_or_default(),
        )
    };
    let difficulty_raw = decode_unescape_trim(fields[2]);
    let rating = decode_unescape_trim(fields[3]).into_owned();
    let difficulty =
        resolve_difficulty_label(difficulty_raw.as_ref(), &description, &rating, extension);
    let is_ssc = extension.eq_ignore_ascii_case("ssc");
    let credit = if is_ssc {
        decode_unescape(fields[4])
    } else {
        Cow::Borrowed("")
    };
    let tech_notation = parse_tech_notation(credit.as_ref(), &description);
    let step_artist = if is_ssc {
        credit.into_owned()
    } else {
        description.clone()
    };

    ChartMetadataStrings {
        step_type,
        step_artist,
        description,
        chart_name,
        difficulty,
        rating,
        tech_notation,
    }
}

fn minimize_typed<const L: usize>(
    data: &[u8],
    rows: &mut stats::TypedRowsScratch<L>,
    notes: Option<&mut stats::ChartNotesScratch>,
) -> stats::MinimizedText {
    if let Some(notes) = notes {
        minimize_rows_typed_in_notes(data, rows, notes)
    } else {
        minimize_rows_typed_in(data, rows)
    }
}

fn max_same_type_note_bytes(
    entry: &ParsedChartEntry<'_>,
    later: &[ParsedChartEntry<'_>],
) -> usize {
    later
        .iter()
        .filter(|other| other.fields[0] == entry.fields[0])
        .map(|other| other.note_data.len())
        .fold(entry.note_data.len(), usize::max)
}

/// Makes room for the rows of a chart and of the longer ones of its type after it.
fn reserve_rows<const L: usize>(
    rows: &mut stats::TypedRowsScratch<L>,
    entry: &ParsedChartEntry<'_>,
    later: &[ParsedChartEntry<'_>],
) {
    let len = entry.note_data.len();
    if rows.row_capacity() < len / (L + 1) {
        rows.reserve_for_text(max_same_type_note_bytes(entry, later));
    }
}

fn parity_scratch_for_simfile<'a, const LANES: usize>(
    slot: &'a mut Option<step_parity::TimingRowsScratch<LANES>>,
    entry: &ParsedChartEntry<'_>,
    later: &[ParsedChartEntry<'_>],
) -> &'a mut step_parity::TimingRowsScratch<LANES> {
    let is_cold = slot.is_none();
    let scratch = parity_scratch(slot);
    if is_cold {
        let max_len = max_same_type_note_bytes(entry, later);
        if max_len > entry.note_data.len() {
            scratch.reserve_for_simfile(max_len);
        }
    }
    scratch
}

/// Processes a single chart's data to produce a `ChartSummary`.
// Field-for-field chart assembly is kept together to make every output value
// auditable against the source format.
#[allow(clippy::too_many_lines)]
fn build_chart_summary<'a>(
    entry: &'a ParsedChartEntry<'_>,
    later_entries: &[ParsedChartEntry<'_>],
    global_attacks_opt: Option<&[u8]>,
    global_bpms_raw: &str,
    global_stops_raw: &str,
    global_delays_raw: &str,
    global_warps_raw: &str,
    global_speeds_raw: &str,
    global_scrolls_raw: &str,
    global_fakes_raw: &str,
    global_bpms_norm: &str,
    global_timing_segments: &Arc<TimingSegments>,
    global_timing: &mut Option<TimingData>,
    chart_timing_cache: &mut ChartTimingCache<'a>,
    global_bpm_map: &[(f64, f64)],
    song_offset: f64,
    extension: &str,
    timing_format: TimingFormat,
    ssc_version: f32,
    allow_steps_timing: bool,
    compiled_custom_patterns: &CompiledCustomPatterns,
    parity_scratch4: &mut Option<step_parity::TimingRowsScratch<4>>,
    parity_scratch8: &mut Option<step_parity::TimingRowsScratch<8>>,
    rows4: &mut stats::TypedRowsScratch<4>,
    rows8: &mut stats::TypedRowsScratch<8>,
    chart_bpm_scratch: &mut Vec<(f64, f64)>,
    nps_scratch: &mut Vec<f64>,
    custom_counts: &mut Vec<u32>,
    stream_tokens: &mut Vec<stats::Token>,
    chart_notes: &mut stats::ChartNotesScratch,
    collect_notes: bool,
    options: &AnalysisOptions,
) -> Option<(ChartSummary, i32)> {
    let chart_start_time = Instant::now();

    if entry.field_count < 5 {
        return None;
    }
    let fields = entry.fields;
    let chart_data = entry.note_data;
    let lanes = supported_stepstype_lanes_bytes(fields[0])?;

    let chart_bpms_opt = entry.chart_bpms.as_deref();
    let chart_attacks_opt = entry.chart_attacks.as_deref();
    let chart_delays_opt = entry.chart_delays.as_deref();
    let chart_warps_opt = entry.chart_warps.as_deref();
    let chart_stops_opt = entry.chart_stops.as_deref();
    let chart_speeds_opt = entry.chart_speeds.as_deref();
    let chart_scrolls_opt = entry.chart_scrolls.as_deref();
    let chart_fakes_opt = entry.chart_fakes.as_deref();
    let chart_time_signatures_opt = entry.chart_time_signatures.as_deref();
    let chart_labels_opt = entry.chart_labels.as_deref();
    let chart_tickcounts_opt = entry.chart_tickcounts.as_deref();
    let chart_combos_opt = entry.chart_combos.as_deref();
    let chart_display_bpm_opt = entry.chart_display_bpm.as_deref();
    let chart_offset_opt = entry.chart_offset.as_deref();
    let chart_radar_values_opt = entry.chart_radar_values.as_deref();
    let chart_music_path = entry
        .chart_music
        .as_deref()
        .map(decode_unescape_owned)
        .unwrap_or_default();

    let metadata = chart_metadata_strings(
        fields,
        entry.chart_name,
        timing_format,
        ssc_version,
        extension,
    );
    let chart_style = entry
        .chart_style
        .as_ref()
        .map(|bytes| decode_unescape_owned(bytes))
        .unwrap_or_default();

    let compute_patterns = lanes == 4 && options.compute_pattern_counts;
    let want_parity_rows =
        matches!(lanes, 4 | 8) && (options.compute_tech_counts || options.compute_note_annotations);
    let routine =
        routine_stepstype_lanes(fields[0]).map(|_| RoutineChart::parse(chart_data, lanes));
    let rows_collected = compute_patterns || want_parity_rows;
    rows4.clear();
    rows8.clear();
    let notes = collect_notes.then_some(&mut *chart_notes);
    let mut stats_are_judged = false;
    let (mut minimized_chart, mut stats, measure_densities, row_to_beat, last_beat) =
        if let Some(routine) = &routine {
            if lanes == 8 {
                stats::minimize_routine_rows_in(routine, rows8, notes)
            } else {
                stats::minimize_routine_rows_in::<10>(
                    routine,
                    &mut stats::TypedRowsScratch::default(),
                    notes,
                )
            }
        } else if !rows_collected {
            let (minimized, is_judged) = stats::minimize_chart_judged(chart_data, lanes, notes);
            stats_are_judged = is_judged;
            minimized
        } else if lanes == 8 {
            reserve_rows(rows8, entry, later_entries);
            minimize_typed(chart_data, rows8, notes)
        } else {
            reserve_rows(rows4, entry, later_entries);
            minimize_typed(chart_data, rows4, notes)
        };
    stats_are_judged |= rows4.is_judged() || rows8.is_judged();
    let rows4 = rows4.rows();
    let rows8 = rows8.rows();
    if let Some(pos) = minimized_chart.iter().rposition(|&b| b != b'\n') {
        minimized_chart.truncate(pos + 1);
    }

    let (chart_bpms, chart_bpms_norm) = chart_timing_tag_pair(chart_bpms_opt);
    let bpms_to_use = chart_bpms_norm.as_deref().unwrap_or(global_bpms_norm);
    let chart_stops = chart_timing_tag_raw(chart_stops_opt);
    let chart_speeds = chart_timing_tag_raw(chart_speeds_opt);
    let chart_delays = chart_timing_tag_raw(chart_delays_opt);
    let chart_scrolls = chart_timing_tag_raw(chart_scrolls_opt);
    let chart_warps = chart_timing_tag_raw(chart_warps_opt);
    let chart_fakes = chart_timing_tag_raw(chart_fakes_opt);

    let chart_bpms_timing = if allow_steps_timing {
        chart_bpms.as_deref()
    } else {
        None
    };
    let chart_stops_timing = if allow_steps_timing {
        chart_stops.as_deref()
    } else {
        None
    };
    let chart_delays_timing = if allow_steps_timing {
        chart_delays.as_deref()
    } else {
        None
    };
    let chart_warps_timing = if allow_steps_timing {
        chart_warps.as_deref()
    } else {
        None
    };
    let chart_speeds_timing = if allow_steps_timing {
        chart_speeds.as_deref()
    } else {
        None
    };
    let chart_scrolls_timing = if allow_steps_timing {
        chart_scrolls.as_deref()
    } else {
        None
    };
    let chart_fakes_timing = if allow_steps_timing {
        chart_fakes.as_deref()
    } else {
        None
    };
    let chart_time_signatures = chart_time_signatures_opt.and_then(|bytes| {
        let value = decode_trim_owned(bytes);
        if value.is_empty() { None } else { Some(value) }
    });
    let chart_labels = chart_labels_opt.and_then(|bytes| {
        let first_param = msd_first_param_bytes(bytes);
        let mut value = decode_unescape_owned(first_param);
        value.retain(|ch| !ch.is_control());
        trim_owned(&mut value);
        if value.is_empty() { None } else { Some(value) }
    });
    let chart_tickcounts = chart_tickcounts_opt.and_then(|bytes| {
        std::str::from_utf8(bytes)
            .ok()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    let chart_combos = chart_combos_opt.and_then(|bytes| {
        std::str::from_utf8(bytes)
            .ok()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    let chart_attacks = chart_attacks_opt
        .and_then(|bytes| {
            std::str::from_utf8(bytes)
                .ok()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            // Chart attacks was blank (after trimming) or absent - try again with global attacks
            global_attacks_opt.and_then(|bytes| {
                std::str::from_utf8(bytes)
                    .ok()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
        });
    let chart_has_own_attacks = chart_attacks.is_some() && entry.chart_attacks.is_some();
    let chart_display_bpm = chart_display_bpm_tag(chart_display_bpm_opt);
    let timing_src = crate::timing::resolve_chart_timing(
        allow_steps_timing,
        song_offset,
        chart_offset_opt,
        chart_bpms_opt,
        chart_stops_opt,
        chart_delays_opt,
        chart_warps_opt,
        chart_speeds_opt,
        chart_scrolls_opt,
        chart_fakes_opt,
        chart_time_signatures_opt,
        chart_labels_opt,
        chart_tickcounts_opt,
        chart_combos_opt,
        global_bpms_raw,
        global_stops_raw,
        global_delays_raw,
        global_warps_raw,
        global_speeds_raw,
        global_scrolls_raw,
        global_fakes_raw,
    );
    let chart_offset = timing_src.chart_offset_seconds;
    let cached_radar_values = if extension.eq_ignore_ascii_case("sm") {
        parse_radar_values_bytes(Some(fields[4]), false)
    } else {
        parse_radar_values_bytes(chart_radar_values_opt, true)
    };
    let chart_has_own_timing = timing_src.chart_has_own_timing;
    let timing_key = chart_has_own_timing.then(|| chart_timing_key(entry));
    let timing_segments = if chart_has_own_timing {
        if chart_timing_cache.key == timing_key {
            Arc::clone(
                chart_timing_cache
                    .segments
                    .as_ref()
                    .expect("a cached chart timing key has timing segments"),
            )
        } else {
            let segments = Arc::new(compute_timing_segments(
                chart_bpms_timing,
                timing_src.global_bpms,
                chart_stops_timing,
                timing_src.global_stops,
                chart_delays_timing,
                timing_src.global_delays,
                chart_warps_timing,
                timing_src.global_warps,
                chart_speeds_timing,
                timing_src.global_speeds,
                chart_scrolls_timing,
                timing_src.global_scrolls,
                chart_fakes_timing,
                timing_src.global_fakes,
                timing_format,
                true,
            ));
            chart_timing_cache.key = timing_key;
            chart_timing_cache.segments = Some(Arc::clone(&segments));
            chart_timing_cache.timing = None;
            segments
        }
    } else {
        Arc::clone(global_timing_segments)
    };
    let bpm_map = if chart_has_own_timing {
        let bpms = timing_segments
            .bpms
            .iter()
            .map(|(beat, bpm)| (f64::from(*beat), f64::from(*bpm)));
        chart_bpm_scratch.clear();
        chart_bpm_scratch.extend(bpms);
        chart_bpm_scratch.as_slice()
    } else {
        global_bpm_map
    };

    let routine_note_data = routine.map(|chart| chart.minimized_participants(lanes));
    let metrics = compute_derived_chart_metrics(
        &measure_densities,
        bpm_map,
        routine_note_data.as_deref().unwrap_or(&minimized_chart),
        bpms_to_use,
        stream_tokens,
    );

    let pattern_analysis = compute_patterns.then(|| {
        analyze_patterns_from_rows_with_scratch(
            rows4,
            options.mono_threshold,
            compiled_custom_patterns,
            custom_counts,
        )
    });
    let (detected_patterns, (anchor_left, anchor_down, anchor_up, anchor_right)) = pattern_analysis
        .as_ref()
        .map_or(([0u32; PATTERN_COUNT], (0, 0, 0, 0)), |analysis| {
            (analysis.detected_patterns, analysis.anchors)
        });

    let (facing_left, facing_right, mono_total, mono_percent_raw, candle_total, candle_percent_raw) =
        pattern_analysis
            .as_ref()
            .map_or((0, 0, 0, 0.0, 0, 0.0), |analysis| {
                compute_mono_and_candle_stats(analysis.facing_steps, &stats, &detected_patterns)
            });
    let mono_percent = round_dp(mono_percent_raw, 2);
    let candle_percent = round_dp(candle_percent_raw, 2);

    let custom_patterns =
        pattern_analysis.map_or_else(Vec::new, |analysis| analysis.custom_patterns);

    let timing = if chart_has_own_timing {
        chart_timing_cache
            .timing
            .get_or_insert_with(|| timing_data_from_segments(chart_offset, 0.0, &timing_segments))
    } else {
        global_timing.get_or_insert_with(|| {
            timing_data_from_segments(song_offset, 0.0, global_timing_segments)
        })
    };

    let duration_seconds =
        duration::chart_duration_seconds(last_beat, timing, TimingOffsets::default());
    let chart_length = if last_beat <= 0.0 {
        0
    } else {
        let time_chart_f64 = get_time_for_beat(timing, last_beat);
        (time_chart_f64 + (song_offset - chart_offset)).floor() as i32
    };

    let mut measure_nps_vec = compute_measure_nps_vec_with_timing(&measure_densities, timing);
    let (max_nps_raw, median_nps_raw) = get_nps_stats_with_scratch(&measure_nps_vec, nps_scratch);
    let max_nps = round_sig_figs_6(max_nps_raw);
    let median_nps = round_dp(median_nps_raw, 2);
    for nps in &mut measure_nps_vec {
        *nps = round_sig_figs_6(*nps);
    }

    let raw_holding = stats.holding;
    let reuse_base_stats = !has_nonjudgable_rows(timing)
        && (stats_are_judged || stats.holds == 0 && stats.rolls == 0 && stats.lifts == 0);
    let has_hold_notes = stats.holds != 0 || stats.rolls != 0;
    let text_stats = || {
        if has_hold_notes {
            compute_timing_aware_stats_with_row_to_beat(
                &minimized_chart,
                lanes,
                timing,
                &row_to_beat,
            )
        } else {
            stats::compute_no_hold_stats(&minimized_chart, lanes, timing, &row_to_beat)
        }
    };
    let (tech_counts, mut timing_stats, note_annotations) = match lanes {
        4 => {
            let timing_stats = if reuse_base_stats {
                std::mem::take(&mut stats)
            } else if !rows_collected {
                text_stats()
            } else if stats.holds == 0 && stats.rolls == 0 {
                compute_timing_aware_stats_no_holds_from_rows::<4>(rows4, timing, &row_to_beat)
            } else {
                compute_timing_aware_stats_from_rows_with_row_to_beat::<4>(
                    rows4,
                    timing,
                    &row_to_beat,
                )
            };
            let (tech_counts, note_annotations) = parity_outputs(
                rows4,
                &row_to_beat,
                timing,
                has_hold_notes,
                parity_scratch4,
                entry,
                later_entries,
                options,
            );
            (tech_counts, timing_stats, note_annotations)
        }
        8 => {
            let timing_stats = if reuse_base_stats {
                std::mem::take(&mut stats)
            } else if !rows_collected {
                text_stats()
            } else if stats.holds == 0 && stats.rolls == 0 {
                compute_timing_aware_stats_no_holds_from_rows::<8>(rows8, timing, &row_to_beat)
            } else {
                compute_timing_aware_stats_from_rows_with_row_to_beat::<8>(
                    rows8,
                    timing,
                    &row_to_beat,
                )
            };
            let (tech_counts, note_annotations) = parity_outputs(
                rows8,
                &row_to_beat,
                timing,
                has_hold_notes,
                parity_scratch8,
                entry,
                later_entries,
                options,
            );
            (tech_counts, timing_stats, note_annotations)
        }
        _ => {
            let tech_counts = step_parity::TechCounts::default();
            let timing_stats = if reuse_base_stats {
                std::mem::take(&mut stats)
            } else {
                text_stats()
            };
            let note_annotations = options.compute_note_annotations.then(Vec::new);
            (tech_counts, timing_stats, note_annotations)
        }
    };
    timing_stats.holding = raw_holding;
    let mines_nonfake = timing_stats.mines;
    stats = timing_stats;

    let elapsed_chart = chart_start_time.elapsed();

    Some((
        ChartSummary {
            step_type_str: metadata.step_type,
            step_artist_str: metadata.step_artist,
            description_str: metadata.description,
            chart_name_str: metadata.chart_name,
            chart_style_str: chart_style,
            difficulty_str: metadata.difficulty,
            rating_str: metadata.rating,
            tech_notation_str: metadata.tech_notation,
            tier_bpm: metrics.tier_bpm,
            matrix_rating: metrics.matrix_rating,
            matrix_profile: metrics.matrix_profile,
            stats,
            stream_counts: metrics.stream_counts,
            total_streams: metrics.total_streams,
            mines_nonfake,
            total_measures: measure_densities.len(),
            sn_detailed_breakdown: metrics.sn_detailed_breakdown,
            sn_partial_breakdown: metrics.sn_partial_breakdown,
            sn_simple_breakdown: metrics.sn_simple_breakdown,
            detailed_breakdown: metrics.detailed_breakdown,
            partial_breakdown: metrics.partial_breakdown,
            simple_breakdown: metrics.simple_breakdown,
            max_nps,
            median_nps,
            duration_seconds,
            detected_patterns,
            anchor_left,
            anchor_down,
            anchor_up,
            anchor_right,
            facing_left,
            facing_right,
            mono_total,
            mono_percent,
            candle_total,
            candle_percent,
            tech_counts,
            note_annotations,
            custom_patterns,
            short_hash: metrics.short_hash,
            bpm_neutral_hash: metrics.bpm_neutral_hash,
            elapsed: elapsed_chart,
            measure_densities,
            measure_nps_vec,
            row_to_beat,
            timing_segments,
            chart_offset_seconds: chart_offset,
            chart_has_own_timing,
            minimized_note_data: minimized_chart,
            routine_note_data,
            music_path: chart_music_path,
            chart_attacks,
            chart_has_own_attacks,
            chart_stops,
            chart_speeds,
            chart_scrolls,
            chart_bpms,
            chart_bpms_norm,
            chart_delays,
            chart_warps,
            chart_fakes,
            chart_display_bpm,
            chart_time_signatures,
            chart_labels,
            chart_tickcounts,
            chart_combos,
            cached_radar_values,
        },
        chart_length,
    ))
}

/// # Errors
///
/// Returns an error when the extension is unsupported, parsing fails, or no
/// supported chart is present.
pub fn analyze(
    simfile_data: &[u8],
    extension: &str,
    options: &AnalysisOptions,
) -> Result<SimfileSummary, String> {
    let mut scratch = AnalysisScratch::default();
    analyze_with_scratch(simfile_data, extension, options, &mut scratch)
}

/// Analyzes a simfile while reusing caller-owned temporary storage.
///
/// This produces the same owned summary as [`analyze`]. Reusing one workspace
/// across a batch avoids rebuilding large parity arenas and scratch buffers for
/// every file.
///
/// # Errors
///
/// Returns an error when the extension is unsupported, parsing fails, or no
/// supported chart is present.
pub fn analyze_with_scratch(
    simfile_data: &[u8],
    extension: &str,
    options: &AnalysisOptions,
    scratch: &mut AnalysisScratch,
) -> Result<SimfileSummary, String> {
    analyze_with_scratch_impl::<(), fn(ParsedChartNote)>(
        AnalysisSource::Bytes(simfile_data),
        extension,
        options,
        scratch,
        None,
        None,
        None,
    )
}

/// Analyzes a simfile with precompiled options and reusable storage.
///
/// # Errors
///
/// Returns an error when the extension is unsupported, parsing fails, or no
/// supported chart is present.
pub fn analyze_prepared_in(
    simfile_data: &[u8],
    extension: &str,
    prepared: &PreparedAnalysis,
    scratch: &mut AnalysisScratch,
) -> Result<SimfileSummary, String> {
    analyze_with_scratch_impl::<(), fn(ParsedChartNote)>(
        AnalysisSource::Bytes(simfile_data),
        extension,
        &prepared.options,
        scratch,
        Some(&prepared.custom_patterns),
        None,
        None,
    )
}

/// Analyzes a simfile and builds caller-owned chart notes during minimization.
///
/// The vectors written to `chart_notes` align one-to-one with `summary.charts`.
/// RSSP uses reusable scratch storage for intermediate events and invokes
/// `map_note` only after hold tails and invalid heads are resolved.
///
/// # Errors
///
/// Returns an error when the extension is unsupported, parsing fails, or no
/// supported chart is present.
pub fn analyze_prepared_in_with_notes<T>(
    simfile_data: &[u8],
    extension: &str,
    prepared: &PreparedAnalysis,
    scratch: &mut AnalysisScratch,
    chart_notes: &mut Vec<Vec<T>>,
    mut map_note: impl FnMut(ParsedChartNote) -> T,
) -> Result<SimfileSummary, String> {
    analyze_with_scratch_impl::<T, _>(
        AnalysisSource::Bytes(simfile_data),
        extension,
        &prepared.options,
        scratch,
        Some(&prepared.custom_patterns),
        Some(chart_notes),
        Some(&mut map_note),
    )
}

/// Analyzes sections already returned by [`extract_sections`] and collects notes.
/// Pass the same extension used to extract the sections.
///
/// # Errors
///
/// Returns an error when no supported chart is present.
pub fn analyze_sections_with_notes<T>(
    sections: &ParsedSimfileData<'_>,
    extension: &str,
    prepared: &PreparedAnalysis,
    scratch: &mut AnalysisScratch,
    chart_notes: &mut Vec<Vec<T>>,
    mut map_note: impl FnMut(ParsedChartNote) -> T,
) -> Result<SimfileSummary, String> {
    analyze_with_scratch_impl::<T, _>(
        AnalysisSource::Sections(sections),
        extension,
        &prepared.options,
        scratch,
        Some(&prepared.custom_patterns),
        Some(chart_notes),
        Some(&mut map_note),
    )
}

enum AnalysisSource<'a> {
    Bytes(&'a [u8]),
    Sections(&'a ParsedSimfileData<'a>),
}

// This is the linear analysis pipeline; splitting it would obscure scratch
// ownership and introduce extra handoffs along the hot path.
#[allow(clippy::too_many_lines)]
#[allow(clippy::similar_names)]
fn analyze_with_scratch_impl<T, MapNote: FnMut(ParsedChartNote) -> T>(
    source: AnalysisSource<'_>,
    extension: &str,
    options: &AnalysisOptions,
    scratch: &mut AnalysisScratch,
    prepared_patterns: Option<&CompiledCustomPatterns>,
    mut chart_notes: Option<&mut Vec<Vec<T>>>,
    mut map_note: Option<&mut MapNote>,
) -> Result<SimfileSummary, String> {
    let total_start_time = Instant::now();

    let extracted;
    let parsed_data = match source {
        AnalysisSource::Bytes(bytes) => {
            extracted = extract_sections(bytes, extension).map_err(|e| e.to_string())?;
            &extracted
        }
        AnalysisSource::Sections(sections) => sections,
    };

    let mut title_str = parsed_data.title.map_or_else(
        || "<invalid-title>".to_string(),
        |b| {
            let mut value = decode_unescape_owned(b);
            value.retain(|ch| !ch.is_control());
            value
        },
    );
    if options.strip_tags {
        // Title stripping returns a suffix at a UTF-8 boundary.
        let prefix = title_str.len() - strip_title_tags(&title_str).len();
        if prefix != 0 {
            title_str.drain(..prefix);
        }
    }
    trim_owned(&mut title_str);

    let mut subtitle_str = parsed_data
        .subtitle
        .map(|b| decode_unescape_trim(b).into_owned())
        .unwrap_or_default();
    let mut artist_str = parsed_data
        .artist
        .map(|b| decode_unescape_trim(b).into_owned())
        .unwrap_or_default();
    let genre_str = parsed_data
        .genre
        .map(|b| decode_unescape_trim(b).into_owned())
        .unwrap_or_default();
    let mut titletranslit_str = parsed_data
        .title_translit
        .map(decode_unescape_owned)
        .unwrap_or_default();
    let mut subtitletranslit_str = parsed_data
        .subtitle_translit
        .map(decode_unescape_owned)
        .unwrap_or_default();
    let mut artisttranslit_str = parsed_data
        .artist_translit
        .map(decode_unescape_owned)
        .unwrap_or_default();
    let origin_str = parsed_data
        .origin
        .map(decode_unescape_owned)
        .unwrap_or_default();
    let credit_str = parsed_data
        .credit
        .map(decode_unescape_owned)
        .unwrap_or_default();
    let banner_path_str = parsed_data
        .banner
        .map(decode_unescape_owned)
        .unwrap_or_default();
    let background_path_str = parsed_data
        .background
        .map(decode_unescape_owned)
        .unwrap_or_default();
    let cdtitle_path_str = parsed_data
        .cdtitle
        .map(decode_unescape_owned)
        .unwrap_or_default();
    let jacket_path_str = parsed_data
        .jacket
        .map(decode_unescape_owned)
        .unwrap_or_default();
    let music_path_str = parsed_data
        .music
        .map(decode_unescape_owned)
        .unwrap_or_default();
    let previewvid_str = parsed_data
        .previewvid
        .map(decode_unescape_owned)
        .unwrap_or_default();
    let cdimage_str = parsed_data
        .cdimage
        .map(decode_unescape_owned)
        .unwrap_or_default();
    let discimage_str = parsed_data
        .discimage
        .map(decode_unescape_owned)
        .unwrap_or_default();
    let lyricspath_str = parsed_data
        .lyricspath
        .map(decode_unescape_owned)
        .unwrap_or_default();
    let selectable_bool = selectable_value(parsed_data.selectable);
    let timing_format = timing_format_from_ext(extension);
    let display_bpm_str = parsed_data
        .display_bpm
        .map(decode_unescape_owned)
        .unwrap_or_default();

    if options.translate_markers {
        crate::translate::replace_markers_in_place(&mut title_str);
        crate::translate::replace_markers_in_place(&mut subtitle_str);
        crate::translate::replace_markers_in_place(&mut artist_str);
        crate::translate::replace_markers_in_place(&mut titletranslit_str);
        crate::translate::replace_markers_in_place(&mut subtitletranslit_str);
        crate::translate::replace_markers_in_place(&mut artisttranslit_str);
    }
    if artist_str.is_empty() && artisttranslit_str.trim().is_empty() {
        artist_str = "Unknown artist".to_string();
        artisttranslit_str = "Unknown artist".to_string();
    }
    let offset = parse_offset_seconds(parsed_data.offset);
    let ssc_version = parse_version(parsed_data.version, timing_format);
    let sample_start = parsed_data
        .sample_start
        .and_then(|b| std::str::from_utf8(b).ok())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let sample_length = parsed_data
        .sample_length
        .and_then(|b| std::str::from_utf8(b).ok())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let global_bpms_raw = std::str::from_utf8(parsed_data.bpms.unwrap_or(b"<invalid-bpms>"))
        .unwrap_or("<invalid-bpms>");
    let (cleaned_global_bpms, normalized_global_bpms) = clean_norm_map_cow(global_bpms_raw);
    let global_stops_raw = parsed_data
        .stops
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("");
    let (cleaned_global_stops, normalized_global_stops) = clean_norm_map_cow(global_stops_raw);
    let global_delays_raw = parsed_data
        .delays
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("");
    let (cleaned_global_delays, normalized_global_delays) = clean_norm_map_cow(global_delays_raw);
    let global_warps_raw = parsed_data
        .warps
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("");
    let (cleaned_global_warps, normalized_global_warps) = clean_norm_map_cow(global_warps_raw);
    let global_speeds_raw = parsed_data
        .speeds
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("");
    let (cleaned_global_speeds, normalized_global_speeds) =
        clean_norm_speeds_cow(global_speeds_raw);
    let global_scrolls_raw = parsed_data
        .scrolls
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("");
    let (cleaned_global_scrolls, normalized_global_scrolls) =
        clean_norm_map_cow(global_scrolls_raw);
    let global_fakes_raw = parsed_data
        .fakes
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("");
    let (cleaned_global_fakes, normalized_global_fakes) = clean_norm_map_cow(global_fakes_raw);
    let normalized_global_time_signatures = parsed_data
        .time_signatures
        .and_then(|b| std::str::from_utf8(b).ok())
        .map_or("", str::trim)
        .to_string();
    let normalized_global_labels = parsed_data
        .labels
        .map(|b| {
            let first_param = msd_first_param_bytes(b);
            let mut value = decode_unescape_owned(first_param);
            value.retain(|ch| !ch.is_control());
            value
        })
        .unwrap_or_default();
    let normalized_global_tickcounts = parsed_data
        .tickcounts
        .and_then(|b| std::str::from_utf8(b).ok())
        .map_or("", str::trim)
        .to_string();
    let normalized_global_combos = parsed_data
        .combos
        .and_then(|b| std::str::from_utf8(b).ok())
        .map_or("", str::trim)
        .to_string();
    let normalized_global_bgchanges = parsed_data
        .bgchanges
        .and_then(|b| std::str::from_utf8(b).ok())
        .map_or("", str::trim)
        .to_string();
    let normalized_global_fgchanges = parsed_data
        .fgchanges
        .and_then(|b| std::str::from_utf8(b).ok())
        .map_or("", str::trim)
        .to_string();
    let normalized_global_keysounds = parsed_data
        .keysounds
        .and_then(|b| std::str::from_utf8(b).ok())
        .map_or("", str::trim)
        .to_string();
    let normalized_global_attacks = parsed_data
        .attacks
        .as_deref()
        .and_then(|b| std::str::from_utf8(b).ok())
        .map_or("", str::trim)
        .to_string();
    let last_second_hint = parsed_data
        .last_second_hint
        .map(|b| parse_offset_seconds(Some(b)))
        .filter(|&n| n > 0.0);

    let allow_steps_timing = steps_timing_allowed(ssc_version, timing_format);
    let owned_patterns;
    let compiled_custom_patterns = if let Some(compiled) = prepared_patterns {
        compiled
    } else {
        owned_patterns = if options.compute_pattern_counts && !options.custom_patterns.is_empty() {
            compile_custom_patterns(&options.custom_patterns)
        } else {
            compiled_custom_empty()
        };
        &owned_patterns
    };
    let global_timing_segments = Arc::new(compute_timing_segments(
        None,
        &cleaned_global_bpms,
        None,
        &cleaned_global_stops,
        None,
        &cleaned_global_delays,
        None,
        &cleaned_global_warps,
        None,
        &cleaned_global_speeds,
        None,
        &cleaned_global_scrolls,
        None,
        &cleaned_global_fakes,
        timing_format,
        true,
    ));
    let global_bpms = global_timing_segments
        .bpms
        .iter()
        .map(|(beat, bpm)| (f64::from(*beat), f64::from(*bpm)));
    scratch.global_bpm_map.clear();
    scratch.global_bpm_map.extend(global_bpms);
    let global_bpm_map = scratch.global_bpm_map.as_slice();
    let (min_bpm_i32, max_bpm_i32, median_bpm_raw, average_bpm_raw) =
        compute_bpm_range_and_stats_with_scratch(global_bpm_map, &mut scratch.bpm_values);
    let median_bpm = round_dp(median_bpm_raw, 2);
    let average_bpm = round_dp(average_bpm_raw, 2);
    let global_attacks_opt = parsed_data.attacks.as_deref();

    let entries = &parsed_data.notes_list;
    let entry_count = entries.len();
    let mut chart_summaries = Vec::with_capacity(entry_count);
    let collect_notes = chart_notes.is_some();
    if let Some(chart_notes) = &mut chart_notes {
        chart_notes.clear();
        chart_notes.reserve(entry_count);
    }
    let mut total_length = 0i32;
    let mut global_timing = None;
    let mut chart_timing_cache = ChartTimingCache::default();
    let options_ref = &options;
    let compiled_custom_patterns_ref = compiled_custom_patterns;
    for (index, entry) in entries.iter().enumerate() {
        if let Some((summary, chart_length)) = build_chart_summary(
            entry,
            &entries[index + 1..],
            global_attacks_opt,
            &cleaned_global_bpms,
            &cleaned_global_stops,
            &cleaned_global_delays,
            &cleaned_global_warps,
            &cleaned_global_speeds,
            &cleaned_global_scrolls,
            &cleaned_global_fakes,
            &normalized_global_bpms,
            &global_timing_segments,
            &mut global_timing,
            &mut chart_timing_cache,
            global_bpm_map,
            offset,
            extension,
            timing_format,
            ssc_version,
            allow_steps_timing,
            compiled_custom_patterns_ref,
            &mut scratch.parity4,
            &mut scratch.parity8,
            &mut scratch.rows4,
            &mut scratch.rows8,
            &mut scratch.chart_bpm_map,
            &mut scratch.nps,
            &mut scratch.custom_counts,
            &mut scratch.stream_tokens,
            &mut scratch.chart_notes,
            collect_notes,
            options_ref,
        ) {
            if chart_length > total_length {
                total_length = chart_length;
            }
            chart_summaries.push(summary);
            if let (Some(chart_notes), Some(map_note)) = (&mut chart_notes, &mut map_note) {
                chart_notes.push(scratch.chart_notes.drain_mapped(&mut **map_note));
            }
        }
    }

    if chart_summaries.is_empty() {
        return Err("No matching steps".to_string());
    }

    let total_elapsed = total_start_time.elapsed();

    let offset_rounded = round_dp(offset, 3);
    Ok(SimfileSummary {
        title_str,
        subtitle_str,
        artist_str,
        genre_str,
        titletranslit_str,
        subtitletranslit_str,
        artisttranslit_str,
        origin_str,
        credit_str,
        offset: offset_rounded,
        normalized_bpms: normalized_global_bpms,
        normalized_stops: normalized_global_stops,
        normalized_delays: normalized_global_delays,
        normalized_warps: normalized_global_warps,
        normalized_speeds: normalized_global_speeds,
        normalized_scrolls: normalized_global_scrolls,
        normalized_fakes: normalized_global_fakes,
        normalized_time_signatures: normalized_global_time_signatures,
        normalized_labels: normalized_global_labels,
        normalized_tickcounts: normalized_global_tickcounts,
        normalized_combos: normalized_global_combos,
        normalized_bgchanges: normalized_global_bgchanges,
        normalized_fgchanges: normalized_global_fgchanges,
        normalized_keysounds: normalized_global_keysounds,
        normalized_attacks: normalized_global_attacks,
        ssc_version,
        timing_format,
        banner_path: banner_path_str,
        background_path: background_path_str,
        cdtitle_path: cdtitle_path_str,
        jacket_path: jacket_path_str,
        music_path: music_path_str,
        display_bpm_str,
        sample_start,
        sample_length,
        min_bpm: f64::from(min_bpm_i32),
        max_bpm: f64::from(max_bpm_i32),
        median_bpm,
        average_bpm,
        total_length,
        pattern_counts_enabled: options.compute_pattern_counts,
        tech_counts_enabled: options.compute_tech_counts,
        charts: chart_summaries,
        total_elapsed,
        global_timing_segments,
        previewvid_path: previewvid_str,
        cdimage_path: cdimage_str,
        discimage_path: discimage_str,
        lyrics_path: lyricspath_str,
        selectable: selectable_bool,
        last_second_hint,
    })
}

/// Computes the canonical chart hashes without running the full analysis.
///
/// # Errors
///
/// Returns an error when `extension` is unsupported or the simfile cannot be
/// parsed into chart sections.
pub fn compute_all_hashes(
    simfile_data: &[u8],
    extension: &str,
) -> Result<Vec<ChartHashInfo>, String> {
    // 1. Parse the file structure (fast, just byte slicing)
    let parsed_data = extract_sections(simfile_data, extension).map_err(|e| e.to_string())?;
    let timing_format = timing_format_from_ext(extension);
    let ssc_version = parse_version(parsed_data.version, timing_format);

    // 2. Prepare Global BPMs
    let global_bpms_raw = std::str::from_utf8(parsed_data.bpms.unwrap_or(b"")).unwrap_or("");
    let normalized_global_bpms = normalize_float_digits(global_bpms_raw);

    let entries = parsed_data.notes_list;
    let mut results = Vec::with_capacity(entries.len());
    let mut hash_scratch = crate::hash::NoteHashScratch::default();

    // Call-local, caller-thread cache holds one normalized map, capped by one
    // source tag. It warms on a local-map miss and replaces without pruning or
    // I/O; return frees it on the caller thread. Hits compare one raw slice.
    // Moving the key preserves its ownership while consumed entries drop normally.
    // Misses parse a tag once; hits compare at most its byte length. This
    // load-time API does no gameplay work. Hash benchmarks instrument costs.
    let mut last_chart_bpms: Option<(Cow<'_, [u8]>, String)> = None;
    for entry in entries {
        // 3. Split fields to get Metadata (StepType, Difficulty)
        if entry.field_count < 5 {
            continue;
        }
        let fields = entry.fields;
        let chart_data = entry.note_data;
        let Some(lanes) = supported_stepstype_lanes_bytes(fields[0]) else {
            continue;
        };

        let step_type = decode_unescape_trim(fields[0]).into_owned();
        let description = decode_chart_desc(fields[1], timing_format, ssc_version);
        let difficulty_raw = decode_unescape_trim(fields[2]);
        let meter_raw = decode_unescape_trim(fields[3]);
        let difficulty = resolve_difficulty_label(
            difficulty_raw.as_ref(),
            description.as_ref(),
            meter_raw.as_ref(),
            extension,
        );

        // 4. Normalize BPMs (Required for Hash consistency)
        let bpms_to_use = match entry.chart_bpms {
            None => normalized_global_bpms.as_str(),
            Some(raw) if raw.as_ref() == global_bpms_raw.as_bytes() => {
                normalized_global_bpms.as_str()
            }
            Some(raw) => {
                if last_chart_bpms.as_ref().is_some_and(|(key, _)| *key != raw) {
                    last_chart_bpms = None;
                }
                &last_chart_bpms
                    .get_or_insert_with(|| {
                        let normalized =
                            normalize_float_digits(std::str::from_utf8(raw.as_ref()).unwrap_or(""));
                        (raw, normalized)
                    })
                    .1
            }
        };

        let hash = if routine_stepstype_lanes(fields[0]).is_some() {
            let chart = RoutineChart::parse(chart_data, lanes);
            crate::hash::compute_chart_hash(&chart.minimized_participants(lanes), bpms_to_use)
        } else {
            crate::hash::compute_note_data_hash_with_scratch(
                chart_data,
                lanes,
                bpms_to_use,
                &mut hash_scratch,
            )
        };

        results.push(ChartHashInfo {
            step_type,
            difficulty,
            hash,
        });
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::{
        AnalysisOptions, AnalysisScratch, ChartNoteType, ParsedChartNote, PreparedAnalysis,
        analyze, analyze_prepared_in, analyze_prepared_in_with_notes, analyze_with_scratch,
        compute_all_hashes, decode_trim_owned, decode_unescape_owned,
    };
    use crate::parse::{decode_bytes, unescape_tag};

    const FIXTURE: &[u8] = include_bytes!("../benches/fixtures/hash_fixture.ssc");
    const LOCAL_TIMING: &[u8] = concat!(
        "#VERSION:0.83;\n#BPMS:0=120,8=180;\n",
        "#NOTEDATA:;\n#STEPSTYPE:dance-single;\n",
        "#DESCRIPTION:local timing;\n#DIFFICULTY:Challenge;\n#METER:10;\n#CREDIT:;\n",
        "#BPMS:0=150,4=200;\n#NOTES:\n1000\n0100\n0010\n0001\n;\n"
    )
    .as_bytes();

    fn json(summary: &crate::SimfileSummary) -> Vec<u8> {
        let mut out = Vec::new();
        crate::report::write_reports(summary, crate::report::OutputMode::JSON, &mut out)
            .expect("summary should serialize");
        out
    }

    #[test]
    fn reused_analysis_scratch_preserves_output() {
        let options = AnalysisOptions {
            compute_note_annotations: true,
            ..AnalysisOptions::default()
        };
        let expected = analyze(FIXTURE, "ssc", &options).expect("analysis should succeed");
        let mut scratch = AnalysisScratch::default();

        let first = analyze_with_scratch(FIXTURE, "ssc", &options, &mut scratch)
            .expect("first reused analysis should succeed");
        let scratch_capacities = (
            scratch.global_bpm_map.capacity(),
            scratch.chart_bpm_map.capacity(),
            scratch.bpm_values.capacity(),
            scratch.rows4.row_capacity(),
            scratch.rows8.row_capacity(),
        );
        let second = analyze_with_scratch(FIXTURE, "ssc", &options, &mut scratch)
            .expect("second reused analysis should succeed");

        assert_eq!(json(&first), json(&expected));
        assert_eq!(json(&second), json(&expected));
        assert!(scratch_capacities.0 > 0 && scratch_capacities.2 > 0);
        assert!(scratch_capacities.3 > 0);
        assert_eq!(
            (
                scratch.global_bpm_map.capacity(),
                scratch.chart_bpm_map.capacity(),
                scratch.bpm_values.capacity(),
                scratch.rows4.row_capacity(),
                scratch.rows8.row_capacity(),
            ),
            scratch_capacities
        );

        let expected =
            analyze(LOCAL_TIMING, "ssc", &options).expect("local timing analysis should succeed");
        let first = analyze_with_scratch(LOCAL_TIMING, "ssc", &options, &mut scratch)
            .expect("local timing analysis should succeed");
        let chart_capacity = scratch.chart_bpm_map.capacity();
        let second = analyze_with_scratch(LOCAL_TIMING, "ssc", &options, &mut scratch)
            .expect("repeated local timing analysis should succeed");
        assert_eq!(json(&first), json(&expected));
        assert_eq!(json(&second), json(&expected));
        assert!(chart_capacity > 0);
        assert_eq!(scratch.chart_bpm_map.capacity(), chart_capacity);
    }

    #[test]
    fn repeated_chart_timing_cache_preserves_output() {
        const REPEATED_TIMING: &[u8] = concat!(
            "#VERSION:0.83;\n#TITLE:Repeated Timing;\n#BPMS:0=120;\n",
            "#NOTEDATA:;\n#STEPSTYPE:dance-single;\n#DESCRIPTION:first;\n",
            "#DIFFICULTY:Easy;\n#METER:5;\n#CREDIT:;\n#OFFSET:0.125;\n",
            "#BPMS:0=150,4=180;\n#STOPS:2=0.125;\n#DELAYS:3=0.0625;\n",
            "#WARPS:8=1;\n#SPEEDS:0=1=0=0,4=1.5=2=0;\n",
            "#SCROLLS:0=1,8=0.5;\n#FAKES:12=1;\n",
            "#NOTES:\n1000\n0100\n0010\n0001\n;\n",
            "#NOTEDATA:;\n#STEPSTYPE:dance-single;\n#DESCRIPTION:second;\n",
            "#DIFFICULTY:Hard;\n#METER:9;\n#CREDIT:;\n#OFFSET:0.125;\n",
            "#BPMS:0=150,4=180;\n#STOPS:2=0.125;\n#DELAYS:3=0.0625;\n",
            "#WARPS:8=1;\n#SPEEDS:0=1=0=0,4=1.5=2=0;\n",
            "#SCROLLS:0=1,8=0.5;\n#FAKES:12=1;\n",
            "#NOTES:\n0001\n0010\n0100\n1000\n;\n",
            "#NOTEDATA:;\n#STEPSTYPE:dance-single;\n#DESCRIPTION:changed;\n",
            "#DIFFICULTY:Challenge;\n#METER:12;\n#CREDIT:;\n#OFFSET:0.25;\n",
            "#BPMS:0=160,4=200;\n#STOPS:2=0.25;\n#DELAYS:3=0.125;\n",
            "#WARPS:8=2;\n#SPEEDS:0=1=0=0,4=2=2=0;\n",
            "#SCROLLS:0=1,8=0.75;\n#FAKES:12=2;\n",
            "#NOTES:\n1000\n0010\n0100\n0001\n;\n",
        )
        .as_bytes();
        let options = AnalysisOptions {
            compute_tech_counts: false,
            compute_pattern_counts: false,
            ..AnalysisOptions::default()
        };
        let mut cached_scratch = AnalysisScratch::default();
        let actual = analyze_with_scratch(REPEATED_TIMING, "ssc", &options, &mut cached_scratch)
            .expect("cached repeated timing analysis should succeed");

        assert_eq!(actual.charts.len(), 3);
        assert!(std::sync::Arc::ptr_eq(
            &actual.charts[0].timing_segments,
            &actual.charts[1].timing_segments,
        ));
        assert!(!std::sync::Arc::ptr_eq(
            &actual.charts[1].timing_segments,
            &actual.charts[2].timing_segments,
        ));
    }

    #[test]
    fn prepared_analysis_preserves_custom_pattern_output() {
        let options = AnalysisOptions {
            custom_patterns: vec!["LDR".to_string(), "RDL".to_string()],
            compute_tech_counts: false,
            ..AnalysisOptions::default()
        };
        let expected = analyze(FIXTURE, "ssc", &options).expect("analysis should succeed");
        let prepared = PreparedAnalysis::new(options.clone());
        let mut scratch = AnalysisScratch::default();
        let first = analyze_prepared_in(FIXTURE, "ssc", &prepared, &mut scratch)
            .expect("prepared analysis should succeed");
        let second = analyze_prepared_in(FIXTURE, "ssc", &prepared, &mut scratch)
            .expect("repeated prepared analysis should succeed");

        assert_eq!(prepared.options().custom_patterns, options.custom_patterns);
        assert_eq!(json(&first), json(&expected));
        assert_eq!(json(&second), json(&expected));
    }

    #[test]
    fn prepared_note_output_resolves_types_tails_and_invalid_heads() {
        const CHARTS: &[u8] = concat!(
            "#VERSION:0.83;\n#TITLE:Parsed Notes;\n#BPMS:0=120;\n",
            "#NOTEDATA:;\n#STEPSTYPE:dance-single;\n#DIFFICULTY:Challenge;\n",
            "#METER:1;\n#NOTES:\n1MLF\n2000\n3000\n0400\n0300\n2000\n1000\n3000\n;\n",
            "#NOTEDATA:;\n#STEPSTYPE:pump-double;\n#DIFFICULTY:Challenge;\n",
            "#METER:1;\n#NOTES:\n1000000001\n2000000000\n3000000000\n0000000000\n;\n",
        )
        .as_bytes();
        let prepared = PreparedAnalysis::new(AnalysisOptions::default());
        let mut scratch = AnalysisScratch::default();
        let mut chart_notes = Vec::new();

        let summary = analyze_prepared_in_with_notes(
            CHARTS,
            "ssc",
            &prepared,
            &mut scratch,
            &mut chart_notes,
            |note| note,
        )
        .unwrap();

        assert_eq!(chart_notes.len(), summary.charts.len());
        assert_eq!(
            chart_notes[0],
            [
                ParsedChartNote {
                    player: 0,
                    row_index: 0,
                    column: 0,
                    note_type: ChartNoteType::Tap,
                    tail_row_index: None,
                    keysound_index: None,
                },
                ParsedChartNote {
                    player: 0,
                    row_index: 0,
                    column: 1,
                    note_type: ChartNoteType::Mine,
                    tail_row_index: None,
                    keysound_index: None,
                },
                ParsedChartNote {
                    player: 0,
                    row_index: 0,
                    column: 2,
                    note_type: ChartNoteType::Lift,
                    tail_row_index: None,
                    keysound_index: None,
                },
                ParsedChartNote {
                    player: 0,
                    row_index: 0,
                    column: 3,
                    note_type: ChartNoteType::Fake,
                    tail_row_index: None,
                    keysound_index: None,
                },
                ParsedChartNote {
                    player: 0,
                    row_index: 1,
                    column: 0,
                    note_type: ChartNoteType::Hold,
                    tail_row_index: Some(2),
                    keysound_index: None,
                },
                ParsedChartNote {
                    player: 0,
                    row_index: 3,
                    column: 1,
                    note_type: ChartNoteType::Roll,
                    tail_row_index: Some(4),
                    keysound_index: None,
                },
                ParsedChartNote {
                    player: 0,
                    row_index: 6,
                    column: 0,
                    note_type: ChartNoteType::Tap,
                    tail_row_index: None,
                    keysound_index: None,
                },
            ]
        );
        assert_eq!(chart_notes[1].len(), 3);
        assert_eq!(chart_notes[1][0].column, 0);
        assert_eq!(chart_notes[1][1].column, 9);
        assert_eq!(chart_notes[1][2].tail_row_index, Some(2));

        let outer_capacity = chart_notes.capacity();
        let scratch_capacity = scratch.chart_notes.capacity();
        chart_notes.drain(..).for_each(drop);
        analyze_prepared_in_with_notes(
            CHARTS,
            "ssc",
            &prepared,
            &mut scratch,
            &mut chart_notes,
            |note| note,
        )
        .unwrap();
        assert_eq!(chart_notes.capacity(), outer_capacity);
        assert_eq!(scratch.chart_notes.capacity(), scratch_capacity);
    }

    #[test]
    fn cached_chart_bpms_preserve_report_output() {
        const CHART: &[u8] = concat!(
            "#VERSION:0.83;\n#BPMS:0=60;\n",
            "#NOTEDATA:;\n#STEPSTYPE:dance-single;\n",
            "#DESCRIPTION:cached BPMs;\n#DIFFICULTY:Challenge;\n#METER:10;\n#CREDIT:;\n",
            "#BPMS: 0 = 120, bad, 4.0004 = 150.9995;\n",
            "#NOTES:\n1000\n0100\n0010\n0001\n;\n"
        )
        .as_bytes();
        let summary = analyze(CHART, "ssc", &AnalysisOptions::default())
            .expect("chart BPM fixture should analyze");
        assert_eq!(
            summary.charts[0].chart_bpms_norm.as_deref(),
            Some("0.000=120.000,4.000=151.000")
        );

        let mut without_cache = summary.clone();
        without_cache
            .charts
            .first_mut()
            .expect("chart BPM fixture should contain a chart")
            .chart_bpms_norm = None;
        assert_eq!(json(&summary), json(&without_cache));
    }

    #[test]
    fn fast_timing_stats_keep_fakes_and_phantom_heads() {
        const CHARTS: &[u8] = concat!(
            "#VERSION:0.83;\n#BPMS:0=120;\n#FAKES:1=1;\n",
            "#NOTEDATA:;\n#STEPSTYPE:dance-single;\n#DIFFICULTY:Challenge;\n#METER:1;\n#NOTES:\n1L00\nM001\n2000\n1000\n;\n",
            "#NOTEDATA:;\n#STEPSTYPE:dance-double;\n#DIFFICULTY:Challenge;\n#METER:1;\n#NOTES:\n1L000000\nM0010000\n20000000\n10000000\n;\n",
            "#NOTEDATA:;\n#STEPSTYPE:pump-single;\n#DIFFICULTY:Challenge;\n#METER:1;\n#NOTES:\n1L000\nM0010\n20000\n10000\n;\n",
            "#NOTEDATA:;\n#STEPSTYPE:pump-double;\n#DIFFICULTY:Challenge;\n#METER:1;\n#NOTES:\n1L00000000\nM001000000\n2000000000\n1000000000\n;\n",
        ).as_bytes();
        let fast = AnalysisOptions {
            compute_tech_counts: false,
            compute_pattern_counts: false,
            ..Default::default()
        };
        let expected = crate::stats::ArrowStats {
            total_arrows: 3,
            left: 2,
            down: 1,
            total_steps: 2,
            jumps: 1,
            fakes: 2,
            lifts: 1,
            ..Default::default()
        };
        for options in [&fast, &AnalysisOptions::default()] {
            let summary = analyze(CHARTS, "ssc", options).expect("valid timing fixture");
            assert_eq!(summary.charts.len(), 4);
            for chart in summary.charts {
                assert_eq!(chart.stats, expected);
            }
        }
    }

    #[test]
    fn owned_metadata_decoding_matches_existing_semantics() {
        let cases: [&[u8]; 5] = [
            b"plain metadata",
            b"escaped\\: metadata",
            b"trailing slash\\",
            b"double\\\\slash",
            &[b' ', 0x93, b'T', b'i', b't', b'l', b'e', 0x94, b' '],
        ];

        for bytes in cases {
            let decoded = decode_bytes(bytes);
            assert_eq!(
                decode_unescape_owned(bytes),
                unescape_tag(decoded.as_ref()).as_ref()
            );
            assert_eq!(decode_trim_owned(bytes), decoded.trim());
        }
    }
    #[test]
    fn combined_parity_outputs_match_independent_analysis_options() {
        let counts = analyze(FIXTURE, "ssc", &AnalysisOptions::default())
            .expect("count-only analysis should succeed");
        let annotations = analyze(
            FIXTURE,
            "ssc",
            &AnalysisOptions {
                compute_tech_counts: false,
                compute_note_annotations: true,
                ..AnalysisOptions::default()
            },
        )
        .expect("annotation-only analysis should succeed");
        let combined = analyze(
            FIXTURE,
            "ssc",
            &AnalysisOptions {
                compute_note_annotations: true,
                ..AnalysisOptions::default()
            },
        )
        .expect("combined analysis should succeed");

        assert_eq!(combined.charts.len(), counts.charts.len());
        assert_eq!(combined.charts.len(), annotations.charts.len());
        for ((combined_chart, counts_chart), annotations_chart) in combined
            .charts
            .iter()
            .zip(&counts.charts)
            .zip(&annotations.charts)
        {
            assert_eq!(combined_chart.tech_counts, counts_chart.tech_counts);
            assert_eq!(
                combined_chart.note_annotations,
                annotations_chart.note_annotations
            );
        }
    }

    #[test]
    fn batch_hashes_match_analysis_outputs() {
        let hashes = compute_all_hashes(FIXTURE, "ssc").expect("hashing should succeed");
        let summary =
            analyze(FIXTURE, "ssc", &AnalysisOptions::default()).expect("analysis should succeed");

        assert_eq!(hashes.len(), summary.charts.len());
        for (hash, chart) in hashes.iter().zip(&summary.charts) {
            assert_eq!(hash.step_type, chart.step_type_str);
            assert_eq!(hash.difficulty, chart.difficulty_str);
            assert_eq!(hash.hash, chart.short_hash);
        }
    }

    #[test]
    fn repeated_sm_attacks_reach_every_chart() {
        let simfile = b"#TITLE:Repeated Attacks;\n\
            #MUSIC:test.ogg;\n\
            #OFFSET:0;\n\
            #BPMS:0=120;\n\
            #ATTACKS:TIME=0:END=9999:MODS=overhead;\n\
            #ATTACKS:TIME=0.241:END=0.438:MODS=*1.875 15% invert;\n\
            #ATTACKS:TIME=0.338:END=0.515:MODS=*1.946 no invert;\n\
            #NOTES:\n\
                dance-single:\n\
                :\n\
                Easy:\n\
                1:\n\
                0,0,0,0,0:\n\
            0000\n\
            1000\n\
            0000\n\
            0000\n\
            ;";
        let summary = analyze(simfile, "sm", &AnalysisOptions::default())
            .expect("SM analysis should succeed");
        let expected = "TIME=0:END=9999:MODS=overhead:\
            TIME=0.241:END=0.438:MODS=*1.875 15% invert:\
            TIME=0.338:END=0.515:MODS=*1.946 no invert";

        assert_eq!(summary.normalized_attacks, expected);
        assert_eq!(summary.charts.len(), 1);
        assert_eq!(summary.charts[0].chart_attacks.as_deref(), Some(expected));
    }
}
