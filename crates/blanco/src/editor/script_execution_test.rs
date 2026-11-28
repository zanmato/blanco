use gpui::{TestAppContext, VisualTestContext};

use crate::test_harness::{
    TestHarness, is_loading, script_log_text, script_result_cell, script_result_row_count,
    set_script_text, wait_for_script,
};

#[gpui::test]
async fn test_script_runs_queries_and_displays_results(cx: &mut TestAppContext) {
    let harness = TestHarness::new(cx);
    let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
    harness.add_script_tab(Some(""), &mut cx);

    set_script_text(
        &harness,
        r#"
        db.execute("CREATE TABLE script_items (id INTEGER PRIMARY KEY, name TEXT)");
        for (let i = 1; i <= 5; i++) {
            db.execute("INSERT INTO script_items (id, name) VALUES (?, ?)", [i, "row-" + i]);
        }
        const counted = db.query("SELECT COUNT(*) AS total FROM script_items");
        console.log("inserted " + counted.rows[0].total + " rows");
        db.display(counted);
        "#,
        &mut cx,
    );

    crate::test_harness::run_query(&harness, &mut cx);
    wait_for_script(&harness, &mut cx).await;

    assert_eq!(
        script_result_row_count(&harness, &cx),
        Some(1),
        "db.display should have populated the grid"
    );
    assert_eq!(
        script_result_cell(&harness, 0, 0, &cx),
        Some(Some("5".to_string()))
    );

    let log = script_log_text(&harness, &cx);
    assert!(
        log.contains("inserted 5 rows"),
        "console output should reach the log, got: {log}"
    );
    assert!(
        log.contains("script finished"),
        "log should record completion, got: {log}"
    );
}

#[gpui::test]
async fn test_script_can_be_stopped(cx: &mut TestAppContext) {
    let harness = TestHarness::new(cx);
    let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
    harness.add_script_tab(Some(""), &mut cx);

    set_script_text(&harness, "while (true) {}", &mut cx);
    crate::test_harness::run_query(&harness, &mut cx);
    cx.run_until_parked();

    assert!(
        is_loading(&harness, &cx),
        "a runaway script should leave the panel in the loading state"
    );

    harness.editor_panel.update(&mut cx, |panel, cx| {
        panel.cancel_running_script(cx);
    });
    wait_for_script(&harness, &mut cx).await;

    assert!(!is_loading(&harness, &cx), "Stop should clear loading");
    let log = script_log_text(&harness, &cx);
    assert!(
        log.contains("cancelled by user"),
        "cancellation should be logged, got: {log}"
    );
}

#[gpui::test]
async fn test_script_error_is_reported_without_stalling(cx: &mut TestAppContext) {
    let harness = TestHarness::new(cx);
    let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
    harness.add_script_tab(Some(""), &mut cx);

    set_script_text(&harness, "throw new Error('script blew up');", &mut cx);
    crate::test_harness::run_query(&harness, &mut cx);
    wait_for_script(&harness, &mut cx).await;

    assert!(!is_loading(&harness, &cx));
    let log = script_log_text(&harness, &cx);
    assert!(
        log.contains("script blew up"),
        "the failure should be logged, got: {log}"
    );
}

#[gpui::test]
async fn test_script_lint_warnings_stay_beside_a_failed_run(cx: &mut TestAppContext) {
    let harness = TestHarness::new(cx);
    let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
    harness.add_script_tab(Some(""), &mut cx);
    set_script_text(&harness, "db.qurey('SELECT 1');\nconsle.log(1);", &mut cx);

    // Severity and message of each diagnostic the script editor shows.
    let diagnostics = |cx: &mut VisualTestContext| {
        harness.editor_panel.read_with(cx, |panel, cx| {
            let tab = panel.active_script_tab().expect("script tab");
            tab.editor
                .read(cx)
                .diagnostics()
                .map(|set| {
                    set.iter()
                        .map(|entry| (entry.severity, entry.message.to_string()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
    };
    let warnings = vec![
        (
            gpui_component::highlighter::DiagnosticSeverity::Warning,
            "`db` has no member `qurey`".to_string(),
        ),
        (
            gpui_component::highlighter::DiagnosticSeverity::Warning,
            "`consle` is not defined".to_string(),
        ),
    ];

    // The panel turns linting on a moment after it opens.
    harness.editor_panel.update(&mut cx, |panel, cx| {
        panel.linting_enabled = true;
        panel.lint_current_script(cx);
    });
    cx.run_until_parked();
    assert_eq!(diagnostics(&mut cx), warnings);

    crate::test_harness::run_query(&harness, &mut cx);
    wait_for_script(&harness, &mut cx).await;
    let mut shown = Vec::new();
    for _ in 0..100 {
        cx.run_until_parked();
        shown = diagnostics(&mut cx);
        if shown.len() > warnings.len() {
            break;
        }
        cx.executor()
            .timer(std::time::Duration::from_millis(20))
            .await;
    }
    let (engine, lint): (Vec<_>, Vec<_>) = shown.into_iter().partition(|(severity, _)| {
        *severity == gpui_component::highlighter::DiagnosticSeverity::Error
    });
    assert_eq!(lint, warnings, "the run keeps the lint warnings");
    assert_eq!(engine.len(), 1, "the run's own error is shown: {engine:?}");
}
