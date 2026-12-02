use gpui::{App, AppContext, Context, EntityId, ParentElement, SharedString, Task, Window, px};
use gpui_component::{
    WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::{DialogAction, DialogClose, DialogFooter},
    notification::NotificationType,
};
use ropey::Rope;
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use crate::app_settings::AppSettings;
use crate::result_ext::ResultExt;
use crate::results_panel::deferred_values::DeferredRead;
use crate::sql::{extract_statement_info, extract_statement_info_with_styles};
use crate::status_bar::{ActivityReporter, ActivityResult};
use crate::time_format;
use app_database::{AppDatabase, QueryHistoryData};
use blanco_core::{ExplainMode, QueryTiming, ServerVariant, StatementAccess};
use database::{DatabaseService, DatabaseServiceTrait};
use sql_parser::statement_parser::QueryParameter;

/// Run outcomes reported in English to agents through `QueryRunEnded`.
/// Panels compare against them to tell the user in their own language.
pub(crate) const WRITE_NOT_CONFIRMED: &str = "The user did not confirm the write on PROD.";
pub(crate) const RUN_CANCELLED: &str = "Query cancelled by the user.";

use super::parameter_form::ParameterForm;
use super::{EditorPanel, ProdWritePrompt, SQL_QUERY_LOG_MAX_LENGTH, TabType};

/// A statement Run is about to execute, before its bind parameters are
/// filled in.
pub(crate) struct StatementToRun {
    pub query: String,
    pub parameters: Vec<QueryParameter>,
}

/// Who started a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunOrigin {
    User,
    /// An MCP caller, whose statement the write policy has already put to the
    /// user where it should, so environments that confirm writes do not ask
    /// again.
    Agent,
}

/// A run going on in a tab.
pub(super) struct TabRunState {
    /// Shows what comes back.
    pub task: Task<()>,
    pub abort: RunAbort,
}

/// How a tab's run is stopped.
pub(super) enum RunAbort {
    /// Dropping the task driving the database call cancels it, while the
    /// run's own task goes on to report that.
    Query(Option<Task<()>>),
    /// Scripts own an OS thread, which unwinds once the flag is raised.
    Script(Arc<std::sync::atomic::AtomicBool>),
}

/// Whose turn it is on connections that serve one statement at a time, by
/// connection and database. Without it a run would wait for a pool's only
/// connection, which gives up at the connect timeout.
#[derive(Default)]
struct ConnectionTurns(HashMap<(i64, String), Arc<smol::lock::Mutex<()>>>);

impl gpui::Global for ConnectionTurns {}

fn connection_turn(connection_id: i64, database: &str, cx: &mut App) -> Arc<smol::lock::Mutex<()>> {
    cx.default_global::<ConnectionTurns>()
        .0
        .entry((connection_id, database.to_string()))
        .or_default()
        .clone()
}

/// Why Run found nothing to execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NothingToRun {
    Command,
    Query,
}

impl NothingToRun {
    /// In English, for the MCP caller the run outcome goes to.
    pub(crate) fn agent_message(self) -> String {
        match self {
            NothingToRun::Command => "No command to run".to_string(),
            NothingToRun::Query => "No query to execute".to_string(),
        }
    }

    fn user_message(self) -> SharedString {
        match self {
            NothingToRun::Command => t!("editor.run.no_command").into(),
            NothingToRun::Query => t!("editor.run.no_query").into(),
        }
    }
}

/// Thresholds above which a loaded result gets a size warning.
const LARGE_RESULT_ROWS: usize = 100_000;
const LARGE_RESULT_CELLS: usize = 1_000_000;
const LARGE_RESULT_BYTES: usize = 64 * 1024 * 1024;

/// The bind parameters in `query`, in the dialect's placeholder syntaxes.
pub(super) fn statement_parameters(
    db_type: blanco_core::DatabaseType,
    query: &str,
) -> Vec<QueryParameter> {
    if !db_type.supports_sql() {
        return Vec::new();
    }
    extract_statement_info_with_styles(
        db_type.sql_grammar(),
        &Rope::from_str(query),
        0,
        db_type.parameter_styles(),
    )
    .map(|info| info.parameters)
    .unwrap_or_default()
}

impl EditorPanel {
    /// Handler for Run Query button/keyboard
    /// Checks for parameters and shows modal if needed, otherwise executes directly
    pub fn on_run_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Extract the values we need before any mutable borrows
        let tab_index = self.active_tab_ix;
        let Some(tab) = self.run_tab_id(tab_index) else {
            return;
        };

        if let Some(TabType::Script(script_tab)) = self.tabs.get(tab_index) {
            // A script can issue any statement through `db`, so the whole run
            // is confirmed rather than individual statements.
            if let Some(environment) = script_tab.context.environment_type
                && environment.confirms_writes()
            {
                let connection_name = script_tab.context.connection_name.clone();
                self.confirm_prod_write(
                    ProdWritePrompt {
                        title: t!("editor.prod_write.script_title", environment = environment)
                            .into_owned(),
                        message: t!(
                            "editor.prod_write.script_message",
                            connection = connection_name,
                            environment = environment
                        )
                        .into_owned(),
                        confirm_label: t!(
                            "editor.prod_write.run_confirm",
                            environment = environment
                        )
                        .into_owned(),
                        tab,
                    },
                    move |panel, window, cx| panel.execute_script_tab(tab, window, cx),
                    None,
                    window,
                    cx,
                );
                return;
            }
            self.execute_script_tab(tab, window, cx);
            return;
        }

        match self.statement_to_run(tab_index, cx) {
            Ok(Some(statement)) => self.run_statement(tab, statement, RunOrigin::User, window, cx),
            Ok(None) => {}
            Err(nothing) => {
                window.push_notification((NotificationType::Error, nothing.user_message()), cx);
                cx.emit(super::EditorPanelEvent::QueryRunEnded {
                    tab,
                    outcome: Err(nothing.agent_message()),
                });
            }
        }
    }

    /// What Run executes in query tab `tab_index`: the selection, else the
    /// statement at the cursor (for Redis the command on the cursor's line).
    /// `None` when the tab is not a query tab.
    pub(super) fn statement_to_run(
        &self,
        tab_index: usize,
        cx: &App,
    ) -> Result<Option<StatementToRun>, NothingToRun> {
        let Some(TabType::Query(query_tab)) = self.tabs.get(tab_index) else {
            return Ok(None);
        };
        let editor = query_tab.editor.read(cx);
        let full_text = editor.text().to_string();
        let cursor_pos = editor.cursor();
        let selected_text = editor.selected_text().to_string();
        let db_type = query_tab.context.db_type;

        // Non-SQL backends (Redis) have no grammar to parse and no bind
        // parameters: treat the buffer as one command per line and run the
        // line at the cursor (or the selection verbatim).
        if !db_type.supports_sql() {
            let command = if !selected_text.trim().is_empty() {
                selected_text.trim().to_string()
            } else {
                crate::sql::extract_command_at_cursor(&full_text, cursor_pos).unwrap_or_default()
            };
            if command.is_empty() {
                return Err(NothingToRun::Command);
            }
            return Ok(Some(StatementToRun {
                query: command,
                parameters: Vec::new(),
            }));
        }

        // Only treat the dialect's actual placeholder syntaxes as parameters,
        // so e.g. Postgres jsonb operators (`?`, `?|`, `?&`) don't trigger the
        // parameter form.
        let param_styles = db_type.parameter_styles();
        let statement_info = if !selected_text.trim().is_empty() {
            let selected_text = Rope::from_str(&selected_text);
            extract_statement_info_with_styles(
                db_type.sql_grammar(),
                &selected_text,
                0,
                param_styles,
            )
        } else {
            let full_text = Rope::from_str(&full_text);
            extract_statement_info_with_styles(
                db_type.sql_grammar(),
                &full_text,
                cursor_pos,
                param_styles,
            )
        };
        let query = if !selected_text.trim().is_empty() {
            selected_text
        } else {
            statement_info
                .as_ref()
                .map(|info| info.text.clone())
                .unwrap_or_default()
        };
        if query.is_empty() {
            return Err(NothingToRun::Query);
        }
        // The dashboard a tab came from writes out its own `$` names, which
        // are no bind parameters to ask for.
        let dashboard = query_tab
            .results_panel
            .read(cx)
            .dashboard_link()
            .map(|link| link.parameters());
        Ok(Some(StatementToRun {
            query,
            parameters: statement_info
                .map(|info| info.parameters)
                .unwrap_or_default()
                .into_iter()
                .filter(|parameter| {
                    dashboard
                        .as_ref()
                        .is_none_or(|dashboard| !dashboard.covers(parameter))
                })
                .collect(),
        }))
    }

    /// Run `statement` on the query tab `tab`, through the parameter form
    /// when it has bind parameters.
    pub(super) fn run_statement(
        &mut self,
        tab: EntityId,
        statement: StatementToRun,
        origin: RunOrigin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !statement.parameters.is_empty() {
            self.show_parameter_modal(tab, statement, origin, window, cx);
            return;
        }
        match origin {
            RunOrigin::User => self.execute_query(tab, statement.query, window, cx),
            RunOrigin::Agent => {
                self.execute_query_unchecked(tab, statement.query, origin, window, cx)
            }
        }
    }

    /// The id runs know the tab at `index` by, its editor's, which holds
    /// while tabs open, close and move around it.
    pub(super) fn run_tab_id(&self, index: usize) -> Option<EntityId> {
        self.tabs
            .get(index)?
            .connection_tab()
            .map(|tab| tab.editor.entity_id())
    }

    pub(super) fn run_tab_index(&self, tab: EntityId) -> Option<usize> {
        self.tabs.iter().position(|candidate| {
            candidate
                .connection_tab()
                .is_some_and(|candidate| candidate.editor.entity_id() == tab)
        })
    }

    fn query_tab_by_id(&self, tab: EntityId) -> Option<&super::QueryTab> {
        self.tabs.get(self.run_tab_index(tab)?)?.query()
    }

    fn query_tab_by_id_mut(&mut self, tab: EntityId) -> Option<&mut super::QueryTab> {
        let index = self.run_tab_index(tab)?;
        match self.tabs.get_mut(index)? {
            TabType::Query(query_tab) => Some(query_tab),
            _ => None,
        }
    }

    pub(super) fn is_running(&self, tab: EntityId) -> bool {
        self.runs.contains_key(&tab)
    }

    pub(super) fn active_tab_runs(&self) -> bool {
        self.run_tab_id(self.active_tab_ix)
            .is_some_and(|tab| self.is_running(tab))
    }

    /// Note a run started on `tab`. One still running there gives way to it.
    pub(super) fn start_run(&mut self, tab: EntityId, run: TabRunState, cx: &mut Context<Self>) {
        if let Some(tab_index) = self.run_tab_index(tab)
            && let Some(tab) = self
                .tabs
                .get_mut(tab_index)
                .and_then(TabType::connection_tab_mut)
        {
            tab.unseen_run = None;
        }
        if self.runs.insert(tab, run).is_some() {
            cx.emit(super::EditorPanelEvent::QueryRunReplaced { tab });
        }
        cx.notify();
    }

    /// Note the run on `tab` ended. A tab that is not in front is marked
    /// until it is shown.
    pub(super) fn finish_run(&mut self, tab: EntityId, succeeded: bool, cx: &mut Context<Self>) {
        if let Some(run) = self.runs.remove(&tab) {
            // Called from within the task, which has more to do.
            run.task.detach();
        }
        if let Some(index) = self.run_tab_index(tab)
            && index != self.active_tab_ix
            && let Some(tab) = self
                .tabs
                .get_mut(index)
                .and_then(TabType::connection_tab_mut)
        {
            tab.unseen_run = Some(succeeded);
        }
        cx.notify();
    }

    /// Wrap the statement at the cursor in the active connection's EXPLAIN
    /// and run it. The plan lands as a normal result tab (multi-result aware)
    /// so the user can pin it. [`ExplainMode::Analyze`] executes the
    /// statement, so a write is confirmed first.
    pub fn on_explain_query(
        &mut self,
        mode: ExplainMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab_index = self.active_tab_ix;
        let Some(TabType::Query(query_tab)) = self.tabs.get(tab_index) else {
            return;
        };
        let tab = query_tab.editor.entity_id();
        let editor = query_tab.editor.read(cx);
        let full_text = editor.text().to_string();
        let cursor_pos = editor.cursor();
        let selected_text = editor.selected_text().to_string();
        let connection_id = query_tab.context.connection_id;
        let database_name = query_tab.context.database_name.clone();
        let db_type = query_tab.context.db_type;
        let dialect = db_type.dialect();

        if mode == ExplainMode::Analyze && !dialect.supports_explain_analyze() {
            window.push_notification(
                (
                    NotificationType::Error,
                    SharedString::from(t!(
                        "editor.explain_analyze_unsupported",
                        database = db_type.as_str()
                    )),
                ),
                cx,
            );
            return;
        }
        let raw = if !selected_text.trim().is_empty() {
            selected_text
        } else {
            let full = Rope::from_str(&full_text);
            extract_statement_info(db_type.sql_grammar(), &full, cursor_pos)
                .map(|info| info.text)
                .unwrap_or_default()
        };
        if raw.trim().is_empty() {
            window.push_notification((NotificationType::Error, t!("editor.explain_no_query")), cx);
            return;
        }

        if !dialect.has_server_variants() {
            self.run_explain(tab, raw, mode, ServerVariant::Standard, window, cx);
            return;
        }
        // MySQL connections ask whether the server is MariaDB, which spells
        // EXPLAIN differently. The answer is cached by the connection.
        let db_service = DatabaseService::global(cx).clone();
        cx.spawn_in(window, async move |panel, cx| {
            let variant = match db_service
                .get_or_create_connection_by_id(connection_id, Some(&database_name))
                .await
            {
                Ok(connection) => connection.server_variant().await,
                Err(error) => Err(error),
            };
            panel
                .update_in(cx, |panel, window, cx| match variant {
                    Ok(variant) => panel.run_explain(tab, raw, mode, variant, window, cx),
                    Err(error) => window.push_notification(
                        (
                            NotificationType::Error,
                            SharedString::from(t!(
                                "editor.explain_failed",
                                error = format!("{error:#}")
                            )),
                        ),
                        cx,
                    ),
                })
                .log_err();
        })
        .detach();
    }

    fn run_explain(
        &mut self,
        tab: EntityId,
        statement: String,
        mode: ExplainMode,
        variant: ServerVariant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(query_tab) = self.query_tab_by_id(tab) else {
            return;
        };
        let db_type = query_tab.context.db_type;
        let Some(wrapped) = db_type.dialect().explain(&statement, mode, variant) else {
            return;
        };
        let runs_write = mode == ExplainMode::Analyze
            && blanco_core::write_guard::classify(db_type, &statement) == StatementAccess::Write;
        if runs_write {
            self.confirm_explain_analyze_write(tab, wrapped, window, cx);
        } else {
            self.execute_query(tab, wrapped, window, cx);
        }
    }

    /// Explain Analyze runs the statement, so a write is confirmed on every
    /// connection, not only PROD ones. The confirmation stands in for the
    /// PROD one as well.
    fn confirm_explain_analyze_write(
        &mut self,
        tab: EntityId,
        wrapped: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(query_tab) = self.query_tab_by_id(tab) else {
            return;
        };
        let message = match query_tab.context.environment_type {
            Some(environment) if environment.confirms_writes() => t!(
                "editor.explain_analyze_confirm.message_tagged",
                connection = query_tab.context.connection_name,
                environment = environment
            ),
            _ => t!("editor.explain_analyze_confirm.message"),
        }
        .into_owned();
        let weak_panel = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let weak_panel = weak_panel.clone();
            let wrapped = wrapped.clone();
            dialog
                .title(t!("editor.explain_analyze_confirm.title"))
                .child(message.clone())
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new().child(
                                Button::new("explain-analyze-cancel")
                                    .label(t!("editor.cancel"))
                                    .outline(),
                            ),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("explain-analyze-confirm")
                                    .danger()
                                    .label(t!("editor.explain_analyze_confirm.confirm"))
                                    .on_click(move |_, window, cx| {
                                        weak_panel
                                            .update(cx, |panel, cx| {
                                                panel.execute_query_unchecked(
                                                    tab,
                                                    wrapped.clone(),
                                                    RunOrigin::User,
                                                    window,
                                                    cx,
                                                );
                                            })
                                            .log_err();
                                    }),
                            ),
                        ),
                )
        });
    }

    /// Run `query` on the tab `tab`, first asking for confirmation when the
    /// tab's connection is tagged PROD and the statement modifies data. The
    /// classifier is conservative (unknown statements count as writes), so a
    /// production connection never runs a write without a click.
    pub(super) fn execute_query(
        &mut self,
        tab: EntityId,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(query_tab) = self.query_tab_by_id(tab) else {
            return;
        };
        let confirming_environment = query_tab
            .context
            .environment_type
            .filter(|environment| environment.confirms_writes());
        let is_write = blanco_core::write_guard::classify(query_tab.context.db_type, &query)
            == StatementAccess::Write;
        let Some(environment) = confirming_environment.filter(|_| is_write) else {
            self.execute_query_unchecked(tab, query, RunOrigin::User, window, cx);
            return;
        };

        let connection_name = query_tab.context.connection_name.clone();
        self.confirm_prod_write(
            ProdWritePrompt {
                title: t!(
                    "editor.prod_write.statement_title",
                    environment = environment
                )
                .into_owned(),
                message: t!(
                    "editor.prod_write.statement_message",
                    connection = connection_name,
                    environment = environment
                )
                .into_owned(),
                confirm_label: t!("editor.prod_write.run_confirm", environment = environment)
                    .into_owned(),
                tab,
            },
            move |panel, window, cx| {
                panel.execute_query_unchecked(tab, query.clone(), RunOrigin::User, window, cx)
            },
            Some(Box::new(move |_, cx| {
                cx.emit(super::EditorPanelEvent::QueryRunEnded {
                    tab,
                    outcome: Err(WRITE_NOT_CONFIRMED.to_string()),
                });
            })),
            window,
            cx,
        );
    }

    pub(super) fn execute_query_unchecked(
        &mut self,
        tab_id: EntityId,
        query: String,
        origin: RunOrigin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Save the current tab before executing the query
        // Extract the tab data we need before starting async operations
        let Some(tab_index) = self.run_tab_index(tab_id) else {
            return;
        };
        let run_timestamp = chrono::Utc::now().timestamp();
        if let Some(TabType::Query(query_tab)) = self.tabs.get_mut(tab_index) {
            query_tab.last_run_at = Some(run_timestamp);
        }
        // Save the tab with its run time. The autosave path inserts a new
        // tab's row exactly once even while an earlier save is in flight.
        self.save_tab_for_editor(tab_id, cx);
        let tab = self.tabs.get(tab_index);

        if let Some(TabType::Query(query_tab)) = tab {
            let connection_id = query_tab.context.connection_id;
            let db_type = query_tab.context.db_type;

            // Report the in-flight query to the status bar. The guard moves into
            // the foreground result task: success/error finish it with an
            // outcome, cancellation drops it (clearing the line).
            let activity_label = query_tab.context.connection_name.clone();
            let activity = ActivityReporter::global(cx).begin(t!(
                "editor.activity.executing_query",
                connection = activity_label
            ));

            // The log and the history keep the query with its passwords
            // masked; the server gets it as typed.
            let kept_query = blanco_core::password_mask::mask_passwords(db_type.dialect(), &query);

            // Log the query to the SQL log, truncating if too long
            let query_for_log = if kept_query.chars().count() > SQL_QUERY_LOG_MAX_LENGTH {
                t!(
                    "editor.log.truncated_query",
                    query = kept_query
                        .chars()
                        .take(SQL_QUERY_LOG_MAX_LENGTH)
                        .collect::<String>()
                )
                .into_owned()
            } else {
                kept_query.clone()
            };
            query_tab.sql_view.update(cx, |sql_view, cx| {
                sql_view.append_text(&blanco_ui::SqlViewMessage::SqlStatement(query_for_log), cx);
            });

            // Clone values for background task
            // A tab from a dashboard runs the query with the dashboard's
            // macros and variables written out, and keeps it as written.
            let query_clone = match query_tab.results_panel.read(cx).dashboard_link() {
                Some(link) => link.parameters().apply(&query, db_type.dialect()),
                None => query.clone(),
            };
            let db_service = DatabaseService::global(cx).clone();
            let database_name = query_tab.context.database_name.clone();
            let database_name_for_background = database_name.clone();

            // Optional per-query timeout (0 disables it). Enforced below by
            // racing the execution future against a timer so a runaway query
            // fails on its own instead of relying solely on manual cancel.
            let query_timeout = {
                let seconds = AppSettings::global(cx)
                    .settings
                    .database
                    .query_timeout_seconds;
                (seconds > 0).then(|| std::time::Duration::from_secs(seconds as u64))
            };

            // The background task drives the actual database call and reports
            // its result back via a oneshot channel. We keep its `Task` handle
            // in the tab's run so the user can cancel: dropping the task
            // cancels the in-flight future, which causes `tx` to be dropped
            // and the foreground task sees `rx.await` return `Err(Canceled)`.
            let defer_threshold = crate::results_panel::deferred_values::threshold(cx);
            let turn = db_type
                .dialect()
                .runs_one_statement_at_a_time()
                .then(|| connection_turn(connection_id, &database_name, cx));
            let (tx, rx) = futures::channel::oneshot::channel();
            let notices = database::query_notices::QueryNotices::default();
            let background_notices = notices.clone();
            let query_task = cx.background_spawn(async move {
                // Waiting for another tab's run is neither part of this one's
                // time nor of its timeout. The turn is passed on with the
                // result, which is looked up on the same connection.
                let turn = match turn {
                    Some(turn) => Some(turn.lock_arc().await),
                    None => None,
                };
                let start_time = std::time::Instant::now();
                let run = async |sql: &str| {
                    let execution_future = background_notices.capture(db_service.execute_script(
                        connection_id,
                        Some(&database_name_for_background),
                        sql,
                    ));
                    match query_timeout {
                        Some(timeout) => {
                            let deadline = async {
                                smol::Timer::after(timeout).await;
                                Err(anyhow::anyhow!(
                                    "{}",
                                    t!("editor.run.timeout", seconds = timeout.as_secs())
                                ))
                            };
                            smol::future::or(execution_future, deadline).await
                        }
                        None => execution_future.await,
                    }
                };

                // A plain read of one table can leave its large values on the
                // server, or need its hidden key named. Looking the table up
                // costs a catalog query, so it is only done for a query that
                // could qualify.
                let deferred_read = if db_type.dialect().rewrites_full_reads(defer_threshold)
                    && db_type.dialect().reads_one_table_in_full(&query_clone)
                    && let Ok(connection) = db_service
                        .get_or_create_connection_by_id(
                            connection_id,
                            Some(&database_name_for_background),
                        )
                        .await
                {
                    DeferredRead::resolve(&connection, db_type, &query_clone, defer_threshold).await
                } else {
                    None
                };
                let mut deferred_values = None;
                let execution_result = match &deferred_read {
                    Some(read) => match run(read.query()).await {
                        Ok(mut results) => {
                            if let [result] = results.as_mut_slice() {
                                deferred_values = Some(read.finish(result));
                            }
                            Ok(results)
                        }
                        // The rewrite must never be why a table does not
                        // open: read it as written instead.
                        Err(error) => {
                            tracing::warn!(
                                "Reading with deferred values failed, reading in full: {error:#}"
                            );
                            run(&query_clone).await
                        }
                    },
                    None => run(&query_clone).await,
                };

                let elapsed = start_time.elapsed();
                match &execution_result {
                    Ok(results) => tracing::debug!(
                        connection_id,
                        statements = results.len(),
                        duration_ms = elapsed.as_millis(),
                        "query execution finished"
                    ),
                    Err(error) => tracing::debug!(
                        connection_id,
                        duration_ms = elapsed.as_millis(),
                        %error,
                        "query execution failed"
                    ),
                }
                let _ = tx.send((execution_result, elapsed, deferred_values, turn));
            });

            // Spawn foreground task to handle the result and update UI
            let results_panel_clone = query_tab.results_panel.clone();
            let sql_view_clone = query_tab.sql_view.clone();
            let db_service = DatabaseService::global(cx).clone();
            let query_for_metadata = query;
            let completion_provider = query_tab.completion_provider.clone();

            // Static metadata captured for the query-history log. The dynamic
            // bits (duration, row counts, success/error) are filled in once the
            // result arrives.
            let history_db = AppDatabase::global(cx).clone();
            let history_query = kept_query;
            let history_connection_id = connection_id;
            let history_connection_name = query_tab.context.connection_name.clone();
            let history_database_name = database_name.clone();
            let history_max_items =
                AppSettings::global(cx).settings.database.max_history_items as i64;
            let virtual_keys_db = history_db.clone();
            let tab_schema_name = query_tab.context.schema_name.clone();

            let task = cx.spawn_in(window, async move |editor_panel_entity, window| {
                let activity = activity;
                let outcome = rx.await;
                let messages = notices.drain();
                if !messages.is_empty() {
                    window
                        .update(|_, cx| {
                            sql_view_clone.update(cx, |sql_view, cx| {
                                sql_view.append_text(
                                    &blanco_ui::SqlViewMessage::Comment(messages.join("\n")),
                                    cx,
                                );
                            });
                        })
                        .log_err();
                }
                let Ok((execution_result, query_duration, deferred_values, turn)) = outcome else {
                    // Background task was dropped (user clicked Abort).
                    window
                        .update(|window, cx| {
                            sql_view_clone.update(cx, |sql_view, cx| {
                                sql_view.append_text(
                                    &blanco_ui::SqlViewMessage::Comment(
                                        t!("editor.log.query_cancelled").into_owned(),
                                    ),
                                    cx,
                                );
                            });
                            editor_panel_entity
                                .update(cx, |editor_panel, cx| {
                                    editor_panel.finish_run(tab_id, false, cx);
                                    cx.emit(super::EditorPanelEvent::QueryRunEnded {
                                        tab: tab_id,
                                        outcome: Err(RUN_CANCELLED.to_string()),
                                    });
                                    cx.notify();
                                })
                                .ok();
                            let _ = window;
                        })
                        .log_err();
                    return;
                };

                // The branches below move `editor_panel_entity` into their UI
                // update closures; keep a handle for the post-match emit.
                let emit_handle = editor_panel_entity.clone();

                match execution_result {
                    Ok(mut results) => {
                        let duration_ms = query_duration.as_millis() as i64;
                        let duration_us = query_duration.as_micros() as i64;
                        // Each result carries what its driver measured around
                        // its own statement. The run's duration also covers
                        // connecting and the deferred read lookup.
                        let timing =
                            QueryTiming::sum(results.iter().filter_map(|result| result.timing));

                        let mut total_rows_affected: u64 = 0;
                        for result in results.iter_mut() {
                            result.query_text = Some(query_for_metadata.clone());
                            result.is_error = false;
                            result.connection_id = Some(connection_id);
                            total_rows_affected = total_rows_affected.saturating_add(
                                std::cmp::max(result.rows_affected, result.row_count() as u64),
                            );
                        }

                        // Resolve table metadata only when a single statement
                        // ran; merging FK/PK info across N statements would be
                        // ambiguous, and the typical "edit rows in the grid"
                        // flow targets single SELECTs anyway. Skipped entirely for
                        // non-SQL backends, which have no table/column catalog.
                        if db_type.supports_sql()
                            && results.len() == 1
                            && let Ok(connection) = db_service
                                .get_or_create_connection_by_id(connection_id, Some(&database_name))
                                .await
                        {
                            let result = &mut results[0];
                            let table_name = connection
                                .extract_table_name_from_query(&query_for_metadata, false)
                                .ok()
                                .flatten();
                            result.table_name = table_name.clone();

                            // Drivers learn the header from the first row, so a
                            // read that matched nothing arrives without columns;
                            // rebuild it so the grid can still add rows.
                            if result.rows.is_empty()
                                && result.columns.is_empty()
                                && blanco_core::write_guard::classify(db_type, &query_for_metadata)
                                    == StatementAccess::Read
                            {
                                match connection
                                    .describe_query_columns(
                                        &query_for_metadata,
                                        Some(&database_name),
                                    )
                                    .await
                                {
                                    Ok((columns, column_types)) => {
                                        result.columns = columns;
                                        result.column_types = column_types;
                                    }
                                    Err(error) => {
                                        tracing::warn!("Could not describe empty result: {error:#}");
                                    }
                                }
                            }

                            if let Some(table_name) = &table_name {
                                let (schema, table) =
                                    db_type.dialect().split_table_path(table_name);
                                if let Ok(mut columns) = connection
                                    .get_columns_for_table(&table, schema.as_deref())
                                    .await
                                {
                                    // An unqualified table is the tab's schema's,
                                    // which is where its virtual keys are kept.
                                    let keys = crate::virtual_keys::load(
                                        &virtual_keys_db,
                                        connection_id,
                                        &database_name,
                                        schema.as_deref().or(tab_schema_name.as_deref()),
                                    )
                                    .await;
                                    crate::virtual_keys::merge_into_columns(
                                        &mut columns,
                                        &table,
                                        &keys,
                                    );
                                    result.table_columns = Some(columns);
                                }
                            }
                        }

                        drop(turn);

                        // Invalidate completion cache after DDL statements
                        if db_type.supports_sql()
                            && is_ddl_query(&query_for_metadata)
                            && let Some(provider) = &completion_provider
                        {
                            provider.invalidate_cache();
                        }

                        let rows_affected = total_rows_affected;
                        let returned_row_count: i64 =
                            results.iter().map(|result| result.row_count() as i64).sum();

                        let duration = time_format::format_duration(duration_us);
                        activity.finish(ActivityResult::Ok(
                            if rows_affected == 1 {
                                t!("editor.activity.query_ok_one", duration = duration)
                            } else {
                                t!(
                                    "editor.activity.query_ok_other",
                                    rows = rows_affected,
                                    duration = duration
                                )
                            }
                            .into(),
                        ));

                        let large_result = results
                            .iter()
                            .map(|result| {
                                let cells = result.rows.len() * result.columns.len();
                                let bytes: usize = result
                                    .rows
                                    .iter()
                                    .flatten()
                                    .map(|cell| cell.as_ref().map_or(0, String::len))
                                    .sum();
                                (result.rows.len(), cells, bytes)
                            })
                            .find(|(rows, cells, bytes)| {
                                *rows >= LARGE_RESULT_ROWS
                                    || *cells >= LARGE_RESULT_CELLS
                                    || *bytes >= LARGE_RESULT_BYTES
                            });

                        // The final result set as the MCP bridge reports it,
                        // built before the results move into the grid. Capped
                        // rows keep this cheap on every run.
                        let mut run_outcome = results
                            .last()
                            .map(|result| {
                                crate::mcp::tools::result_to_json(
                                    result,
                                    crate::mcp::tools::DEFAULT_MAX_ROWS,
                                )
                            })
                            .unwrap_or(serde_json::Value::Null);
                        // Previews must not pass for values with an agent.
                        if deferred_values
                            .as_ref()
                            .is_some_and(|deferred| !deferred.is_empty())
                            && run_outcome.is_object()
                        {
                            run_outcome["partial_values"] = serde_json::json!(
                                "Large text and binary values were read as previews of their first 256 characters or bytes. Select the column by name to read a value in full."
                            );
                        }

                        window
                            .update(move |window, cx| {
                                // Update results panel
                                results_panel_clone.update(cx, |panel, cx| {
                                    panel.set_query_results(
                                        results,
                                        Some(connection_id),
                                        window,
                                        cx,
                                    );
                                    if let Some(deferred_values) = deferred_values {
                                        panel.set_deferred_values(deferred_values, cx);
                                    }
                                });

                                // Blanco loads whole results on purpose, so
                                // a heads-up is the user's cue to narrow the
                                // query rather than a limit imposed on them.
                                if let Some((rows, _, bytes)) = large_result {
                                    window.push_notification(
                                        (
                                            NotificationType::Warning,
                                            t!(
                                                "editor.large_result",
                                                rows = rows,
                                                megabytes = format!(
                                                    "{:.1}",
                                                    bytes as f64 / (1024.0 * 1024.0)
                                                )
                                            ),
                                        ),
                                        cx,
                                    );
                                }

                                // Log execution result to SQL log
                                sql_view_clone.update(cx, |sql_view, cx| {
                                    let timestamp = time_format::format_current_timestamp();
                                    let duration = time_format::format_duration(duration_us);
                                    let mut log_message = if rows_affected == 1 {
                                        t!(
                                            "editor.log.query_finished_one",
                                            timestamp = timestamp,
                                            duration = duration
                                        )
                                    } else {
                                        t!(
                                            "editor.log.query_finished_other",
                                            timestamp = timestamp,
                                            rows = rows_affected,
                                            duration = duration
                                        )
                                    }
                                    .into_owned();
                                    if let Some(timing) = &timing {
                                        log_message.push_str(&format!(
                                            " ({})",
                                            time_format::format_timing(timing)
                                        ));
                                    }
                                    sql_view.append_text(
                                        &blanco_ui::SqlViewMessage::Comment(log_message),
                                        cx,
                                    );
                                });

                                editor_panel_entity
                                    .update(cx, |editor_panel, cx| {
                                        editor_panel.finish_run(tab_id, true, cx);
                                        cx.emit(super::EditorPanelEvent::QueryRunEnded {
                                            tab: tab_id,
                                            outcome: Ok(run_outcome),
                                        });
                                        cx.notify();
                                    })
                                    .ok();
                            })
                            .log_err();

                        history_db
                            .record_query_history(&QueryHistoryData {
                                id: None,
                                query_text: history_query.clone(),
                                executed_at: chrono::Utc::now().timestamp(),
                                duration_ms: Some(duration_ms),
                                execution_us: timing
                                    .map(|timing| timing.execution.as_micros() as i64),
                                fetch_us: timing
                                    .and_then(|timing| timing.fetch)
                                    .map(|fetch| fetch.as_micros() as i64),
                                rows_affected: Some(rows_affected as i64),
                                row_count: Some(returned_row_count),
                                success: true,
                                error_message: None,
                                connection_id: Some(history_connection_id),
                                connection_name: Some(history_connection_name.clone()),
                                database_name: Some(history_database_name.clone()),
                            })
                            .await
                            .map_err(anyhow::Error::from)
                            .log_err();
                    }
                    Err(e) => {
                        drop(turn);
                        let weak_panel = editor_panel_entity.clone();
                        tracing::error!("Query execution failed: {e:#}");
                        let duration_ms = query_duration.as_millis() as i64;
                        let error_message = format!("{e:#}");

                        activity.finish(ActivityResult::Err(
                            t!("editor.activity.query_failed").into(),
                        ));

                        window
                            .update(|window, cx| {
                                // Log execution error to SQL log
                                sql_view_clone.update(cx, |sql_view, cx| {
                                    let log_message = t!(
                                        "editor.log.query_failed",
                                        error = error_message
                                    )
                                    .into_owned();
                                    sql_view.append_text(
                                        &blanco_ui::SqlViewMessage::Comment(log_message),
                                        cx,
                                    );
                                });

                                editor_panel_entity
                                    .update(cx, |editor_panel, cx| {
                                        editor_panel.finish_run(tab_id, false, cx);
                                        cx.emit(super::EditorPanelEvent::QueryRunEnded {
                                            tab: tab_id,
                                            outcome: Err(error_message.clone()),
                                        });
                                        cx.notify();
                                    })
                                    .ok();

                                // An agent reads its own errors, and the tab
                                // is marked, so a run the user did not start
                                // only interrupts them in front of it.
                                let in_front = weak_panel
                                    .read_with(cx, |panel, _| {
                                        panel.run_tab_id(panel.active_tab_ix) == Some(tab_id)
                                    })
                                    .unwrap_or(false);
                                if origin == RunOrigin::User || in_front {
                                    window.push_notification(
                                        (
                                            NotificationType::Error,
                                            SharedString::from(error_message.clone()),
                                        ),
                                        cx,
                                    );
                                }
                            })
                            .log_err();

                        history_db
                            .record_query_history(&QueryHistoryData {
                                id: None,
                                query_text: history_query.clone(),
                                executed_at: chrono::Utc::now().timestamp(),
                                duration_ms: Some(duration_ms),
                                execution_us: None,
                                fetch_us: None,
                                rows_affected: None,
                                row_count: None,
                                success: false,
                                error_message: Some(error_message),
                                connection_id: Some(history_connection_id),
                                connection_name: Some(history_connection_name.clone()),
                                database_name: Some(history_database_name.clone()),
                            })
                            .await
                            .map_err(anyhow::Error::from)
                            .log_err();
                    }
                }

                history_db
                    .prune_query_history(history_max_items)
                    .await
                    .map_err(anyhow::Error::from)
                    .log_err();

                // Let observers (e.g. the history panel) refresh now that a new
                // entry has been written.
                window
                    .update(|_window, cx| {
                        emit_handle
                            .update(cx, |_editor_panel, cx| {
                                cx.emit(super::EditorPanelEvent::QueryRecorded);
                            })
                            .ok();
                    })
                    .log_err();
            });
            self.start_run(
                tab_id,
                TabRunState {
                    task,
                    abort: RunAbort::Query(Some(query_task)),
                },
                cx,
            );
        }
    }

    /// Show parameter input modal and execute query with substituted values
    fn show_parameter_modal(
        &mut self,
        tab: EntityId,
        statement: StatementToRun,
        origin: RunOrigin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The form asks about this tab's statement, which the user has to see.
        if let Some(index) = self.run_tab_index(tab)
            && index != self.active_tab_ix
        {
            self.set_active_tab(index, window, cx);
        }
        let initial_values = self
            .query_tab_by_id(tab)
            .map(|query_tab| query_tab.last_parameter_values.clone())
            .unwrap_or_default();
        let param_form = cx.new(|cx| {
            ParameterForm::new(
                statement.query,
                statement.parameters,
                &initial_values,
                window,
                cx,
            )
        });

        let weak_editor_panel = cx.entity().downgrade();
        let submitted = Rc::new(Cell::new(false));
        window.open_dialog(cx, move |modal, _, _| {
            let submitted_on_ok = submitted.clone();
            let submitted_on_close = submitted.clone();
            let weak_on_close = weak_editor_panel.clone();
            modal
                .title(t!("editor.parameters.title"))
                .w(px(500.))
                .child(param_form.clone())
                .footer(
                    DialogFooter::new()
                        .child(Button::new("clear").label(t!("editor.parameters.clear")).ghost().on_click({
                            let param_form = param_form.clone();
                            let weak_editor_panel = weak_editor_panel.clone();
                            move |_, window, cx| {
                                param_form.update(cx, |form, cx| form.clear(window, cx));
                                weak_editor_panel
                                    .update(cx, |editor_panel, _| {
                                        if let Some(query_tab) = editor_panel.query_tab_by_id_mut(tab)
                                        {
                                            query_tab.last_parameter_values.clear();
                                        }
                                    })
                                    .log_err();
                            }
                        }))
                        .child(
                            DialogClose::new()
                                .child(Button::new("cancel").label(t!("editor.cancel")).outline()),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("ok").primary().label(t!("editor.parameters.run")),
                            ),
                        ),

                )
                .on_ok({
                    let param_form = param_form.clone();
                    let weak_editor_panel = weak_editor_panel.clone();
                    move |_event, window, cx| {
                        submitted_on_ok.set(true);
                        let substituted_query = param_form.read(cx).get_substituted_query(cx);
                        let entered_values = param_form.read(cx).current_values(cx);
                        // Close this dialog before running: `execute_query` may
                        // open the PROD confirmation, and returning `true` here
                        // would then pop that dialog off the stack instead of
                        // this one, leaving the parameter form stuck open.
                        window.close_dialog(cx);
                        weak_editor_panel
                            .update(cx, |editor_panel, cx| {
                                if let Some(query_tab) = editor_panel.query_tab_by_id_mut(tab)
                                {
                                    query_tab.last_parameter_values = entered_values;
                                }
                                match origin {
                                    RunOrigin::User => editor_panel.execute_query(
                                        tab,
                                        substituted_query,
                                        window,
                                        cx,
                                    ),
                                    RunOrigin::Agent => editor_panel.execute_query_unchecked(
                                        tab,
                                        substituted_query,
                                        origin,
                                        window,
                                        cx,
                                    ),
                                }
                            })
                            .ok();
                        false
                    }
                })
                .on_close(move |_, _, cx| {
                    if submitted_on_close.get() {
                        return;
                    }
                    weak_on_close
                        .update(cx, |_, cx| {
                            cx.emit(super::EditorPanelEvent::QueryRunEnded {
                                tab,
                                outcome: Err(
                                    "The statement has bind parameters and the user cancelled the parameter form."
                                        .to_string(),
                                ),
                            });
                        })
                        .log_err();
                })
        });
    }
}

fn is_ddl_query(query: &str) -> bool {
    let trimmed = query.trim();
    let first_word = trimmed
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_uppercase();
    matches!(
        first_word.as_str(),
        "CREATE" | "DROP" | "ALTER" | "TRUNCATE"
    )
}
