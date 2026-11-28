use gpui::{Entity, TestAppContext, VisualTestContext};

use crate::app::RowDetailNextRow;
use crate::editor::EditorPanel;
use crate::results_panel::RowDetailPanel;
use crate::results_panel::row_detail::FieldInput;
use crate::test_harness::FullAppHarness;

async fn run(editor_panel: &Entity<EditorPanel>, sql: &str, cx: &mut VisualTestContext) {
    let sql = sql.to_string();
    editor_panel.update_in(cx, |panel, window, cx| {
        let tab = panel.active_query_tab().expect("query tab");
        tab.editor
            .update(cx, |state, cx| state.set_value(&sql, window, cx));
        panel.on_run_query(window, cx);
    });
    for _ in 0..50 {
        cx.run_until_parked();
        if !editor_panel.read_with(cx, |panel, _| panel.is_loading()) {
            return;
        }
        cx.executor()
            .timer(std::time::Duration::from_millis(20))
            .await;
    }
    panic!("query did not finish");
}

fn field(detail: &Entity<RowDetailPanel>, col: usize, cx: &VisualTestContext) -> FieldInput {
    detail.read_with(cx, |detail, _| {
        detail.field_input(col).expect("row detail field")
    })
}

fn field_id(input: &FieldInput) -> gpui::EntityId {
    match input {
        FieldInput::Text(input) => input.entity_id(),
        FieldInput::Json(input) => input.entity_id(),
    }
}

fn text(input: &FieldInput, cx: &mut VisualTestContext) -> String {
    cx.update(|_, cx| input.value(cx))
}

fn focus(input: &FieldInput, cx: &mut VisualTestContext) {
    cx.update(|window, cx| input.focus_handle(cx).focus(window, cx));
    cx.run_until_parked();
}

fn is_focused(input: &FieldInput, cx: &mut VisualTestContext) -> bool {
    cx.update(|window, cx| input.focus_handle(cx).is_focused(window))
}

/// Type `text` over a focused field's text, as typing does.
fn type_text(input: &FieldInput, text: &str, cx: &mut VisualTestContext) {
    match input {
        FieldInput::Text(input) => {
            input.update_in(cx, |input, window, cx| input.replace_all(text, window, cx))
        }
        FieldInput::Json(input) => {
            input.update_in(cx, |input, window, cx| input.replace_all(text, window, cx))
        }
    }
    cx.run_until_parked();
}

#[gpui::test]
async fn row_detail_follows_selection_and_edits_through_pending_changes(cx: &mut TestAppContext) {
    let harness = FullAppHarness::new(cx);
    let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
    // Focus and blur events are only delivered to the active window.
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let editor_panel = harness.editor_panel(&cx);
    let detail = harness
        .app
        .read_with(&cx, |app, _| app.row_detail().clone());

    run(
        &editor_panel,
        "CREATE TABLE items (id INTEGER PRIMARY KEY, v TEXT, note TEXT)",
        &mut cx,
    )
    .await;
    run(
        &editor_panel,
        r#"INSERT INTO items (id, v, note) VALUES (1, 'first', NULL), (2, 'second', '{"z":1.10,"a":[1]}')"#,
        &mut cx,
    )
    .await;
    run(&editor_panel, "SELECT * FROM items ORDER BY id", &mut cx).await;

    let panel = editor_panel.read_with(&cx, |panel, _| {
        panel
            .active_query_tab()
            .expect("query tab")
            .results_panel
            .clone()
    });
    let table_state = panel.read_with(&cx, |panel, _| panel.table_state().clone());
    let pending =
        |cx: &mut VisualTestContext| panel.read_with(cx, |panel, cx| panel.preview_pending_sql(cx));
    let grid_value = |col: usize, cx: &mut VisualTestContext| {
        table_state.read_with(cx, |state, _| state.delegate().stored_cell_value(0, col))
    };

    detail.update_in(&mut cx, |detail, window, cx| detail.toggle(window, cx));
    cx.run_until_parked();
    assert!(detail.read_with(&cx, |detail, _| detail.is_open()));
    assert!(panel.read_with(&cx, |panel, _| panel.row_detail_shown));

    table_state.update(&mut cx, |state, cx| {
        state.set_selection(blanco_ui::table::TableSelection::Cell(0, 1), cx)
    });
    cx.run_until_parked();

    assert_eq!(detail.read_with(&cx, |detail, _| detail.row()), Some(0));
    let value = field(&detail, 1, &cx);
    let note = field(&detail, 2, &cx);
    assert!(matches!(value, FieldInput::Text(_)));
    assert_eq!(text(&value, &mut cx), "first");
    assert_eq!(text(&note, &mut cx), "", "NULL shows as an empty field");

    // Typing reaches the grid at once, before the field loses focus.
    focus(&value, &mut cx);
    type_text(&value, "first!", &mut cx);
    assert_eq!(grid_value(1, &mut cx).as_deref(), Some("first!"));
    let statements = pending(&mut cx);
    assert_eq!(statements.len(), 1, "{statements:?}");
    assert!(is_focused(&value, &mut cx));
    assert_eq!(text(&value, &mut cx), "first!");

    // Typed back to what was loaded, the cell has no change left.
    type_text(&value, "first", &mut cx);
    assert_eq!(pending(&mut cx), Vec::<String>::new());
    assert!(
        !table_state.read_with(&cx, |state, _| state.delegate().edit_state.is_edited(0, 1)),
        "the cell is no longer marked as edited"
    );

    // Click from one field into the next: focus moves and the field is not
    // rebuilt by the refill that follows the edit.
    type_text(&value, "edited", &mut cx);
    focus(&note, &mut cx);
    let statements = pending(&mut cx);
    assert_eq!(statements.len(), 1, "{statements:?}");
    assert!(statements[0].contains("edited"), "{}", statements[0]);
    assert_eq!(field_id(&field(&detail, 2, &cx)), field_id(&note));
    assert!(is_focused(&note, &mut cx));

    // An edit in the grid shows in the panel.
    panel.update(&mut cx, |panel, cx| {
        panel.table_state.update(cx, |state, _| {
            state.delegate_mut().start_editing_cell(0, 1);
        });
        panel.commit_cell_edit(0, 1, "from the grid".to_string(), cx);
    });
    cx.run_until_parked();
    assert_eq!(text(&field(&detail, 1, &cx), &mut cx), "from the grid");
    assert!(is_focused(&note, &mut cx));

    // The next row shortcut moves the grid and the panel, focus staying on
    // the same field.
    cx.dispatch_action(RowDetailNextRow);
    cx.run_until_parked();

    assert_eq!(detail.read_with(&cx, |detail, _| detail.row()), Some(1));
    let selected = table_state.read_with(&cx, |state, _| state.selection().cell());
    assert_eq!(selected, Some((1, 1)));
    let note = field(&detail, 2, &cx);
    // A text value holding a JSON document opens in the code editor, pretty
    // printed with its digits kept.
    assert!(matches!(note, FieldInput::Json(_)));
    assert_eq!(
        text(&note, &mut cx),
        "{\n  \"z\": 1.10,\n  \"a\": [\n    1\n  ]\n}"
    );
    assert!(is_focused(&note, &mut cx));
    // The edit of the first row is still pending, and the reformatted JSON
    // is no edit of its own.
    let pretty = text(&note, &mut cx);
    type_text(&note, &pretty, &mut cx);
    focus(&field(&detail, 1, &cx), &mut cx);
    let statements = pending(&mut cx);
    assert_eq!(statements.len(), 1, "{statements:?}");

    // Closing tells the results panel it is no longer shown.
    detail.update_in(&mut cx, |detail, window, cx| detail.toggle(window, cx));
    cx.run_until_parked();
    assert!(!detail.read_with(&cx, |detail, _| detail.is_open()));
    assert!(!panel.read_with(&cx, |panel, _| panel.row_detail_shown));
}

/// A row holding previews of deferred values shows the full values, fetched
/// when the panel shows the row, rather than previews that an edit would
/// store.
#[gpui::test]
async fn row_detail_loads_deferred_values(cx: &mut TestAppContext) {
    const BODY_LENGTH: usize = 5000;
    let harness = FullAppHarness::new(cx);
    let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.update(|_, cx| {
        crate::app_settings::AppSettings::global_mut(cx)
            .settings
            .results
            .defer_values_over_kb = 1;
    });
    let editor_panel = harness.editor_panel(&cx);
    let detail = harness
        .app
        .read_with(&cx, |app, _| app.row_detail().clone());

    run(
        &editor_panel,
        "CREATE TABLE documents (id INTEGER PRIMARY KEY, body TEXT)",
        &mut cx,
    )
    .await;
    run(
        &editor_panel,
        &format!(
            "INSERT INTO documents VALUES (1, replace(hex(zeroblob({})), '00', 'ab'))",
            BODY_LENGTH / 2
        ),
        &mut cx,
    )
    .await;
    run(&editor_panel, "SELECT * FROM documents", &mut cx).await;
    let table_state = editor_panel.read_with(&cx, |panel, cx| {
        panel
            .active_query_tab()
            .expect("query tab")
            .results_panel
            .read(cx)
            .table_state()
            .clone()
    });
    assert!(
        table_state.read_with(&cx, |state, _| state
            .delegate()
            .deferred_size(0, 1)
            .is_some()),
        "the body is deferred"
    );

    detail.update_in(&mut cx, |detail, window, cx| detail.toggle(window, cx));
    table_state.update(&mut cx, |state, cx| {
        state.set_selection(blanco_ui::table::TableSelection::Cell(0, 0), cx)
    });
    for _ in 0..200 {
        cx.run_until_parked();
        if text(&field(&detail, 1, &cx), &mut cx).len() == BODY_LENGTH {
            break;
        }
        cx.executor()
            .timer(std::time::Duration::from_millis(10))
            .await;
    }
    assert_eq!(
        text(&field(&detail, 1, &cx), &mut cx),
        "ab".repeat(BODY_LENGTH / 2)
    );
    assert!(detail.read_with(&cx, |detail, _| !detail.field_deferred(1)));
}

/// A field offers the grid's SQL toggle, and a date or time field its picker,
/// both applied to the cell at once.
#[gpui::test]
async fn row_detail_sends_sql_and_picks_dates(cx: &mut TestAppContext) {
    use chrono::{NaiveDate, NaiveTime};

    let harness = FullAppHarness::new(cx);
    let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let editor_panel = harness.editor_panel(&cx);
    let detail = harness
        .app
        .read_with(&cx, |app, _| app.row_detail().clone());

    run(
        &editor_panel,
        "CREATE TABLE events (id INTEGER PRIMARY KEY, day DATE, note TEXT)",
        &mut cx,
    )
    .await;
    run(
        &editor_panel,
        "INSERT INTO events VALUES (1, '2024-01-31', 'a')",
        &mut cx,
    )
    .await;
    run(&editor_panel, "SELECT * FROM events", &mut cx).await;
    let panel = editor_panel.read_with(&cx, |panel, _| {
        panel
            .active_query_tab()
            .expect("query tab")
            .results_panel
            .clone()
    });
    let table_state = panel.read_with(&cx, |panel, _| panel.table_state().clone());
    let pending =
        |cx: &mut VisualTestContext| panel.read_with(cx, |panel, cx| panel.preview_pending_sql(cx));

    detail.update_in(&mut cx, |detail, window, cx| detail.toggle(window, cx));
    table_state.update(&mut cx, |state, cx| {
        state.set_selection(blanco_ui::table::TableSelection::Cell(0, 0), cx)
    });
    cx.run_until_parked();

    // Typed as SQL, the text reaches the server unquoted.
    let note = field(&detail, 2, &cx);
    focus(&note, &mut cx);
    detail.update_in(&mut cx, |detail, window, cx| {
        detail.toggle_expression(2, window, cx)
    });
    cx.run_until_parked();
    type_text(&note, "upper('b')", &mut cx);
    let statements = pending(&mut cx);
    assert_eq!(statements.len(), 1, "{statements:?}");
    assert!(
        statements[0].contains(r#""note" = upper('b')"#),
        "{}",
        statements[0]
    );
    assert!(table_state.read_with(&cx, |state, _| {
        state.delegate().edit_state.is_expression(0, 2)
    }));

    // Switched back, the same text is a value again.
    detail.update_in(&mut cx, |detail, window, cx| {
        detail.toggle_expression(2, window, cx)
    });
    cx.run_until_parked();
    let statements = pending(&mut cx);
    assert!(
        statements[0].contains(r#""note" = 'upper(''b'')'"#),
        "{}",
        statements[0]
    );
    assert!(!detail.read_with(&cx, |detail, _| detail.field_is_expression(2)));

    // The picker opens on the field's date and its pick is applied.
    detail.update_in(&mut cx, |detail, window, cx| {
        detail.open_date_picker(1, window, cx)
    });
    cx.run_until_parked();
    let picker = detail
        .read_with(&cx, |detail, _| detail.date_picker())
        .expect("the picker should be open");
    picker.update_in(&mut cx, |picker, window, cx| {
        picker.select(
            NaiveDate::from_ymd_opt(2024, 2, 1).expect("valid date"),
            NaiveTime::MIN,
            window,
            cx,
        );
        picker.apply(cx);
    });
    cx.run_until_parked();
    assert!(detail.read_with(&cx, |detail, _| detail.date_picker().is_none()));
    assert_eq!(text(&field(&detail, 1, &cx), &mut cx), "2024-02-01");
    assert_eq!(
        table_state
            .read_with(&cx, |state, _| state.delegate().stored_cell_value(0, 1))
            .as_deref(),
        Some("2024-02-01")
    );
    let statements = pending(&mut cx);
    assert_eq!(statements.len(), 1, "{statements:?}");
    assert!(
        statements[0].contains(r#""day" = '2024-02-01'"#),
        "{}",
        statements[0]
    );
}
