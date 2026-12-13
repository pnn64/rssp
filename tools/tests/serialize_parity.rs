// Serialization parity requires exact float checks and schema-shaped fixtures;
// the corpus comparison stays linear so failures retain full context.
#![allow(
    clippy::float_cmp,
    clippy::inline_always,
    clippy::ref_option,
    clippy::struct_excessive_bools,
    clippy::too_many_lines,
    clippy::trivially_copy_pass_by_ref
)]

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use libtest_mimic::Arguments;
use pretty_assertions::Comparison;
use walkdir::WalkDir;

use rssp::parse::extension_is_ssc;
use rssp::serialize::{
    DEFAULT_ARTIST, DEFAULT_COMBOS, DEFAULT_DIFFICULTY, DEFAULT_LABELS, DEFAULT_METER,
    DEFAULT_STEPSTYPE, DEFAULT_TICKCOUNTS, DEFAULT_TIME_SIGNATURES, DEFAULT_TITLE,
    serialize_simfile,
};
use rssp::stats::RADAR_CATEGORY_COUNT;
use rssp::timing::{SpeedUnit, TimingSegments};
use rssp::{AnalysisOptions, ChartSummary, SimfileSummary, analyze};

#[path = "support/parity.rs"]
mod parity_harness;

// These are identical to the serialized defaults,
// but truncated from 6-decimal to 3-decimal.
pub const NORM_DEFAULT_BPMS: &[u8] = b"0.000=60.000";
pub const NORM_DEFAULT_SPEEDS: &[u8] = b"0.000=1.000=0.000=0";
pub const NORM_DEFAULT_SCROLLS: &[u8] = b"0.000=1.000";
// These fields are not actually normalized in any discernible way,
// so the default value that's serialized is then parsed exactly.
pub const NORM_DEFAULT_TIME_SIGNATURES: &[u8] = DEFAULT_TIME_SIGNATURES;
pub const NORM_DEFAULT_LABELS: &[u8] = DEFAULT_LABELS;
pub const NORM_DEFAULT_TICKCOUNTS: &[u8] = DEFAULT_TICKCOUNTS;
pub const NORM_DEFAULT_COMBOS: &[u8] = DEFAULT_COMBOS;
pub const TIMING_DEFAULT_BPMS: &[(f32, f32)] = &[(0.0f32, 60.0f32)];
pub const TIMING_DEFAULT_SPEEDS: &[(f32, f32, f32, SpeedUnit)] =
    &[(0.0f32, 1.0f32, 0.0f32, SpeedUnit::Beats)];
pub const TIMING_DEFAULT_SCROLLS: &[(f32, f32)] = &[(0.0f32, 1.0f32)];

type TimingPair = (f32, f32);
type TimingSpeed = (f32, f32, f32, SpeedUnit);

#[derive(Debug, Clone)]
struct TestCase {
    name: String,
    path: PathBuf,
    extension: String,
}

#[derive(Debug, Clone)]
struct Failure {
    name: String,
    path: String,
    message: String,
}

const TIMING_EPS: f32 = 1e-3;
// Allow beats to be off by half of a 192nd note (48 beat subdivisions).
const NORMALIZED_BEAT_EPS: f32 = 1.0 / 96.0;

fn timing_approx_eq(a: &f32, b: &f32) -> bool {
    (a - b).abs() <= TIMING_EPS
}

fn normalized_beat_approx_eq(a: &f32, b: &f32) -> bool {
    (a - b).abs() <= NORMALIZED_BEAT_EPS
}

fn radar_values_eq(
    expected_opt: &Option<[f32; RADAR_CATEGORY_COUNT]>,
    actual_opt: &Option<[f32; RADAR_CATEGORY_COUNT]>,
) -> bool {
    match (expected_opt, actual_opt) {
        (None, None) => true,
        (Some(expected), Some(actual)) => {
            for i in 0..RADAR_CATEGORY_COUNT {
                if expected[i] - actual[i] > 1e-6 {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

// Compare expected.field to actual.field using the eq_fn,
// as well as the is_default_fn if provided.
// If neither is true, append a comparison to the error string.
macro_rules! compare_fields {
    ($errors: expr, $expected: expr, $actual: expr, $eq_fn: ident, $field: ident) => {
        compare_fields!($errors, $expected, $actual, $eq_fn, $field, (|_, _| false))
    };
    ($errors: expr, $expected: expr, $actual: expr, $eq_fn: ident, $field: ident, $is_default_fn: expr) => {
        (if !$eq_fn(&$expected.$field, &$actual.$field)
            && !$is_default_fn(&$expected.$field, &$actual.$field)
        {
            $errors += &format!(
                "{}: baseline: {:?} -> reencoded: {:?} ....MISMATCH\n",
                stringify!($field),
                $expected.$field,
                $actual.$field,
            );
        })
    };
}

// Same as compare_fields!, but use a colored multiline comparison for mismatches.
macro_rules! compare_fields_ml {
    ($errors: expr, $expected: expr, $actual: expr, $eq_fn: ident, $field: ident) => {
        compare_fields_ml!($errors, $expected, $actual, $eq_fn, $field, (|_, _| false))
    };
    ($errors: expr, $expected: expr, $actual: expr, $eq_fn: ident, $field: ident, $is_default_fn: expr) => {
        (if !$eq_fn(&$expected.$field, &$actual.$field)
            && !$is_default_fn(&$expected.$field, &$actual.$field)
        {
            $errors += &format!(
                "{}: baseline -> reencoded ....MISMATCH\n{}\n",
                stringify!($field),
                Comparison::new(&$expected.$field, &$actual.$field),
            );
        })
    };
}

fn eq<T: Eq>(expected: &T, actual: &T) -> bool {
    expected == actual
}

fn timing_pairs_eq(expected: &[TimingPair], actual: &[TimingPair]) -> bool {
    expected
        .iter()
        .zip(actual.iter())
        .all(|(a, b)| timing_approx_eq(&a.0, &b.0) && timing_approx_eq(&a.1, &b.1))
}

fn timing_speeds_eq(expected: &[TimingSpeed], actual: &[TimingSpeed]) -> bool {
    expected.iter().zip(actual.iter()).all(|(a, b)| {
        timing_approx_eq(&a.0, &b.0)
            && timing_approx_eq(&a.1, &b.1)
            && timing_approx_eq(&a.2, &b.2)
            && a.3 == b.3
    })
}

fn version_eq(expected: &f32, actual: &f32) -> bool {
    let expected_str = if expected.is_finite() {
        format!("{expected:.2}")
    } else {
        String::new()
    };
    let actual_str = if actual.is_finite() {
        format!("{actual:.2}")
    } else {
        String::new()
    };
    expected_str == actual_str
}

// Compare rows as strings; if that fails, try breaking them out into beats & values
// and comparing those with some leniency.
// Beats get more leniency because the engine coerces them to 192nd ticks.
fn normalized_beat_value_eq(expected: &str, actual: &str) -> bool {
    let mut a_rows = expected.split(',');
    let mut b_rows = actual.split(',');
    for (row_a, row_b) in a_rows.by_ref().zip(b_rows.by_ref()) {
        // Start with a simple check
        if row_a != row_b {
            // Try parsing the floats instead
            if let (Some((beat_a, value_a)), Some((beat_b, value_b))) =
                (row_a.split_once('='), row_b.split_once('='))
            {
                if let (Ok(ba), Ok(bb), Ok(va), Ok(vb)) = (
                    beat_a.parse::<f32>(),
                    beat_b.parse::<f32>(),
                    value_a.parse::<f32>(),
                    value_b.parse::<f32>(),
                ) {
                    if !normalized_beat_approx_eq(&ba, &bb) || !timing_approx_eq(&va, &vb) {
                        return false;
                    }
                } else {
                    return false;
                }
            } else {
                return false;
            }
        }
    }
    if a_rows.next().is_some() || b_rows.next().is_some() {
        return false;
    }
    true
}

// Like `normalized_beat_value_eq`, but compare the values as opaque strings.
fn normalized_beat_str_eq(expected: &str, actual: &str) -> bool {
    let mut a_rows = expected.split(',');
    let mut b_rows = actual.split(',');
    for (row_a, row_b) in a_rows.by_ref().zip(b_rows.by_ref()) {
        // Start with a simple check
        if row_a != row_b {
            // Try parsing the floats instead
            if let (Some((beat_a, value_a)), Some((beat_b, value_b))) =
                (row_a.split_once('='), row_b.split_once('='))
            {
                if let (Ok(ba), Ok(bb)) = (beat_a.parse::<f32>(), beat_b.parse::<f32>()) {
                    if !normalized_beat_approx_eq(&ba, &bb) && value_a != value_b {
                        return false;
                    }
                } else {
                    return false;
                }
            } else {
                return false;
            }
        }
    }
    if a_rows.next().is_some() || b_rows.next().is_some() {
        return false;
    }
    true
}

// Like `normalized_beat_value_eq`, but compare both the beats and values with beat-level precision.
// Used for warps and fakes.
fn normalized_beat_beat_eq(expected: &str, actual: &str) -> bool {
    let mut a_rows = expected.split(',');
    let mut b_rows = actual.split(',');
    for (row_a, row_b) in a_rows.by_ref().zip(b_rows.by_ref()) {
        // Start with a simple check
        if row_a != row_b {
            // Try parsing the floats instead
            if let (Some((beat_a, value_a)), Some((beat_b, value_b))) =
                (row_a.split_once('='), row_b.split_once('='))
            {
                if let (Ok(ba), Ok(bb), Ok(va), Ok(vb)) = (
                    beat_a.parse::<f32>(),
                    beat_b.parse::<f32>(),
                    value_a.parse::<f32>(),
                    value_b.parse::<f32>(),
                ) {
                    if !normalized_beat_approx_eq(&ba, &bb) || !normalized_beat_approx_eq(&va, &vb)
                    {
                        return false;
                    }
                } else {
                    return false;
                }
            } else {
                return false;
            }
        }
    }
    if a_rows.next().is_some() || b_rows.next().is_some() {
        return false;
    }
    true
}

fn normalized_opt_eq(expected: &Option<String>, actual: &Option<String>) -> bool {
    match (expected, actual) {
        (Some(a), Some(b)) => normalized_beat_value_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

fn is_default_str(default: &[u8]) -> impl Fn(&str, &str) -> bool {
    move |e, a| e.is_empty() && a.as_bytes() == default
}

fn is_default_version(default: f32) -> impl Fn(&f32, &f32) -> bool {
    move |e, a| !e.is_finite() && *a == default
}

fn is_default_bytes_opt(default: &[u8]) -> impl Fn(&Option<String>, &Option<String>) -> bool {
    move |e, a| {
        e.as_ref().is_none_or(std::string::String::is_empty)
            && a.as_ref().is_some_and(|a| a.as_bytes() == default)
    }
}

fn is_default_pairs(default: &[TimingPair]) -> impl Fn(&[TimingPair], &[TimingPair]) -> bool {
    move |e, a| e.is_empty() && a == default
}

fn is_default_speeds(default: &[TimingSpeed]) -> impl Fn(&[TimingSpeed], &[TimingSpeed]) -> bool {
    move |e, a| e.is_empty() && a == default
}

// SM and DS both skip BPMs that have a value of zero
// or duplicate the previous BPM's beat or value.
// This can only be verified using the normalized_bpms
// since those BPMs are removed from the timing data.
fn has_noop_bpms(normalized_bpms: &str) -> bool {
    let mut previous_beat: &str = "";
    let mut previous_value: &str = "";
    for pair in normalized_bpms.split(',') {
        if let Some((beat, value)) = pair.split_once('=') {
            if value == "0.000" || beat == previous_beat || value == previous_value {
                return true;
            }
            previous_beat = beat;
            previous_value = value;
        }
    }
    false
}

// Similar to `has_noop_bpms`, except a scroll value of 0 is valid.
fn has_noop_scrolls(normalized_scrolls: &str) -> bool {
    let mut previous_beat: &str = "";
    let mut previous_value: &str = "";
    for pair in normalized_scrolls.split(',') {
        if let Some((beat, value)) = pair.split_once('=') {
            if beat == previous_beat || value == previous_value {
                return true;
            }
            previous_beat = beat;
            previous_value = value;
        }
    }
    false
}

// Negative BPMs are converted to warps internally,
// but when writing to SM, they'll be converted to negative stops.
// Like no-op BPMs, they can only be detected in the normalized_bpms.
fn has_negative_bpms(normalized_bpms: &str) -> bool {
    for pair in normalized_bpms.split(',') {
        if let Some((_, value)) = pair.split_once('=')
            && value.starts_with('-')
        {
            return true;
        }
    }
    false
}

// Large (>8,192) BPMs can't encode every 3-decimal value using 32-bit floats,
// so they might break hash after serialization.
// This can be resolved in the future by storing 64-bit floats in the timing data
// and converting to 32-bit on the game side for engine parity.
fn has_large_bpms(normalized_bpms: &str) -> bool {
    for pair in normalized_bpms.split(',') {
        if let Some((_, value)) = pair.split_once('=')
            && let Ok(value_f) = value.parse::<f64>()
            && value_f > 8192.0
        {
            return true;
        }
    }
    false
}

fn has_misrounded_bpm_beats(normalized_bpms: &str) -> bool {
    for pair in normalized_bpms.split(',') {
        if let Some((beat, _)) = pair.split_once('=')
            && let Some((_, decimal)) = beat.split_once('.')
            && let Ok(decimal) = decimal.parse::<f64>()
        {
            let tick = (decimal * 48.0 / 1000.0).round();
            let normalized_decimal = (tick * 1000.0 / 48.0).round();
            if normalized_decimal != decimal {
                return true;
            }
        }
    }
    false
}

// Delays are lossily converted to stops for .sm output.
// This is only relevant in conjunction with `is_sm`.
#[inline(always)]
fn has_delays(timing_segments: &TimingSegments) -> bool {
    !timing_segments.delays.is_empty()
}

// Warps are converted to stops for .sm output,
// lossily if any coincide with a stop/delay.
// This is only relevant in conjunction with `is_sm`.
#[inline(always)]
fn has_warps(timing_segments: &TimingSegments) -> bool {
    !timing_segments.warps.is_empty()
}

// Used to skip parity checks for specific fields in specific circumstances.
// Most of these are related to .sm warp hacks or floating-point edge cases.
struct Exemptions {
    is_sm: bool,
    has_noop_bpms: bool,
    has_large_bpms: bool,
    has_negative_bpms: bool,
    has_misrounded_bpm_beats: bool,
    has_delays: bool,
    has_warps: bool,
    has_noop_scrolls: bool,
}

impl Exemptions {
    fn for_simfile(expected: &SimfileSummary, is_ssc: bool) -> Exemptions {
        Exemptions {
            is_sm: !is_ssc,
            has_noop_bpms: has_noop_bpms(&expected.normalized_bpms),
            has_negative_bpms: has_negative_bpms(&expected.normalized_bpms),
            has_large_bpms: has_large_bpms(&expected.normalized_bpms),
            has_misrounded_bpm_beats: has_misrounded_bpm_beats(&expected.normalized_bpms),
            has_delays: has_delays(&expected.global_timing_segments),
            has_warps: has_warps(&expected.global_timing_segments),
            has_noop_scrolls: has_noop_scrolls(&expected.normalized_scrolls),
        }
    }

    fn with_chart(&self, _expected: &ChartSummary) -> Exemptions {
        Exemptions { ..*self }
    }

    fn skip_ssc_fields(&self) -> bool {
        self.is_sm
    }

    fn skip_normalized_bpms(&self) -> bool {
        self.has_noop_bpms || self.has_large_bpms || self.skip_possible_warp_hack_fields()
    }

    // The comparison function for normalized_bpms accounts for misrounded beats,
    // but the hash cannot account for it, so additionally skip those cases here.
    fn skip_hash(&self) -> bool {
        self.skip_normalized_bpms() || self.has_misrounded_bpm_beats
    }

    fn skip_possible_warp_hack_fields(&self) -> bool {
        self.has_negative_bpms || (self.is_sm && self.has_warps)
    }

    fn skip_delays_if_sm(&self) -> bool {
        self.is_sm && self.has_delays
    }

    fn skip_normalized_scrolls(&self) -> bool {
        self.has_noop_scrolls
    }
}

#[rustfmt::skip]
fn compare_simfile_str_fields(
    expected: &SimfileSummary,
    actual: &SimfileSummary,
    exemptions: &Exemptions,
) -> Result<(), String> {

    let mut errors = String::new();

    compare_fields!(errors, expected, actual, eq, title_str, is_default_str(DEFAULT_TITLE));
    compare_fields!(errors, expected, actual, eq, subtitle_str);
    compare_fields!(errors, expected, actual, eq, artist_str, is_default_str(DEFAULT_ARTIST));
    compare_fields!(errors, expected, actual, eq, titletranslit_str);
    compare_fields!(errors, expected, actual, eq, subtitletranslit_str);
    compare_fields!(errors, expected, actual, eq, artisttranslit_str);
    compare_fields!(errors, expected, actual, eq, display_bpm_str);
    compare_fields!(errors, expected, actual, eq, credit_str);
    compare_fields!(errors, expected, actual, eq, genre_str);
    compare_fields!(errors, expected, actual, eq, lyrics_path);
    compare_fields!(errors, expected, actual, eq, music_path);
    compare_fields!(errors, expected, actual, eq, cdtitle_path);
    compare_fields!(errors, expected, actual, eq, background_path);
    compare_fields!(errors, expected, actual, eq, banner_path);

    if !exemptions.skip_ssc_fields() {
        compare_fields!(errors, expected, actual, version_eq, ssc_version, is_default_version(0.83));
        compare_fields!(errors, expected, actual, eq, origin_str);
        compare_fields!(errors, expected, actual, eq, discimage_path);
        compare_fields!(errors, expected, actual, eq, cdimage_path);
        compare_fields!(errors, expected, actual, eq, previewvid_path);
        compare_fields!(errors, expected, actual, eq, jacket_path);
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(String::from("Simfile string field mismatches:\n") + &errors)
    }
}

#[rustfmt::skip]
fn compare_simfile_normalized_fields(
    expected: &SimfileSummary,
    actual: &SimfileSummary,
    exemptions: &Exemptions,
) -> Result<(), String> {
    let mut errors = String::new();

    if !exemptions.skip_normalized_bpms() {
        compare_fields_ml!(errors, expected, actual, normalized_beat_value_eq, normalized_bpms, is_default_str(NORM_DEFAULT_BPMS));
    }
    if !exemptions.skip_possible_warp_hack_fields() && !exemptions.skip_delays_if_sm() {
        compare_fields_ml!(errors, expected, actual, normalized_beat_value_eq, normalized_stops);
    }
    if !exemptions.skip_possible_warp_hack_fields() && !exemptions.skip_delays_if_sm() && !exemptions.skip_ssc_fields() {
        compare_fields_ml!(errors, expected, actual, normalized_beat_value_eq, normalized_delays);
    }
    if !exemptions.skip_possible_warp_hack_fields() && !exemptions.skip_ssc_fields() {
        compare_fields_ml!(errors, expected, actual, normalized_beat_beat_eq, normalized_warps);
    }
    if !exemptions.skip_normalized_scrolls() && !exemptions.skip_ssc_fields() {
        compare_fields_ml!(errors, expected, actual, normalized_beat_value_eq, normalized_scrolls, is_default_str(NORM_DEFAULT_SCROLLS));
    }
    if !exemptions.skip_ssc_fields() {
        compare_fields_ml!(errors, expected, actual, normalized_beat_str_eq, normalized_speeds, is_default_str(NORM_DEFAULT_SPEEDS));
        compare_fields_ml!(errors, expected, actual, normalized_beat_beat_eq, normalized_fakes);
        compare_fields_ml!(errors, expected, actual, eq, normalized_time_signatures, is_default_str(NORM_DEFAULT_TIME_SIGNATURES));
        compare_fields_ml!(errors, expected, actual, eq, normalized_labels, is_default_str(NORM_DEFAULT_LABELS));
        compare_fields_ml!(errors, expected, actual, eq, normalized_tickcounts, is_default_str(NORM_DEFAULT_TICKCOUNTS));
        compare_fields_ml!(errors, expected, actual, eq, normalized_combos, is_default_str(NORM_DEFAULT_COMBOS));
    }
    compare_fields_ml!(errors, expected, actual, eq, normalized_bgchanges);
    compare_fields_ml!(errors, expected, actual, eq, normalized_fgchanges);
    compare_fields_ml!(errors, expected, actual, eq, normalized_keysounds);
    compare_fields_ml!(errors, expected, actual, eq, normalized_attacks);

    if errors.is_empty() {
        Ok(())
    } else {
        Err(String::from("Simfile normalized field mismatches:\n") + &errors)
    }
}

#[rustfmt::skip]
fn compare_simfile_timing_fields(
    expected: &SimfileSummary,
    actual: &SimfileSummary,
    exemptions: &Exemptions,
) -> Result<(), String> {
    let mut errors = String::new();
    let expected_timing = &expected.global_timing_segments;
    let actual_timing = &actual.global_timing_segments;

    if !exemptions.skip_possible_warp_hack_fields() && !exemptions.skip_delays_if_sm() {
        compare_fields_ml!(errors, expected_timing, actual_timing, timing_pairs_eq, stops);
        compare_fields_ml!(errors, expected_timing, actual_timing, timing_pairs_eq, delays);
    }
    if !exemptions.skip_possible_warp_hack_fields() {
        compare_fields_ml!(errors, expected_timing, actual_timing, timing_pairs_eq, bpms, is_default_pairs(TIMING_DEFAULT_BPMS));
        compare_fields_ml!(errors, expected_timing, actual_timing, timing_pairs_eq, warps);
    }
    compare_fields_ml!(errors, expected_timing, actual_timing, timing_pairs_eq, scrolls, is_default_pairs(TIMING_DEFAULT_SCROLLS));
    compare_fields_ml!(errors, expected_timing, actual_timing, timing_speeds_eq, speeds, is_default_speeds(TIMING_DEFAULT_SPEEDS));
    compare_fields_ml!(errors, expected_timing, actual_timing, timing_pairs_eq, fakes);

    if errors.is_empty() {
        Ok(())
    } else {
        Err(String::from("Simfile timing mismatches:\n") + &errors)
    }
}

#[rustfmt::skip]
fn compare_chart_str_fields(
    expected: &ChartSummary,
    actual: &ChartSummary,
    _exemptions: &Exemptions,
) -> Result<(), String> {
    let mut errors = String::new();

    compare_fields!(errors, expected, actual, eq, step_type_str, is_default_str(DEFAULT_STEPSTYPE));
    compare_fields!(errors, expected, actual, eq, step_artist_str);
    compare_fields!(errors, expected, actual, eq, description_str);
    compare_fields!(errors, expected, actual, eq, chart_name_str);
    compare_fields!(errors, expected, actual, eq, chart_style_str);
    compare_fields!(errors, expected, actual, eq, difficulty_str, is_default_str(DEFAULT_DIFFICULTY));
    compare_fields!(errors, expected, actual, eq, rating_str, is_default_str(DEFAULT_METER));
    compare_fields!(errors, expected, actual, radar_values_eq, cached_radar_values);
    compare_fields!(errors, expected, actual, eq, chart_display_bpm);

    if errors.is_empty() {
        Ok(())
    } else {
        Err(String::from("Chart string field mismatches:\n") + &errors)
    }
}

#[rustfmt::skip]
fn compare_chart_hashes_and_timing(
    expected: &ChartSummary,
    actual: &ChartSummary,
    exemptions: &Exemptions,
) -> Result<(), String> {
    let mut errors = String::new();
    let expected_timing = &expected.timing_segments;
    let actual_timing = &actual.timing_segments;

    if !exemptions.skip_hash() {
        compare_fields!(errors, expected, actual, eq, short_hash);
    }
    compare_fields!(errors, expected, actual, eq, bpm_neutral_hash);
    compare_fields!(errors, expected, actual, eq, chart_has_own_timing);
    compare_fields_ml!(errors, expected, actual, normalized_opt_eq, chart_time_signatures, is_default_bytes_opt(DEFAULT_TIME_SIGNATURES));
    compare_fields_ml!(errors, expected, actual, normalized_opt_eq, chart_labels, is_default_bytes_opt(DEFAULT_LABELS));
    compare_fields_ml!(errors, expected, actual, normalized_opt_eq, chart_tickcounts, is_default_bytes_opt(DEFAULT_TICKCOUNTS));
    compare_fields_ml!(errors, expected, actual, normalized_opt_eq, chart_combos, is_default_bytes_opt(DEFAULT_COMBOS));
    if !exemptions.skip_possible_warp_hack_fields() && !exemptions.skip_delays_if_sm() {
        compare_fields_ml!(errors, expected_timing, actual_timing, timing_pairs_eq, stops);
        compare_fields_ml!(errors, expected_timing, actual_timing, timing_pairs_eq, delays);
    }
    if !exemptions.skip_possible_warp_hack_fields() {
        compare_fields_ml!(errors, expected_timing, actual_timing, timing_pairs_eq, bpms, is_default_pairs(&[(0.0f32, 60.0f32)]));
        compare_fields_ml!(errors, expected_timing, actual_timing, timing_pairs_eq, warps);
    }
    compare_fields_ml!(errors, expected_timing, actual_timing, timing_pairs_eq, scrolls, is_default_pairs(&[(0.0f32, 1.0f32)]));
    compare_fields_ml!(errors, expected_timing, actual_timing, timing_speeds_eq, speeds, is_default_speeds(&[(0.0f32, 1.0f32, 0.0f32, SpeedUnit::Beats)]));
    compare_fields_ml!(errors, expected_timing, actual_timing, timing_pairs_eq, fakes);

    if errors.is_empty() {
        Ok(())
    } else {
        Err(String::from("Chart hash / timing mismatches:\n") + &errors)
    }
}

fn compare_charts(
    expected_simfile: &SimfileSummary,
    actual_simfile: &SimfileSummary,
    exemptions: &Exemptions,
) -> Result<(), String> {
    let mut errors = String::new();

    let count = expected_simfile
        .charts
        .len()
        .max(actual_simfile.charts.len());
    for idx in 0..count {
        let expected_chart_opt = expected_simfile.charts.get(idx);
        let actual_chart_opt = actual_simfile.charts.get(idx);

        match (expected_chart_opt, actual_chart_opt) {
            (None, None) => panic!(), // Unreachable
            (None, Some(actual_chart)) => {
                writeln!(
                    errors,
                    "Unexpected {} {} chart at index {idx}",
                    actual_chart.step_type_str, actual_chart.difficulty_str
                )
                .expect("writing to a String cannot fail");
            }
            (Some(expected_chart), None) => {
                writeln!(
                    errors,
                    "Expected {} {} chart at index {idx}",
                    expected_chart.step_type_str, expected_chart.difficulty_str
                )
                .expect("writing to a String cannot fail");
            }
            (Some(expected_chart), Some(actual_chart)) => {
                let chart_exemptions = exemptions.with_chart(expected_chart);
                if let Err(errs) =
                    compare_chart_str_fields(expected_chart, actual_chart, &chart_exemptions)
                {
                    errors += &errs;
                }
                if let Err(errs) =
                    compare_chart_hashes_and_timing(expected_chart, actual_chart, &chart_exemptions)
                {
                    errors += &errs;
                }
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn run_rssp_analyze(raw_bytes: &[u8], extension: &str) -> Result<SimfileSummary, String> {
    let options = AnalysisOptions {
        strip_tags: false,
        mono_threshold: 6,
        custom_patterns: Vec::new(),
        compute_tech_counts: false,
        compute_note_annotations: false,
        compute_pattern_counts: false,
        translate_markers: false,
    };
    analyze(raw_bytes, extension, &options)
}

fn check_file(path: &Path, extension: &str) -> Result<(), String> {
    let is_ssc = extension_is_ssc(extension).map_err(|e| e.to_string())?;
    let compressed_bytes = fs::read(path).map_err(|e| format!("Failed to read file: {e}"))?;

    let raw_bytes = zstd::decode_all(&compressed_bytes[..])
        .map_err(|e| format!("Failed to decompress simfile: {e}"))?;

    let base_summary = run_rssp_analyze(&raw_bytes, extension)?;
    let exemptions = Exemptions::for_simfile(&base_summary, is_ssc);

    // Serialize to simfile bytes in memory
    let mut buffer = vec![];
    {
        let mut cursor = io::Cursor::new(&mut buffer);
        serialize_simfile(&base_summary, extension, &mut cursor).map_err(|e| e.to_string())?;
    };

    // Re-run rssp analyze on the serialized simfile
    let reencoded_summary = run_rssp_analyze(&buffer, extension)?;

    println!("File: {}", path.display());

    let mut comparison_results = Vec::with_capacity(4); // should match # of tests below

    comparison_results.push(compare_simfile_str_fields(
        &base_summary,
        &reencoded_summary,
        &exemptions,
    ));
    comparison_results.push(compare_simfile_normalized_fields(
        &base_summary,
        &reencoded_summary,
        &exemptions,
    ));
    comparison_results.push(compare_simfile_timing_fields(
        &base_summary,
        &reencoded_summary,
        &exemptions,
    ));

    // A few SSC files in the corpus are missing a #VERSION tag
    // but have per-chart timing data, which is invalid.
    // Don't bother validating these.
    if is_ssc && !base_summary.ssc_version.is_finite() {
        println!("SSC file is missing a version - skipping chart tests");
    } else {
        comparison_results.push(compare_charts(
            &base_summary,
            &reencoded_summary,
            &exemptions,
        ));
    }

    let all_ok = comparison_results.iter().all(std::result::Result::is_ok);
    if all_ok {
        Ok(())
    } else {
        let mut err = "\n\nMISMATCH DETECTED\n".to_string();
        for result in comparison_results {
            if let Err(e) = result {
                err.push_str(&e);
            }
        }
        Err(err)
    }
}

fn main() {
    let interrupt = Arc::new(AtomicBool::new(false));
    let handler_interrupt = interrupt.clone();
    ctrlc::set_handler(move || {
        handler_interrupt.store(true, Ordering::SeqCst);
    })
    .expect("Error setting Ctrl-C handler");

    let args = Arguments::from_args();

    let manifest_dir = parity_harness::rssp_dir();
    let packs_dir = manifest_dir.join("tests/data/packs");

    if !packs_dir.exists() {
        println!("No tests/packs directory found.");
        return;
    }

    let mut tests = Vec::new();

    for entry in WalkDir::new(&packs_dir)
        .into_iter()
        .filter_map(std::result::Result::ok)
    {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }

        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext != "zst" {
            continue;
        }

        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let inner_path = Path::new(stem);
        let inner_extension = inner_path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_lowercase)
            .unwrap_or_default();

        if inner_extension != "sm" && inner_extension != "ssc" {
            continue;
        }

        let test_name = path
            .strip_prefix(&packs_dir)
            .unwrap_or(path)
            .to_string_lossy()
            .to_string();

        tests.push(TestCase {
            name: test_name,
            path: path.to_path_buf(),
            extension: inner_extension,
        });
    }

    tests.sort_by(|a, b| a.name.cmp(&b.name));

    let mut tests: Vec<_> = tests
        .into_iter()
        .filter(|t| match &args.filter {
            None => true,
            Some(filter) => {
                if args.exact {
                    &t.name == filter
                } else {
                    t.name.contains(filter)
                }
            }
        })
        .filter(|t| args.skip.iter().all(|skip| !t.name.contains(skip)))
        .collect();

    if args.ignored {
        tests.clear();
    }

    if args.list {
        for t in &tests {
            println!("{}", t.name);
        }
        return;
    }

    println!("running {} tests", tests.len());

    let task_interrupt = Arc::clone(&interrupt);
    let results = parity_harness::run(tests, args.test_threads, move |test: TestCase| {
        let result = (!task_interrupt.load(Ordering::SeqCst))
            .then(|| check_file(&test.path, &test.extension));
        (test, result)
    });
    let mut num_passed = 0u64;
    let mut num_failed = 0u64;
    let mut failures: Vec<Failure> = Vec::new();

    for (test, res) in results {
        let Some(res) = res else {
            break;
        };

        let TestCase { name, path, .. } = test;

        match res {
            Ok(()) => {
                println!("test {name} ... ok");
                num_passed += 1;
            }
            Err(msg) => {
                println!("test {name} ... FAILED");
                failures.push(Failure {
                    name,
                    path: path.to_string_lossy().to_string(),
                    message: msg.trim().to_string(),
                });
                num_failed += 1;
            }
        }

        let _ = io::stdout().flush();
    }

    println!();
    if !failures.is_empty() {
        println!("failures:");
        for failure in &failures {
            println!("    {}", failure.name);
        }

        for failure in &failures {
            println!();
            println!("---- {} ----", failure.path);
            if !failure.message.is_empty() {
                println!("{}", failure.message);
            }
            println!();
            println!(
                "rerun: cargo test --manifest-path tools/Cargo.toml --test serialize_parity -- --exact {:?}",
                failure.name
            );
        }
        println!();
    }

    if num_failed == 0 {
        println!("test result: ok. {num_passed} passed; 0 failed");
        return;
    }

    println!("test result: FAILED. {num_passed} passed; {num_failed} failed");
    std::process::exit(101);
}
