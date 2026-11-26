use rssp::{
    AnalysisOptions, AnalysisScratch, PreparedAnalysis, analyze_prepared_in_with_notes,
    compute_all_hashes,
};

#[test]
fn couple_preserves_style_and_last_lane() {
    let mut scratch = AnalysisScratch::default();
    let prepared = PreparedAnalysis::new(AnalysisOptions::default());
    let mut notes = Vec::new();
    // ITGmania's native Couple grids and hashes for these two-tap charts.
    for (kind, width, native_hash) in [
        ("dance-couple", 8, "1686517ed0f5364a"),
        ("pump-couple", 10, "eee13c8352e8ebc3"),
    ] {
        let empty = "0".repeat(width - 1);
        for (extension, header) in [
            ("sm", format!("#NOTES:{kind}:Partner:Hard:7:0,0,0,0,0:")),
            (
                "ssc",
                format!("#NOTEDATA:;#STEPSTYPE:{kind};#DIFFICULTY:Hard;#METER:7;#NOTES:"),
            ),
        ] {
            let chart = format!("#VERSION:0.83;#BPMS:0=120;{header}\n1{empty}\n{empty}1\n;");
            let summary = analyze_prepared_in_with_notes(
                chart.as_bytes(),
                extension,
                &prepared,
                &mut scratch,
                &mut notes,
                |note| note,
            )
            .expect("analyze the Couple chart");
            let hashes =
                compute_all_hashes(chart.as_bytes(), extension).expect("hash the Couple chart");
            assert_eq!(summary.charts.len(), 1);
            let chart = &summary.charts[0];
            assert_eq!(chart.step_type_str, kind);
            assert_eq!(hashes[0].step_type, kind);
            assert_eq!(hashes[0].hash, native_hash);
            assert_eq!(chart.short_hash, native_hash);
            assert_eq!(chart.stats.total_steps, 2);
            assert_eq!(
                notes[0].iter().map(|note| note.column).collect::<Vec<_>>(),
                [0, width - 1]
            );
            assert_eq!(
                chart.row_to_beat[notes[0][1].row_index].to_bits(),
                2.0_f32.to_bits()
            );
        }
    }
}
