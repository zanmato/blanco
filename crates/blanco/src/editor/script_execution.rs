//! Running JavaScript script tabs and reporting their output back to the UI.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use blanco_core::QueryResult;
use blanco_ui::SqlViewMessage;
use gpui::{App, AppContext as _, Context, Entity, EntityId, SharedString, Window};
use gpui_component::{RopeExt, WindowExt as _, notification::NotificationType};

use crate::result_ext::ResultExt;
use crate::status_bar::{ActivityReporter, ActivityResult};
use crate::time_format;
use database::{DatabaseService, DatabaseServiceTrait};
use gpui_component::input::EditorState;
use scripting::lint::Problem;
use scripting::{ConsoleLevel, ScriptEvent};

use super::query_execution::{RunAbort, TabRunState};
use super::{EditorPanel, LINT_DEBOUNCE_MS, TabType};

impl EditorPanel {
    /// Run the script tab `tab`: the selection when there is one, otherwise
    /// the whole buffer.
    pub(super) fn execute_script_tab(
        &mut self,
        tab: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_index) = self.run_tab_index(tab) else {
            return;
        };
        let run_timestamp = chrono::Utc::now().timestamp();
        if let Some(TabType::Script(script_tab)) = self.tabs.get_mut(tab_index) {
            script_tab.last_run_at = Some(run_timestamp);
        }
        let Some(TabType::Script(script_tab)) = self.tabs.get(tab_index) else {
            return;
        };

        let editor = script_tab.editor.read(cx);
        let selected_text = editor.selected_text().to_string();
        let source = if selected_text.trim().is_empty() {
            editor.text().to_string()
        } else {
            selected_text
        };

        if source.trim().is_empty() {
            window.push_notification((NotificationType::Error, t!("editor.script.no_script")), cx);
            return;
        }

        // A script owns an OS thread and can't be cancelled by dropping a task,
        // so refuse to start a second one for the same tab.
        if self.is_running(tab) {
            window.push_notification(
                (
                    NotificationType::Warning,
                    t!("editor.script.already_running"),
                ),
                cx,
            );
            return;
        }

        let connection_id = script_tab.context.connection_id;
        let database_name = script_tab.context.database_name.clone();
        let results_panel = script_tab.results_panel.clone();
        let log_view = script_tab.log_view.clone();
        let editor_entity = script_tab.editor.clone();

        let activity_label = script_tab.context.connection_name.clone();
        let activity = ActivityReporter::global(cx).begin(t!(
            "editor.activity.running_script",
            connection = activity_label
        ));

        // Save the tab with its run time, through the autosave path so a new
        // tab's row is inserted exactly once.
        self.save_tab_for_editor(editor_entity.entity_id(), cx);

        log_view.update(cx, |log, cx| {
            log.append_text(
                &SqlViewMessage::Comment(t!("editor.script.running").into_owned()),
                cx,
            );
        });

        let db_service: Arc<dyn DatabaseServiceTrait> =
            Arc::new(DatabaseService::global(cx).clone());
        // Scripts have no per-query timeout: the whole point is long,
        // sequential work. The optional wall-clock budget and Stop are the ways
        // out.
        let script_timeout_seconds = crate::app_settings::AppSettings::global(cx)
            .settings
            .database
            .script_timeout_seconds;
        let timeout = (script_timeout_seconds > 0)
            .then(|| std::time::Duration::from_secs(u64::from(script_timeout_seconds)));
        let job = scripting::spawn_script(
            source,
            db_service,
            connection_id,
            database_name,
            gpui_tokio::Tokio::handle(cx),
            timeout,
        );
        let cancel = job.cancel.clone();

        let events = job.events;
        let start_time = std::time::Instant::now();

        let task = cx.spawn_in(window, async move |editor_panel_entity, window| {
            let activity = activity;
            let mut displayed: Vec<QueryResult> = Vec::new();
            let mut outcome: Result<(), String> = Ok(());

            while let Ok(event) = events.recv().await {
                match event {
                    ScriptEvent::Console { level, text } => {
                        let line = match level {
                            ConsoleLevel::Log => text,
                            ConsoleLevel::Warn => format!("[warn] {text}"),
                            ConsoleLevel::Error => format!("[error] {text}"),
                        };
                        window
                            .update(|_window, cx| {
                                log_view.update(cx, |log, cx| {
                                    log.append_text(&SqlViewMessage::Comment(line), cx);
                                });
                            })
                            .log_err();
                    }
                    ScriptEvent::Display(result) => {
                        let mut result = *result;
                        result.connection_id = Some(connection_id);
                        displayed.push(result);
                        let results = displayed.clone();
                        window
                            .update(|window, cx| {
                                results_panel.update(cx, |panel, cx| {
                                    panel.set_query_results(
                                        results,
                                        Some(connection_id),
                                        window,
                                        cx,
                                    );
                                });
                            })
                            .log_err();
                    }
                    ScriptEvent::Finished(result) => {
                        outcome = result;
                        break;
                    }
                }
            }

            let duration_us = start_time.elapsed().as_micros() as i64;
            let elapsed = time_format::format_duration(duration_us);

            match &outcome {
                Ok(()) => activity.finish(ActivityResult::Ok(
                    t!("editor.activity.script_ok", duration = elapsed).into(),
                )),
                Err(message) if message == scripting::CANCELLED_MESSAGE => activity.finish(
                    ActivityResult::Err(t!("editor.activity.script_cancelled").into()),
                ),
                Err(message) if message.starts_with(scripting::TIMED_OUT_PREFIX) => activity
                    .finish(ActivityResult::Err(
                        t!("editor.activity.script_timed_out").into(),
                    )),
                Err(_) => activity.finish(ActivityResult::Err(
                    t!("editor.activity.script_failed").into(),
                )),
            }

            window
                .update(|window, cx| {
                    let summary = match &outcome {
                        Ok(()) => t!(
                            "editor.script.finished",
                            timestamp = time_format::format_current_timestamp(),
                            duration = elapsed
                        )
                        .into_owned(),
                        Err(message) => t!("editor.script.failed", error = message).into_owned(),
                    };
                    log_view.update(cx, |log, cx| {
                        log.append_text(&SqlViewMessage::Comment(summary), cx);
                    });

                    if let Err(message) = &outcome
                        && message != scripting::CANCELLED_MESSAGE
                    {
                        window.push_notification(
                            (NotificationType::Error, SharedString::from(message.clone())),
                            cx,
                        );
                    }

                    // A compile error never reaches the tree-sitter linter's
                    // notion of "valid enough"; surface the engine's own line
                    // number in the gutter too.
                    let engine_diagnostic = match &outcome {
                        Err(message) if message != scripting::CANCELLED_MESSAGE => {
                            scripting::error_source_line(message)
                                .map(|line| (line, first_line(message)))
                        }
                        _ => None,
                    };
                    let lint = editor_panel_entity
                        .read_with(cx, |editor_panel, _| editor_panel.linting_enabled)
                        .unwrap_or(false);
                    show_script_diagnostics(editor_entity.clone(), lint, engine_diagnostic, cx);

                    editor_panel_entity
                        .update(cx, |editor_panel, cx| {
                            editor_panel.finish_run(tab, outcome.is_ok(), cx);
                        })
                        .ok();
                })
                .log_err();
        });
        self.start_run(
            tab,
            TabRunState {
                task,
                abort: RunAbort::Script(cancel),
            },
            cx,
        );
    }

    /// Ask the active tab's script to stop. Unlike a query, the foreground drain
    /// task must keep running: it is what observes the script's terminal event
    /// and clears the loading state.
    pub fn cancel_running_script(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = self.run_tab_id(self.active_tab_ix)
            && let Some(TabRunState {
                abort: RunAbort::Script(cancel),
                ..
            }) = self.runs.get(&tab)
        {
            cancel.store(true, Ordering::Relaxed);
            cx.notify();
        }
    }

    /// Debounced syntax check of the active script tab.
    pub(super) fn lint_current_script_debounced(&mut self, cx: &mut Context<Self>) {
        self._lint_debounce_task = cx.spawn(async move |entity_handle, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(LINT_DEBOUNCE_MS))
                .await;

            entity_handle
                .update(cx, |this, cx| {
                    this.lint_current_script(cx);
                })
                .log_err();
        });
    }

    /// Lint the active script tab and show what it finds.
    pub(super) fn lint_current_script(&mut self, cx: &mut Context<Self>) {
        let Some(TabType::Script(script_tab)) = self.tabs.get(self.active_tab_ix) else {
            return;
        };
        show_script_diagnostics(script_tab.editor.clone(), true, None, cx);
    }
}

/// Lint the script in `editor` on a background thread, when `lint` is on,
/// and show what it finds with `engine_error` (the line and message of a
/// failed run) beside it. A result for text that changed meanwhile is
/// dropped, since the edit lints again.
fn show_script_diagnostics(
    editor: Entity<EditorState>,
    lint: bool,
    engine_error: Option<(u32, String)>,
    cx: &mut App,
) {
    let source = editor.read(cx).text().to_string();
    let found = cx.background_spawn({
        let source = source.clone();
        async move {
            if lint {
                scripting::lint::lint_script(&source)
            } else {
                Vec::new()
            }
        }
    });
    cx.spawn(async move |cx| {
        let found = found.await;
        editor.update(cx, |state, cx| {
            use gpui_component::highlighter::Diagnostic;
            use lsp_types::DiagnosticSeverity;

            let text = state.text().clone();
            if text != source {
                return;
            }
            let mut diagnostics: Vec<Diagnostic> = found
                .into_iter()
                .map(|diagnostic| {
                    let range = text.offset_to_position(diagnostic.range.start)
                        ..text.offset_to_position(diagnostic.range.end);
                    let severity = if diagnostic.problem.is_error() {
                        DiagnosticSeverity::ERROR
                    } else {
                        DiagnosticSeverity::WARNING
                    };
                    Diagnostic::new(range, problem_message(&diagnostic.problem))
                        .with_severity(severity)
                })
                .collect();
            if let Some((line, message)) = engine_error {
                // QuickJS reports lines 1-based and gives no column, so
                // mark the whole line.
                let line = line.saturating_sub(1);
                let start = lsp_types::Position::new(line, 0);
                let end = lsp_types::Position::new(line, u32::MAX);
                diagnostics.push(
                    Diagnostic::new(start..end, message).with_severity(DiagnosticSeverity::ERROR),
                );
            }
            if let Some(set) = state.diagnostics_mut() {
                set.clear();
                set.extend(diagnostics);
            }
            cx.notify();
        });
    })
    .detach();
}

/// What a lint problem says. oxc's own messages pass through untranslated,
/// like a server's.
fn problem_message(problem: &Problem) -> String {
    match problem {
        Problem::Error(message) | Problem::Warning(message) => message.clone(),
        Problem::Undefined(name) => t!("editor.script.undefined_name", name = name).into_owned(),
        Problem::UnknownMember { object, member } => t!(
            "editor.script.unknown_member",
            object = object,
            member = member
        )
        .into_owned(),
    }
}

fn first_line(message: &str) -> String {
    message.lines().next().unwrap_or(message).to_string()
}
