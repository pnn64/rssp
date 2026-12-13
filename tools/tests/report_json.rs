use rssp::{AnalysisOptions, analyze, report};

#[path = "../../crates/rssp/benches/support/course_reports.rs"]
mod course_reports;

#[test]
fn course_json() {
    let mut course = course_reports::summary(16);
    course.course = "A\"\\\n歌".into();
    let name = "é \" \\ \n \u{1}";
    course.chart.custom_patterns = vec![rssp::patterns::CustomPatternSummary {
        pattern: name.to_owned(),
        count: 7,
    }];
    let mut output = Vec::new();
    report::write_course_reports(&course, report::OutputMode::JSON, &mut output)
        .expect("Vec write");
    let json: serde_json::Value = serde_json::from_slice(&output).expect("valid JSON");
    assert_eq!(json["course"], course.course);
    assert_eq!(json["course_difficulty"], course.course_difficulty);
    assert_eq!(json["step_type"], course.step_type);
    let chart = &json["chart"];
    assert_eq!(chart["pattern_counts"]["custom_patterns"][name], 7);
    assert!(chart["tech_counts"].is_object());
    assert_eq!(
        chart["timing"]["bpms"].as_array().expect("BPM array").len(),
        2
    );
}
