use rssp::{
    AnalysisOptions, AnalysisScratch, ChartNoteType, PreparedAnalysis, TimingOffsets,
    analyze_prepared_in_with_notes, compute_all_hashes, compute_chart_durations,
};

const FIXTURE: &[u8] = include_bytes!("harness/routine-participants.ssc");

#[test]
fn routine_matches_native_positions_participants_and_hold_tail() {
    // ITGmania harness, charts routine-participants.ssc.
    let mut scratch = AnalysisScratch::default();
    let mut notes = Vec::new();
    let hashes = compute_all_hashes(FIXTURE, "ssc").unwrap();
    let durations = compute_chart_durations(FIXTURE, "ssc", TimingOffsets::default()).unwrap();
    assert_eq!(durations.len(), 2);
    assert_eq!(durations[0].duration_seconds.to_bits(), 1.5_f64.to_bits());
    assert_eq!(durations[1].duration_seconds.to_bits(), 1.0_f64.to_bits());
    for options in [
        AnalysisOptions::default(),
        AnalysisOptions {
            compute_pattern_counts: false,
            compute_tech_counts: false,
            compute_note_annotations: false,
            ..AnalysisOptions::default()
        },
    ] {
        let summary = analyze_prepared_in_with_notes(
            FIXTURE,
            "ssc",
            &PreparedAnalysis::new(options),
            &mut scratch,
            &mut notes,
            |note| note,
        )
        .unwrap();
        assert_eq!(summary.charts.len(), 2);
        assert_eq!(hashes.len(), 2);
        assert_eq!(summary.charts[0].step_type_str, "dance-routine");
        assert_eq!(summary.charts[1].step_type_str, "pump-routine");
        for (chart, hash) in summary.charts.iter().zip(&hashes) {
            assert_eq!(chart.short_hash, hash.hash);
        }
        let events = |chart: usize| {
            let beats = &summary.charts[chart].row_to_beat;
            notes[chart]
                .iter()
                .map(|note| {
                    (
                        beats[note.row_index].to_bits(),
                        note.column,
                        note.player,
                        note.note_type,
                        note.tail_row_index.map(|tail| beats[tail].to_bits()),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            events(0),
            [
                (
                    0.0_f32.to_bits(),
                    0,
                    0,
                    ChartNoteType::Hold,
                    Some(2.0_f32.to_bits())
                ),
                (0.0_f32.to_bits(), 1, 1, ChartNoteType::Mine, None),
                (1.0_f32.to_bits(), 7, 1, ChartNoteType::Tap, None),
                (3.0_f32.to_bits(), 6, 1, ChartNoteType::Tap, None),
            ]
        );
        assert_eq!(
            events(1),
            [
                (0.0_f32.to_bits(), 0, 0, ChartNoteType::Tap, None),
                (2.0_f32.to_bits(), 9, 1, ChartNoteType::Tap, None),
            ]
        );
    }
}

#[test]
fn routine_keysound_indices_stay_with_participants() {
    let data = b"#TITLE:Routine;#BPMS:0=120;#NOTES:dance-routine::Hard:7::\n1[24]0000000\n&\n00000001[23];";
    let prepared = PreparedAnalysis::new(AnalysisOptions::default());
    let mut notes = Vec::new();
    analyze_prepared_in_with_notes(
        data,
        "sm",
        &prepared,
        &mut AnalysisScratch::default(),
        &mut notes,
        |note| note,
    )
    .unwrap();
    assert_eq!(
        notes[0]
            .iter()
            .map(|note| (note.column, note.player, note.keysound_index))
            .collect::<Vec<_>>(),
        [(0, 0, Some(24)), (7, 1, Some(23))]
    );
}
