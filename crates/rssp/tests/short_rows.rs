use rssp::{
    AnalysisOptions, AnalysisScratch, PreparedAnalysis, TimingOffsets, analyze,
    analyze_prepared_in_with_notes, analyze_sections_with_notes, compute_all_hashes,
    compute_chart_durations, compute_chart_peak_nps, parse::extract_sections,
};

const FIXTURE: &[u8] = include_bytes!("harness/short-rows.sm");
// ITGmania harness `charts` output for both charts in the fixture.
const NATIVE_HASH: &str = "1eccbcd876833cbe";
const NATIVE_NOTES: [(u32, usize); 5] = [(0, 0), (48, 1), (192, 0), (288, 2), (336, 3)];

#[test]
fn short_rows_match_native_notes_and_hashes() {
    let options = AnalysisOptions::default();
    let report = analyze(FIXTURE, "sm", &options).expect("analyze the fixture");
    let hashes = compute_all_hashes(FIXTURE, "sm").expect("hash the fixture");
    let durations = compute_chart_durations(FIXTURE, "sm", TimingOffsets::default())
        .expect("calculate fixture durations");
    let peaks = compute_chart_peak_nps(FIXTURE, "sm").expect("calculate fixture peak NPS");
    assert_eq!(report.charts.len(), 2);
    assert_eq!(hashes.len(), 2);
    assert_eq!(durations.len(), 2);
    assert_eq!(peaks.len(), 2);
    for chart in &report.charts {
        assert_eq!(chart.short_hash, NATIVE_HASH);
        assert_eq!(chart.stats.total_steps, 5);
        assert_eq!(chart.measure_densities, [2, 3]);
    }
    for peak in peaks {
        assert_eq!(peak.peak_nps.to_bits(), 1.5_f64.to_bits());
    }
    for (hash, duration) in hashes.iter().zip(&durations) {
        assert_eq!(hash.hash, NATIVE_HASH);
        assert_eq!(duration.duration_seconds.to_bits(), 3.5_f64.to_bits());
    }

    let prepared = PreparedAnalysis::new(options);
    let mut scratch = AnalysisScratch::default();
    let mut notes = Vec::new();
    let from_bytes = analyze_prepared_in_with_notes(
        FIXTURE,
        "sm",
        &prepared,
        &mut scratch,
        &mut notes,
        |note| note,
    )
    .expect("analyze the fixture and collect notes");
    let sections = extract_sections(FIXTURE, "sm").expect("split the fixture into sections");
    let mut section_notes = Vec::new();
    let from_sections = analyze_sections_with_notes(
        &sections,
        "sm",
        &prepared,
        &mut scratch,
        &mut section_notes,
        |note| note,
    )
    .expect("analyze the extracted sections and collect notes");

    for (result, notes) in [(&from_bytes, &notes), (&from_sections, &section_notes)] {
        assert_eq!(result.charts.len(), 2);
        assert_eq!(notes.len(), 2);
        for (chart, notes) in result.charts.iter().zip(notes) {
            assert_eq!(chart.short_hash, NATIVE_HASH);
            let expected = NATIVE_NOTES.map(|(row, col)| ((row as f32 / 48.0).to_bits(), col));
            let actual: Vec<_> = notes
                .iter()
                .map(|note| (chart.row_to_beat[note.row_index].to_bits(), note.column))
                .collect();
            assert_eq!(actual, expected);
        }
    }
}
