use rssp::{
    AnalysisOptions, AnalysisScratch, PreparedAnalysis, TimingOffsets,
    analyze_prepared_in_with_notes, compute_all_hashes, compute_chart_durations, parse::note_cells,
};

const FIXTURE: &[u8] = include_bytes!("harness/keysound-indices.ssc");
// The native harness reports this hash for the plain chart, and a distinct
// hash for the indexed chart. RSSP's note-grid hash preserves the plain form.
const PLAIN_HASH: &str = "1fac0abcf85cde1b";

#[test]
fn keysound_indices_follow_notes_through_minimization() {
    let hashes = compute_all_hashes(FIXTURE, "ssc").expect("hash the fixture");
    let durations = compute_chart_durations(FIXTURE, "ssc", TimingOffsets::default())
        .expect("calculate fixture durations");
    assert_eq!(hashes.len(), 2);
    assert!(hashes.iter().all(|chart| chart.hash == PLAIN_HASH));
    assert_eq!(durations.len(), 2);
    assert_eq!(durations[0].duration_seconds.to_bits(), 2.0_f64.to_bits());
    assert_eq!(durations[1].duration_seconds.to_bits(), 2.0_f64.to_bits());

    let mut scratch = AnalysisScratch::default();
    let mut notes = Vec::new();
    for options in [
        AnalysisOptions::default(),
        AnalysisOptions {
            compute_pattern_counts: false,
            compute_tech_counts: false,
            compute_note_annotations: false,
            ..AnalysisOptions::default()
        },
    ] {
        let parsed = analyze_prepared_in_with_notes(
            FIXTURE,
            "ssc",
            &PreparedAnalysis::new(options),
            &mut scratch,
            &mut notes,
            |note| note,
        )
        .expect("analyze the fixture");
        assert_eq!(parsed.charts.len(), 2);
        assert_eq!(notes.len(), 2);
        for (chart, (hash, events)) in parsed.charts.iter().zip(hashes.iter().zip(&notes)) {
            assert_eq!(chart.short_hash, hash.hash);
            assert_eq!(chart.stats.total_steps, 4);
            assert_eq!(chart.stats.holds, 1);
            assert_eq!(events.len(), 4);
            let positions: Vec<_> = events
                .iter()
                .map(|note| (chart.row_to_beat[note.row_index].to_bits(), note.column))
                .collect();
            assert_eq!(
                positions,
                [(0.0_f32, 0), (1.0, 1), (3.0, 3), (4.0, 3)]
                    .map(|(beat, column)| (beat.to_bits(), column))
            );
            let hold_tail = events[1].tail_row_index.expect("hold tail");
            assert_eq!(chart.row_to_beat[hold_tail].to_bits(), 2.0_f32.to_bits());
        }
        assert_eq!(
            notes[0]
                .iter()
                .map(|note| note.keysound_index)
                .collect::<Vec<_>>(),
            [Some(0), Some(1), Some(2), Some(3)]
        );
        assert!(notes[1].iter().all(|note| note.keysound_index.is_none()));
    }
}

#[test]
fn keysound_row_uses_native_integer_prefix_and_ignores_invalid_indices() {
    let row = b"1[ +36extra]02[-1]0[invalid]1[24";
    assert_eq!(
        note_cells(row).collect::<Vec<_>>(),
        [
            (b'1', Some(36)),
            (b'0', None),
            (b'2', None),
            (b'0', None),
            (b'1', Some(24)),
        ]
    );
}
