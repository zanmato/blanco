//! End-to-end tests of the foreground bridge against a real `BlancoApp`: the
//! requests an MCP tool would send, answered by the actual editor panel, with
//! `run_tab` executing against the harness's SQLite file.

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use blanco_core::ConnectionContext;
use gpui::{TestAppContext, VisualTestContext};

use super::McpService;
use super::bridge::{McpBridgeClient, McpRequest, TabSelector, TabSummary};
use crate::editor::tab_access::WriteOperation;
use crate::test_harness::FullAppHarness;
use gpui::Focusable as _;

/// Poll `future` to completion while pumping the GPUI executor, so the
/// foreground listener gets to answer. Sleeps between rounds because tokio
/// (database IO) runs on threads the test executor cannot see.
fn drive<T: Send + 'static>(
    cx: &mut VisualTestContext,
    future: impl Future<Output = T> + Send + 'static,
) -> T {
    let task = cx.executor().spawn(future);
    let mut task = pin!(task);
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    for _ in 0..4000 {
        cx.run_until_parked();
        if let Poll::Ready(value) = task.as_mut().poll(&mut context) {
            return value;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("bridge request did not finish in time");
}

fn list_tabs(client: &McpBridgeClient, cx: &mut VisualTestContext) -> Vec<TabSummary> {
    let client = client.clone();
    drive(cx, async move {
        client
            .request(|reply| McpRequest::ListTabs {
                terminal: None,
                reply,
            })
            .await
    })
    .expect("list_tabs")
}

fn read_tab(
    client: &McpBridgeClient,
    tab: TabSelector,
    cx: &mut VisualTestContext,
) -> Result<super::bridge::TabContent, String> {
    let client = client.clone();
    drive(cx, async move {
        client
            .request(|reply| McpRequest::ReadTab {
                tab,
                start_line: None,
                end_line: None,
                reply,
            })
            .await
    })
}

fn write_tab(
    client: &McpBridgeClient,
    tab: TabSelector,
    operation: WriteOperation,
    content: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
    cx: &mut VisualTestContext,
) -> Result<super::bridge::WriteOutcome, String> {
    let client = client.clone();
    let content = content.to_string();
    drive(cx, async move {
        client
            .request(|reply| McpRequest::WriteTab {
                tab,
                edit: super::bridge::TabEdit {
                    operation,
                    content,
                    start_line,
                    end_line,
                },
                reply,
            })
            .await
    })
}

fn run_tab(
    client: &McpBridgeClient,
    tab: TabSelector,
    cx: &mut VisualTestContext,
) -> Result<serde_json::Value, String> {
    let client = client.clone();
    drive(cx, async move {
        let run = client
            .request(|reply| McpRequest::PrepareRunTab { tab, reply })
            .await?;
        client
            .request(|reply| McpRequest::RunTab { run, reply })
            .await
    })
}

fn by_id(id: u64) -> TabSelector {
    TabSelector::by_id(id)
}

#[gpui::test]
async fn bridge_reads_writes_creates_and_runs_tabs(cx: &mut TestAppContext) {
    let harness = FullAppHarness::new(cx);
    let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
    let client = cx.update(|_, cx| McpService::global(cx).client());

    let tabs = list_tabs(&client, &mut cx);
    assert_eq!(tabs.len(), 1);
    let first = &tabs[0];
    assert_eq!(first.title, "Test Query");
    assert_eq!(first.kind, "query");
    assert!(first.active);
    let first_id = first.id.expect("query tabs have ids");
    let connection = first
        .connection
        .clone()
        .expect("query tab has a connection");
    assert_eq!(connection.db_type, "SQLite");

    let outcome = write_tab(
        &client,
        TabSelector::default(),
        WriteOperation::ReplaceAll,
        "SELECT 1 AS one;\nSELECT 2 AS two;",
        None,
        None,
        &mut cx,
    )
    .expect("replace_all");
    assert_eq!(outcome.total_lines, 2);

    let content = read_tab(&client, TabSelector::default(), &mut cx).expect("read_tab");
    assert_eq!(content.content, "1: SELECT 1 AS one;\n2: SELECT 2 AS two;");
    assert_eq!(content.total_lines, 2);
    assert!(!content.truncated);

    let outcome = write_tab(
        &client,
        by_id(first_id),
        WriteOperation::ReplaceLines,
        "SELECT 3 AS three;",
        Some(2),
        Some(2),
        &mut cx,
    )
    .expect("replace_lines");
    assert_eq!(outcome.message, "Replaced lines 2-2");
    let content = read_tab(&client, by_id(first_id), &mut cx).expect("read after replace");
    assert_eq!(
        content.content,
        "1: SELECT 1 AS one;\n2: SELECT 3 AS three;"
    );

    let active_connection = {
        let client = client.clone();
        drive(&mut cx, async move {
            client
                .request(|reply| McpRequest::TabConnection {
                    tab: TabSelector::default(),
                    reply,
                })
                .await
        })
        .expect("active tab has a connection")
    };
    assert_eq!(active_connection.connection_id, connection.connection_id);
    assert_eq!(active_connection.database, "main");

    let missing = read_tab(&client, by_id(999_999), &mut cx).expect_err("unknown id fails");
    assert!(missing.contains("No tab with id"), "{missing}");

    let context = ConnectionContext {
        connection_id: connection.connection_id,
        connection_name: connection.connection_name.clone(),
        db_type: blanco_core::DatabaseType::SQLite,
        database_name: connection.database,
        schema_name: None,
        environment_type: None,
    };
    let created = {
        let client = client.clone();
        drive(&mut cx, async move {
            client
                .request(|reply| McpRequest::CreateQueryTab {
                    terminal: None,
                    context,
                    content: Some("SELECT 42 AS answer".to_string()),
                    title: Some("Answer".to_string()),
                    reply,
                })
                .await
        })
        .expect("create_query_tab")
    };
    assert_eq!(created.index, 1);
    assert_eq!(created.title, "Answer");
    assert!(!created.active, "the user's tab stays in front");
    let created_id = created.id.expect("new tab has an id");
    assert_ne!(created_id, first_id);

    let activated = {
        let client = client.clone();
        drive(&mut cx, async move {
            client
                .request(|reply| McpRequest::SetActiveTab {
                    tab: TabSelector {
                        index: Some(0),
                        ..TabSelector::default()
                    },
                    reply,
                })
                .await
        })
        .expect("set_active_tab")
    };
    assert_eq!(activated.index, 0);
    assert!(activated.active);

    let result = run_tab(&client, by_id(created_id), &mut cx).expect("run_tab succeeds");
    assert_eq!(result["columns"], serde_json::json!(["answer"]));
    assert_eq!(result["rows"], serde_json::json!([["42"]]));
    assert_eq!(result["truncated"], false);
    let tabs = list_tabs(&client, &mut cx);
    assert!(tabs[0].active, "run_tab leaves the user's tab in front");
    let editor_panel = harness.editor_panel(&cx);
    editor_panel.read_with(&cx, |panel, _| {
        assert_eq!(panel.unseen_run(1), Some(true));
        assert_eq!(panel.unseen_run(0), None);
    });

    write_tab(
        &client,
        by_id(created_id),
        WriteOperation::ReplaceAll,
        "SELECT * FROM table_that_does_not_exist",
        None,
        None,
        &mut cx,
    )
    .expect("replace_all");
    let failure = run_tab(&client, by_id(created_id), &mut cx).expect_err("bad query fails");
    assert!(failure.contains("table_that_does_not_exist"), "{failure}");
    editor_panel.read_with(&cx, |panel, _| assert_eq!(panel.unseen_run(1), Some(false)));
    editor_panel.update_in(&mut cx, |panel, window, cx| {
        panel.activate_tab(1, window, cx);
    });
    cx.run_until_parked();
    editor_panel.read_with(&cx, |panel, _| assert_eq!(panel.unseen_run(1), None));

    write_tab(
        &client,
        by_id(created_id),
        WriteOperation::ReplaceAll,
        "",
        None,
        None,
        &mut cx,
    )
    .expect("clear tab");
    let empty = run_tab(&client, by_id(created_id), &mut cx).expect_err("empty tab fails");
    assert!(empty.contains("No query to execute"), "{empty}");

    // The statement the write policy saw is the one that runs, even when the
    // tab changed while the user was answering the dialog.
    write_tab(
        &client,
        by_id(created_id),
        WriteOperation::ReplaceAll,
        "SELECT 'prepared' AS which",
        None,
        None,
        &mut cx,
    )
    .expect("write the prepared statement");
    let run = {
        let client = client.clone();
        drive(&mut cx, async move {
            client
                .request(|reply| McpRequest::PrepareRunTab {
                    tab: by_id(created_id),
                    reply,
                })
                .await
        })
    }
    .expect("prepare run");
    assert_eq!(run.sql, "SELECT 'prepared' AS which");
    write_tab(
        &client,
        by_id(created_id),
        WriteOperation::ReplaceAll,
        "SELECT 'edited' AS which",
        None,
        None,
        &mut cx,
    )
    .expect("edit the tab");
    let result = {
        let client = client.clone();
        drive(&mut cx, async move {
            client
                .request(|reply| McpRequest::RunTab { run, reply })
                .await
        })
    }
    .expect("run the prepared statement");
    assert_eq!(result["rows"], serde_json::json!([["prepared"]]));
}

/// Reading without naming a tab follows the user, in the window the agent's
/// terminal is in even with another one in front.
#[gpui::test]
async fn agents_see_the_tab_the_user_is_in(cx: &mut TestAppContext) {
    let harness = FullAppHarness::new(cx);
    let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
    let client = cx.update(|_, cx| McpService::global(cx).client());
    let editor_panel = harness.editor_panel(&cx);
    let first_tab = editor_panel
        .read_with(&cx, |panel, _| panel.active_tab_id())
        .expect("query tab id");
    let context = editor_panel
        .read_with(&cx, |panel, cx| panel.active_context(cx))
        .expect("context");

    // The shells' configuration would land in the user's workspace folder.
    cx.update(|_, cx| McpService::mark_running_for_test(cx));
    let panel = harness
        .app
        .read_with(&cx, |app, _| app.terminal_panel().clone());
    panel.update_in(&mut cx, |panel, window, cx| panel.toggle(window, cx));
    panel.update_in(&mut cx, |panel, window, cx| panel.open_terminal(window, cx));
    cx.run_until_parked();
    let ids = panel.read_with(&cx, |panel, _| panel.terminal_ids());
    let [terminal, other_terminal] = ids[..] else {
        panic!("expected two terminals, got {ids:?}");
    };
    let from_terminal = TabSelector {
        terminal: Some(terminal),
        ..TabSelector::default()
    };

    editor_panel.update_in(&mut cx, |panel, window, cx| {
        let tab = panel.active_query_tab().expect("query tab");
        tab.editor.update(cx, |editor, cx| {
            editor.set_value("SELECT 1;\nSELECT 2;", window, cx);
            editor.set_selected_range(10..18, window, cx);
        });
    });
    let seen = read_tab(&client, from_terminal, &mut cx).expect("read_tab");
    assert_eq!(seen.tab.id, Some(first_tab));
    assert_eq!(seen.selection.as_deref(), Some("SELECT 2"));
    assert_eq!(seen.cursor_line, Some(2));
    assert_eq!(
        seen.tab
            .connection
            .map(|connection| connection.connection_id),
        Some(context.connection_id)
    );

    // It follows the user to another tab, and to one without text.
    let created = {
        let client = client.clone();
        drive(&mut cx, async move {
            client
                .request(|reply| McpRequest::CreateQueryTab {
                    terminal: Some(terminal),
                    context,
                    content: None,
                    title: Some("Agent".to_string()),
                    reply,
                })
                .await
        })
        .expect("create_query_tab")
    };
    let seen = read_tab(&client, from_terminal, &mut cx).expect("read_tab");
    assert_eq!(seen.tab.id, Some(first_tab), "a new tab stays behind");
    editor_panel.update_in(&mut cx, |panel, window, cx| {
        panel.activate_tab(created.index, window, cx)
    });
    let seen = read_tab(&client, from_terminal, &mut cx).expect("read_tab");
    assert_eq!(seen.tab.id, created.id);
    editor_panel.update_in(&mut cx, |panel, window, cx| {
        panel.add_settings_tab(window, cx)
    });
    let seen = read_tab(&client, from_terminal, &mut cx).expect("read_tab");
    assert_eq!(seen.tab.kind, "settings");

    // Another window in front changes nothing for this window's terminals.
    editor_panel.update(&mut cx, |panel, cx| {
        panel.move_tab_to_new_window(created.index, cx)
    });
    cx.run_until_parked();
    let seen = read_tab(&client, from_terminal, &mut cx).expect("read_tab");
    assert_eq!(seen.tab.kind, "settings");
    let tabs = {
        let client = client.clone();
        drive(&mut cx, async move {
            client
                .request(|reply| McpRequest::ListTabs {
                    terminal: Some(terminal),
                    reply,
                })
                .await
        })
        .expect("list_tabs")
    };
    let windows: std::collections::HashSet<i64> = tabs.iter().map(|tab| tab.window).collect();
    assert_eq!(windows.len(), 2, "list_tabs covers every window: {tabs:?}");
    let current: Vec<&str> = tabs
        .iter()
        .filter(|tab| tab.current)
        .map(|tab| tab.kind)
        .collect();
    assert_eq!(current, ["settings"]);

    // Hiding keeps the shells; closing the last one closes the panel.
    panel.update_in(&mut cx, |panel, window, cx| {
        panel.toggle(window, cx);
        assert!(!panel.is_open());
        assert_eq!(panel.terminal_ids(), [terminal, other_terminal]);
        panel.toggle(window, cx);
        panel.close_for_test(0, window, cx);
        assert!(panel.is_open());
        panel.close_for_test(0, window, cx);
        assert!(!panel.is_open());
    });
    let editor_focused = editor_panel.update_in(&mut cx, |panel, window, cx| {
        panel.focus_handle(cx).contains_focused(window, cx)
    });
    assert!(editor_focused, "focus returns to the editor");
}

/// Tabs run beside each other, each one thing at a time, and a run keeps to
/// the tab it was started in.
#[gpui::test]
async fn tabs_run_beside_each_other(cx: &mut TestAppContext) {
    let harness = FullAppHarness::new(cx);
    let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
    let client = cx.update(|_, cx| McpService::global(cx).client());
    let editor_panel = harness.editor_panel(&cx);
    let first_tab = editor_panel
        .read_with(&cx, |panel, _| panel.active_tab_id())
        .expect("tab id");
    let context = editor_panel
        .read_with(&cx, |panel, cx| panel.active_context(cx))
        .expect("context");
    let second_tab = {
        let client = client.clone();
        drive(&mut cx, async move {
            client
                .request(|reply| McpRequest::CreateQueryTab {
                    terminal: None,
                    context,
                    content: Some("SELECT 2 AS two".to_string()),
                    title: None,
                    reply,
                })
                .await
        })
        .expect("create_query_tab")
        .id
        .expect("tab id")
    };

    // The user's query never ends on its own.
    write_tab(
        &client,
        by_id(first_tab),
        WriteOperation::ReplaceAll,
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n",
        None,
        None,
        &mut cx,
    )
    .expect("write");
    editor_panel.update_in(&mut cx, |panel, window, cx| panel.on_run_query(window, cx));
    assert!(editor_panel.read_with(&cx, |panel, _| panel.is_loading()));

    let result = run_tab(&client, by_id(second_tab), &mut cx).expect("runs beside it");
    assert_eq!(result["rows"], serde_json::json!([["2"]]));
    assert!(
        editor_panel.read_with(&cx, |panel, _| panel.is_loading()),
        "the user's query goes on"
    );
    let refused = run_tab(&client, by_id(first_tab), &mut cx).expect_err("one per tab");
    assert!(refused.contains("free to run"), "{refused}");

    editor_panel.update(&mut cx, |panel, cx| panel.abort_running_query(cx));
    for _ in 0..200 {
        cx.run_until_parked();
        if !editor_panel.read_with(&cx, |panel, _| panel.is_loading()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("Stop did not end the run");
}

/// PostgreSQL's pool holds one connection, so a run beside another on it
/// waits its turn, past the timeout the pool gives up at.
#[gpui::test]
async fn runs_on_one_connection_take_turns(cx: &mut TestAppContext) {
    let harness = FullAppHarness::new(cx);
    let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
    // A pool keeps the timeout it was made with, so it is put back at once.
    let timeout = blanco_core::connect_timeout().as_secs();
    blanco_core::set_connect_timeout_secs(3);
    let server = crate::test_harness::LiveServer::connect(
        (blanco_core::DatabaseType::PostgreSQL, 5488),
        990_417,
        "SELECT 1",
        &mut cx,
    );
    blanco_core::set_connect_timeout_secs(timeout);
    let Some(server) = server else {
        return;
    };
    let client = cx.update(|_, cx| McpService::global(cx).client());
    let create = |content: String, cx: &mut VisualTestContext| {
        let context = ConnectionContext {
            connection_id: server.config_id,
            connection_name: "it-turns".to_string(),
            db_type: server.db_type,
            database_name: "blanco".to_string(),
            schema_name: None,
            environment_type: None,
        };
        let client = client.clone();
        drive(cx, async move {
            client
                .request(|reply| McpRequest::CreateQueryTab {
                    terminal: None,
                    context,
                    content: Some(content),
                    title: None,
                    reply,
                })
                .await
        })
        .expect("create_query_tab")
    };
    let slow = create("SELECT pg_sleep(6)".to_string(), &mut cx);
    let quick = create("SELECT 7 AS seven".to_string(), &mut cx);
    let editor_panel = harness.editor_panel(&cx);
    editor_panel.update_in(&mut cx, |panel, window, cx| {
        panel.activate_tab(slow.index, window, cx);
        panel.on_run_query(window, cx);
    });
    cx.run_until_parked();
    std::thread::sleep(Duration::from_millis(500));
    let quick_id = quick.id.expect("tab id");
    let result = run_tab(&client, by_id(quick_id), &mut cx).expect("waits for its turn");
    assert_eq!(result["rows"], serde_json::json!([["7"]]));
}
