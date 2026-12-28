use blanco_ui::{IconName as BlancoIcon, SqlView, SqlViewMessage};
use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;

use crate::mcp::McpService;
use crate::mcp::bridge::{
    ConfirmReply, ConnectionAnswer, ConnectionConsent, McpRequest, Refusal, Reply as McpReply,
    TabSelector, WriteAnswer, WriteConfirmation, send_reply,
};
use gpui::{
    Action, App, AppContext, Context, Entity, ExternalPaths, FocusHandle, Focusable,
    InteractiveElement, IntoElement, Menu, MenuItem, ParentElement, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, Task, Window, actions, div,
    prelude::FluentBuilder, px, svg,
};
use gpui_component::{
    ActiveTheme, Disableable as _, Icon, IconName, Selectable as _, Sizable as _, TitleBar,
    WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::{DialogAction, DialogClose, DialogFooter},
    global_state::GlobalState,
    h_flex,
    input::{Textarea, TextareaState},
    kbd::Kbd,
    menu::AppMenuBar,
    notification::NotificationType,
    resizable::{ResizablePanel, ResizableState, h_resizable, resizable_panel, v_resizable},
    spinner::Spinner,
    status_bar::StatusBar,
    v_flex,
};
use serde::Deserialize;
use smol::channel;
use tracing::{debug, error, info};

use crate::editor::RUN_CANCELLED;
use crate::terminal_panel::TerminalPanel;
use crate::{
    app_settings::AppSettings,
    command_palette::{CommandPalette, PaletteMode},
    connection_credentials,
    connection_modal::NewConnectionModal,
    connections::{ConnectionsPanel, ConnectionsPanelEvent},
    database_file,
    editor::{
        CloseScope, EditorPanel, EditorPanelEvent, KeywordCase, ObjectDdlParams, TabCreationParams,
        TableStructureParams, open_tabs::OpenTabsPanel,
    },
    history_panel::{HistoryPanel, HistoryPanelEvent},
    result_ext::ResultExt,
    snippets_panel::{RefreshSnippets, RenameSnippet, SnippetsPanel, SnippetsPanelEvent},
    status_bar::{ActivityReporter, StatusBarState, StatusKind},
};
use app_database::{AppDatabase, ConnectionData};
use blanco_core::{ConnectionContext, ExplainMode};

actions!(
    blanco_app,
    [
        Quit,
        CheckForUpdates,
        NewWindow,
        CloseWindow,
        MoveTabToNewWindow,
        OpenThemesFolder,
        OpenConnection,
        OpenSettings,
        OpenTerminal,
        OpenNewConnectionModal,
        ImportConnections,
        ExportConnections,
        OpenDatabaseFile,
        NewSqliteDatabase,
        NewDuckdbDatabase,
        NewSnippet,
        CommitChanges,
        RollbackChanges,
        CopyAsCSV,
        CopyAsTSV,
        CopyAsJSON,
        CopyAsSQL,
        CopyAsVALUES,
        CopyAsMarkdown,
        CopyAsHTML,
        CopySelection,
        ExportData,
        ExportAsCSV,
        ExportAsTSV,
        ExportAsJSON,
        ExportAsSQL,
        ExportAsMarkdown,
        ExportAsHTML,
        ToggleFilterBar,
        SaveTab,
        SaveTabAs,
        ReopenClosedTab,
        OpenReferencedRow,
        ClearSelection,
        ToggleRenderWhitespace,
        ToggleWordWrap,
        IncreaseEditorFontSize,
        DecreaseEditorFontSize,
        ResetEditorFontSize,
        RunQuery,
        ExplainQuery,
        ExplainAnalyzeQuery,
        ToggleCommandPalette,
        GoToTable,
        CloseActiveTab,
        CloseOtherTabs,
        CloseTabsToTheLeft,
        CloseTabsToTheRight,
        CloseAllTabs,
        NewQueryTab,
        ActivateNextTab,
        ActivatePreviousTab,
        ToggleResults,
        CancelQuery,
        ImportTableData,
        ExportTableData,
        RefreshConnections,
        StartCellEdit,
        EditNextCell,
        EditPrevCell,
        ToggleCellExpression,
        ClearCompareSelection,
        NewDashboard,
        UpdateDashboardPanel,
        ToggleRowDetail,
        ToggleFocusEditorResults,
        RowDetailNextRow,
        RowDetailPreviousRow,
    ]
);

/// Show a dashboard.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct OpenDashboard {
    pub dashboard_id: i64,
}

/// Add the active query tab's result to a dashboard as a panel, or to a new
/// dashboard for `None`.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct AddToDashboard {
    pub dashboard_id: Option<i64>,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct ConnectToConnection {
    pub connection_id: i64,
}

/// Bring an editor tab to the front by its position in the tab strip.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct ActivateEditorTab {
    pub index: usize,
}

/// Switch to a theme registered in the `ThemeRegistry` by name.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct SwitchTheme {
    pub name: String,
}

#[derive(Action, Clone, PartialEq, Eq, Deserialize)]
#[action(namespace = blanco_app, no_json)]
pub struct ToggleSidebar;

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct NewQuery {
    pub connection_id: i64,
    pub database_name: String,
    pub schema_name: Option<String>,
    pub table_name: Option<String>,
    pub content: Option<String>,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct CopyAsFormat {
    pub format: String,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct AddRow;

/// Copy the values of one result column: one per line, or as an IN list.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct CopyColumnValues {
    pub column: usize,
    /// Each value once.
    pub distinct: bool,
    /// `('a', 'b')` instead of one value per line.
    pub as_in_list: bool,
    /// Only the selected rows when several are selected, else every row.
    pub selected_only: bool,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct DuplicateRow {
    pub row: usize,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct DeleteRow {
    pub row: usize,
}

/// Hide a result column, by its position in the grid.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct HideResultColumn {
    pub col: usize,
}

/// Pin a result column to the left edge, or unpin it.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct PinResultColumn {
    pub col: usize,
    pub pinned: bool,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct SetCellNull {
    pub row: usize,
    pub col: usize,
}

/// Copy a result cell's value, fetching it first when the grid holds only
/// a preview of it.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct CopyCellValue {
    pub row: usize,
    pub col: usize,
}

/// Filter the result's table on the server by a cell's value.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct FilterByCellValue {
    pub row: usize,
    pub col: usize,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct SetCellDefault {
    pub row: usize,
    pub col: usize,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct SelectCellForCompare {
    pub row: usize,
    pub col: usize,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct CompareCellWithSelected {
    pub row: usize,
    pub col: usize,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct SelectRowForCompare {
    pub row: usize,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct CompareRowWithSelected {
    pub row: usize,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct EditCellInPopover {
    pub row: usize,
    pub col: usize,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct OpenSnippetEditor {
    pub snippet_id: Option<i64>,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct RenameTab {
    pub tab_index: usize,
    pub new_name: String,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct ExecuteSubstitutedQuery {
    pub query: String,
    pub connection_id: i64,
    pub database_name: String,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct CreateNewQueryTab {
    pub context: ConnectionContext,
    pub table_name: Option<String>,
    /// When set, the new tab immediately inspects `table_name` as a key (used by
    /// the "Inspect Key" action on key/value backends). Plain "New Query" leaves
    /// this false and just opens an editor tab.
    pub inspect_key: bool,
}

/// Open `sql` in a new query tab on a connection and run it, as following a
/// foreign key to the row it references does.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct ShowQueryInNewTab {
    pub connection_id: i64,
    pub database_name: String,
    pub schema_name: Option<String>,
    pub title: String,
    pub sql: String,
}

/// Open a JavaScript script tab on a connection. Scripts are connection-scoped
/// rather than object-scoped, so there is no table to scaffold from.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct CreateNewScriptTab {
    pub context: ConnectionContext,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct OpenObjectDdl {
    pub kind: blanco_core::ObjectKind,
    pub context: ConnectionContext,
    pub object_name: String,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct OpenTableStructure {
    pub context: ConnectionContext,
    pub table_name: String,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct OpenSchemaGraph {
    pub context: ConnectionContext,
}

/// Design a new table in the database and schema of `context`.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct NewTable {
    pub context: ConnectionContext,
}

/// Open the sessions and running queries of the server behind `context`.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct OpenProcessList {
    pub context: ConnectionContext,
}

/// Open a terminal whose agents reach only one connection.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct OpenConnectionTerminal {
    pub connection_id: i64,
    pub connection_name: String,
}

/// Open `.sql` files in query tabs on a database.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct OpenSqlFile {
    pub context: ConnectionContext,
}

/// Run a `.sql` file on a database, statement by statement, without opening
/// it in an editor.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct RunSqlFile {
    pub context: ConnectionContext,
}

/// Back up a database with the native dump tool.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct BackupDatabase {
    pub context: ConnectionContext,
}

/// Restore a dump into a database with the native client tools.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct RestoreDatabase {
    pub context: ConnectionContext,
}

/// Reload one connection's subtree in the sidebar, e.g. after DDL ran from a
/// structure tab.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct RefreshConnectionTree {
    pub connection_id: i64,
}

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct EditConnection {
    pub connection_id: i64,
}

// Action for formatting the current SQL query
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct FormatQuery;

#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct ToggleLineComment;

/// Upper case the keywords of the selection, or of the statement at the
/// cursor, leaving names, literals and comments as they are.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct UpperCaseKeywords;

/// Lower case the keywords of the selection, or of the statement at the
/// cursor, leaving names, literals and comments as they are.
#[derive(Action, Clone, PartialEq, Eq)]
#[action(namespace = blanco_app, no_json)]
pub struct LowerCaseKeywords;

/// Corner radius of the sidebar and editor cards. Deliberately separate from
/// `theme.radius`, which stays smaller for the controls inside the cards.
pub(crate) const PANEL_RADIUS: gpui::Pixels = px(8.);

/// Gap between the cards and the window edges. Half of it is applied as padding
/// on each side of the split so the two cards end up `PANEL_GAP` apart.
pub(crate) const PANEL_GAP: gpui::Pixels = px(6.);

/// Width of the icon rail on the left edge of the sidebar card. It is the
/// only part of the sidebar that stays visible while collapsed.
pub(crate) const SIDEBAR_RAIL_WIDTH: gpui::Pixels = px(42.);

/// Which view is active in the sidebar, selected from the icon rail.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SidebarTab {
    Connections,
    Snippets,
    History,
    OpenTabs,
    Dashboards,
}

impl SidebarTab {
    /// Rail order, top to bottom.
    const ALL: [SidebarTab; 5] = [
        Self::Connections,
        Self::OpenTabs,
        Self::Dashboards,
        Self::Snippets,
        Self::History,
    ];

    fn label(self) -> SharedString {
        match self {
            Self::Connections => t!("shell.sidebar.connections"),
            Self::Snippets => t!("shell.sidebar.snippets"),
            Self::History => t!("shell.sidebar.history"),
            Self::OpenTabs => t!("shell.sidebar.open_tabs"),
            Self::Dashboards => t!("shell.sidebar.dashboards"),
        }
        .into()
    }

    fn icon(self) -> BlancoIcon {
        match self {
            Self::Connections => BlancoIcon::Database,
            Self::Snippets => BlancoIcon::Braces,
            Self::History => BlancoIcon::History,
            Self::OpenTabs => BlancoIcon::Files,
            Self::Dashboards => BlancoIcon::LayoutDashboard,
        }
    }
}

/// An MCP request waiting for the user, with the channel its tool call
/// awaits.
pub(crate) enum QueuedConfirmation {
    Write(WriteConfirmation, channel::Sender<WriteAnswer>),
    Connection(ConnectionConsent, channel::Sender<ConnectionAnswer>),
}

/// One tag for every write confirmation, so a burst of requests keeps a single
/// notification instead of stacking one per statement.
pub(crate) const MCP_CONFIRMATION_NOTIFICATION_TAG: &str = "mcp-write-confirmation";

pub struct BlancoApp {
    focus_handle: FocusHandle,
    sidebar: Entity<ConnectionsPanel>,
    snippets_panel: Entity<SnippetsPanel>,
    history_panel: Entity<HistoryPanel>,
    open_tabs_panel: Entity<OpenTabsPanel>,
    dashboards_panel: Entity<crate::dashboards_panel::DashboardsPanel>,
    editor_panel: Entity<EditorPanel>,
    terminal_panel: Entity<TerminalPanel>,
    /// Split between the editor and the terminals under it.
    terminal_resize_state: Entity<ResizableState>,
    /// The right sidebar showing the active query tab's selected row.
    row_detail: Entity<crate::results_panel::RowDetailPanel>,
    /// The object last selected in the sidebar for the active tab, so the
    /// sidebar is only moved when the active tab shows something else.
    revealed_target: Option<crate::connections::RevealTarget>,
    command_palette: Entity<CommandPalette>,
    sidebar_collapsed: bool,
    sidebar_tab: SidebarTab,
    /// `None` on macOS, where the menus live in the system menu bar.
    app_menu_bar: Option<Entity<AppMenuBar>>,
    main_resize_state: Entity<ResizableState>,
    status_bar: Entity<StatusBarState>,
    _subscriptions: Vec<Subscription>,
    /// The window's row in the app database's `windows` table.
    window_id: i64,
    /// Set once the user agreed to lose unsaved file changes by closing the
    /// window, so the close that follows is not asked about again.
    close_confirmed: bool,
    _save_window_bounds_task: Task<()>,
    _save_editor_font_size_task: Task<()>,
    /// `run_tab` callers waiting for their query tab's run to end, matched to
    /// `EditorPanelEvent::QueryRunEnded` by tab in arrival order.
    mcp_run_replies: VecDeque<(gpui::EntityId, McpReply<serde_json::Value>)>,
    /// Write confirmations waiting for their turn; see
    /// `spawn_mcp_confirmation_queue`.
    mcp_confirmations: channel::Sender<QueuedConfirmation>,
    _mcp_confirmation_task: Task<()>,
}

impl BlancoApp {
    /// The app shown in the window stored as `saved`, with its saved tabs.
    pub fn new(
        saved: &app_database::WindowData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let status_bar = StatusBarState::shared(cx);
        let (mcp_confirmations, mcp_confirmation_task) =
            Self::spawn_mcp_confirmation_queue(window, cx);

        let sidebar = cx.new(|cx| ConnectionsPanel::new(window, cx));
        let snippets_panel = cx.new(|cx| SnippetsPanel::new(window, cx));
        let history_panel = cx.new(|cx| HistoryPanel::new(window, cx));
        let main_resize_state = cx.new(|_| ResizableState::default());

        let saved_tabs = Self::load_saved_tabs(saved.id, cx);
        let editor_panel = cx.new(|cx| {
            EditorPanel::new_with_saved_tabs(window, cx, saved.id, saved.active_tab_id, saved_tabs)
        });
        let saved_dashboards = Self::load_saved_dashboards(saved.id, cx);
        if !saved_dashboards.is_empty() {
            editor_panel.update(cx, |panel, cx| {
                panel.restore_dashboard_tabs(saved_dashboards, window, cx)
            });
        }
        let open_tabs_panel = cx.new(|cx| OpenTabsPanel::new(editor_panel.clone(), cx));
        let terminal_panel = cx.new(|_| TerminalPanel::new(editor_panel.clone()));
        let row_detail = cx.new(|_| crate::results_panel::RowDetailPanel::new(&editor_panel));
        let dashboards_panel = cx.new(|cx| {
            crate::dashboards_panel::DashboardsPanel::new(editor_panel.clone(), window, cx)
        });
        let command_palette = cx.new(|cx| {
            CommandPalette::new(sidebar.downgrade(), editor_panel.downgrade(), window, cx)
        });
        let app_menu_bar = (!cfg!(target_os = "macos")).then(|| AppMenuBar::new(cx));

        let mut subscriptions = Self::wire_subscriptions(
            &sidebar,
            &snippets_panel,
            &history_panel,
            &editor_panel,
            &status_bar,
            window,
            cx,
        );
        subscriptions.push(Self::wire_window_activation(saved.id, window, cx));
        subscriptions.push(cx.observe(&terminal_panel, |_, _, cx| cx.notify()));
        subscriptions.push(cx.observe_global::<crate::mcp::McpService>(|_, cx| cx.notify()));
        // The row detail sidebar opens and closes from its own buttons too.
        subscriptions.push(cx.observe(&row_detail, |_, _, cx| cx.notify()));
        // The app menu bar copies the menus when it is made, so it takes
        // them again in the new language.
        subscriptions.push(
            cx.observe_global::<crate::i18n::Locale>(|this: &mut Self, cx| {
                if let Some(app_menu_bar) = &this.app_menu_bar {
                    app_menu_bar.update(cx, |app_menu_bar, cx| app_menu_bar.reload(cx));
                }
            }),
        );
        // Every window shows the title bar button, one of them the dialog.
        subscriptions.extend(app_update::attach(window, cx));

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        window.defer(cx, crate::custom_themes::show_theme_warnings);

        Self {
            focus_handle,
            sidebar,
            snippets_panel,
            history_panel,
            open_tabs_panel,
            dashboards_panel,
            editor_panel,
            terminal_panel,
            terminal_resize_state: cx.new(|_| ResizableState::default()),
            row_detail,
            revealed_target: None,
            command_palette,
            sidebar_collapsed: false,
            sidebar_tab: SidebarTab::Connections,
            app_menu_bar,
            main_resize_state,
            status_bar,
            _subscriptions: subscriptions,
            window_id: saved.id,
            close_confirmed: false,
            _save_window_bounds_task: Task::ready(()),
            _save_editor_font_size_task: Task::ready(()),
            mcp_run_replies: VecDeque::new(),
            mcp_confirmations,
            _mcp_confirmation_task: mcp_confirmation_task,
        }
    }

    /// Track the window coming to the front, for requests that name no
    /// window and for the order windows reopen in. A pending write
    /// confirmation's or finished backup's system notification goes away once
    /// a window is in front by any route.
    fn wire_window_activation(
        window_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.observe_window_activation(window, move |_, window, cx| {
            if window.is_window_active() {
                crate::windows::note_activated(window_id, cx);
                cx.dismiss_system_notification(MCP_CONFIRMATION_NOTIFICATION_TAG)
                    .detach();
                cx.dismiss_system_notification(crate::backup::NOTIFICATION_TAG)
                    .detach();
            }
        })
    }

    /// Show MCP write confirmations one at a time. Agents running in parallel
    /// can ask at once, and stacking their dialogs would put a newer statement
    /// under the pointer just as the user clicks Run on the one they read.
    fn spawn_mcp_confirmation_queue(
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (channel::Sender<QueuedConfirmation>, Task<()>) {
        let (sender, receiver) = channel::unbounded::<QueuedConfirmation>();
        let task = cx.spawn_in(window, async move |weak_app, cx| {
            while let Ok(queued) = receiver.recv().await {
                let waiting = receiver.clone();
                let shown = match queued {
                    QueuedConfirmation::Write(confirmation, reply) => {
                        ask_user(
                            &weak_app,
                            cx,
                            reply,
                            move |app, answer, abandoned, window, cx| {
                                app.show_mcp_write_confirmation(
                                    confirmation,
                                    answer,
                                    waiting,
                                    abandoned,
                                    window,
                                    cx,
                                );
                            },
                        )
                        .await
                    }
                    QueuedConfirmation::Connection(consent, reply) => {
                        ask_user(
                            &weak_app,
                            cx,
                            reply,
                            move |app, answer, abandoned, window, cx| {
                                app.show_mcp_connection_consent(
                                    consent, answer, abandoned, window, cx,
                                );
                            },
                        )
                        .await
                    }
                };
                if !shown {
                    break;
                }
            }
        });
        (sender, task)
    }

    pub(crate) fn handle_mcp_request(
        &mut self,
        request: McpRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor_panel = self.editor_panel.clone();
        match request {
            McpRequest::ListTabs { .. } => {
                error!("list_tabs is answered across windows, not by one of them");
            }
            McpRequest::ReadTab {
                tab,
                start_line,
                end_line,
                reply,
            } => {
                let result = editor_panel.read(cx).resolve_tab(tab).and_then(|index| {
                    editor_panel
                        .read(cx)
                        .read_tab_text(index, start_line, end_line, cx)
                });
                send_reply(&reply, result);
            }
            McpRequest::WriteTab { tab, edit, reply } => {
                let result = editor_panel.update(cx, |panel, cx| {
                    let index = panel.resolve_tab(tab)?;
                    panel.write_tab_text(index, &edit, window, cx)
                });
                send_reply(&reply, result);
            }
            McpRequest::CreateQueryTab {
                context,
                content,
                title,
                reply,
                ..
            } => {
                let result = editor_panel.update(cx, |panel, cx| {
                    panel.create_query_tab_for_mcp(context, content, title, window, cx)
                });
                send_reply(&reply, result);
                cx.notify();
            }
            McpRequest::SetActiveTab { tab, reply } => {
                let result = editor_panel.update(cx, |panel, cx| {
                    let index = panel.resolve_tab(tab)?;
                    panel.activate_tab_for_mcp(index, window, cx)
                });
                send_reply(&reply, result);
            }
            McpRequest::TabConnection { tab, reply } => {
                let panel = editor_panel.read(cx);
                let result = panel.resolve_tab(tab).and_then(|index| {
                    let summary = panel.tab_summary_at(index, cx)?;
                    summary.connection.ok_or_else(|| {
                        format!(
                            "Tab {index} ({}) is not bound to a connection; pass connection_id or pick a query tab.",
                            summary.kind
                        )
                    })
                });
                send_reply(&reply, result);
            }
            McpRequest::PrepareRunTab { tab, reply } => {
                let panel = editor_panel.read(cx);
                let result = panel
                    .resolve_tab(tab)
                    .and_then(|index| panel.prepare_query_tab_run_for_mcp(index, cx));
                send_reply(&reply, result);
            }
            McpRequest::RunTab { run, reply } => {
                let tab = TabSelector::by_id(run.tab_id);
                let index = match editor_panel.read(cx).resolve_tab(tab) {
                    Ok(index) => index,
                    Err(error) => {
                        send_reply(&reply, Err(error));
                        return;
                    }
                };
                // Register before running: a run that fails synchronously
                // emits `QueryRunEnded` from inside `run_query_tab_for_mcp`.
                // Refused first, so the reply of a run going on is not taken.
                let Some(run_tab) = editor_panel.read(cx).mcp_run_tab(index) else {
                    send_reply(
                        &reply,
                        Err(format!(
                            "Tab {index} is not a query tab that is free to run. If a query is running in it, wait for it to end and run_tab again."
                        )),
                    );
                    return;
                };
                self.mcp_run_replies.push_back((run_tab, reply));
                let outcome = editor_panel.update(cx, |panel, cx| {
                    panel.run_query_tab_for_mcp(index, &run, window, cx)
                });
                if let Err(error) = outcome {
                    self.resolve_mcp_run(run_tab, Err(error));
                }
            }
            McpRequest::ConfirmWrite {
                confirmation,
                reply,
            } => {
                let (title, body) = (confirmation.title(), confirmation.target());
                self.queue_mcp_confirmation(
                    QueuedConfirmation::Write(confirmation, reply),
                    title,
                    body,
                    window,
                    cx,
                );
            }
            McpRequest::ConfirmConnection { consent, reply } => {
                let (title, body) = (consent.title(), consent.connection_name.clone());
                self.queue_mcp_confirmation(
                    QueuedConfirmation::Connection(consent, reply),
                    title,
                    body,
                    window,
                    cx,
                );
            }
        }
    }

    fn queue_mcp_confirmation(
        &mut self,
        queued: QueuedConfirmation,
        title: String,
        body: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The dialog is easy to miss while Blanco sits behind the agent's
        // window. The notification only brings Blanco forward: the request is
        // answered in the dialog, where the whole statement is readable.
        if !window.is_window_active() {
            cx.show_system_notification(gpui::SystemNotification {
                tag: MCP_CONFIRMATION_NOTIFICATION_TAG.into(),
                title: title.into(),
                body: body.into(),
                actions: Vec::new(),
            });
        }
        if self.mcp_confirmations.try_send(queued).is_err() {
            error!("MCP confirmation queue is closed; the request was refused");
        }
        // Refresh the open dialog's count of waiting requests.
        window.refresh();
    }

    /// The dialog an agent waits on when it wants a connection its access key
    /// does not reach. Closing it any way but a button denies.
    fn show_mcp_connection_consent(
        &mut self,
        consent: ConnectionConsent,
        reply: ConfirmReply<ConnectionAnswer>,
        abandoned: Rc<Cell<bool>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = consent.title();
        let reached = if consent.reached.is_empty() {
            t!("shell.mcp_connection.reaches_nothing").into_owned()
        } else {
            t!(
                "shell.mcp_connection.reaches",
                connections = consent.reached.join(", ")
            )
            .into_owned()
        };
        let details = [
            consent
                .client
                .clone()
                .map(|client| t!("shell.mcp_connection.agent", agent = client).into_owned()),
            consent.environment.map(|environment| {
                t!(
                    "shell.mcp_connection.environment",
                    environment = environment.display_name()
                )
                .into_owned()
            }),
            Some(t!("shell.mcp_connection.tool", tool = consent.tool).into_owned()),
            consent.read_only.then(|| {
                t!(
                    "shell.mcp_connection.stays_read_only",
                    connection = consent.connection_name
                )
                .into_owned()
            }),
        ];
        let sql_view = consent.sql.clone().map(|sql| {
            cx.new(|cx| {
                let mut view =
                    SqlView::new(usize::MAX, consent.language, cx).show_copy_button(false);
                view.append_text(&SqlViewMessage::SqlStatement(sql), cx);
                view
            })
        });
        let offer_session = consent.offer_session;
        window.open_dialog(cx, move |dialog, window, cx| {
            let abandoned = abandoned.get();
            let answer = |answer: ConnectionAnswer| {
                let reply = reply.clone();
                move |_: &gpui::ClickEvent, _: &mut Window, _: &mut App| reply.answer(answer)
            };
            let reply_on_close = reply.clone();
            let width = px(600.).min(window.viewport_size().width - px(48.));
            dialog
                .title(title.clone())
                .w(width)
                .overlay_closable(false)
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(SharedString::from(reached.clone())),
                        )
                        .children(
                            details.iter().flatten().map(|line| {
                                div().text_sm().child(SharedString::from(line.clone()))
                            }),
                        )
                        .when_some(sql_view.clone(), |this, sql_view| {
                            this.child(
                                div()
                                    .h(px(160.))
                                    .min_h_0()
                                    .overflow_hidden()
                                    .rounded(cx.theme().radius)
                                    .border_1()
                                    .border_color(cx.theme().border)
                                    .child(sql_view),
                            )
                        })
                        .when(abandoned, |this| {
                            this.child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().danger)
                                    .child(SharedString::from(t!("shell.mcp_write.abandoned"))),
                            )
                        }),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new().child(
                                Button::new("mcp-connection-deny")
                                    .debug_selector(|| "mcp-connection-deny".to_string())
                                    .label(t!("shell.mcp_connection.deny"))
                                    .outline(),
                            ),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("mcp-connection-once")
                                    .debug_selector(|| "mcp-connection-once".to_string())
                                    .label(t!("shell.mcp_connection.once"))
                                    .outline()
                                    .disabled(abandoned)
                                    .on_click(answer(ConnectionAnswer::Once)),
                            ),
                        )
                        .when(offer_session, |footer| {
                            footer.child(
                                DialogAction::new().child(
                                    Button::new("mcp-connection-session")
                                        .debug_selector(|| "mcp-connection-session".to_string())
                                        .label(t!("shell.mcp_connection.session"))
                                        .outline()
                                        .disabled(abandoned)
                                        .on_click(answer(ConnectionAnswer::Session)),
                                ),
                            )
                        })
                        .child(
                            DialogAction::new().child(
                                Button::new("mcp-connection-always")
                                    .debug_selector(|| "mcp-connection-always".to_string())
                                    .primary()
                                    .label(t!("shell.mcp_connection.always"))
                                    .disabled(abandoned)
                                    .on_click(answer(ConnectionAnswer::Always)),
                            ),
                        ),
                )
                .on_close(move |_, _, _| reply_on_close.answer(ConnectionAnswer::Deny))
        });
    }

    /// Hand a finished run to the oldest `run_tab` caller waiting on that tab.
    fn resolve_mcp_run(&mut self, tab: gpui::EntityId, outcome: Result<serde_json::Value, String>) {
        let Some(position) = self
            .mcp_run_replies
            .iter()
            .position(|(waiting, _)| *waiting == tab)
        else {
            return;
        };
        if let Some((_, reply)) = self.mcp_run_replies.remove(position) {
            send_reply(&reply, outcome);
        }
    }

    /// The dialog an MCP write waits on. Run and "Don't ask again" run it;
    /// "Decline with reason" refuses with the user's words for the agent;
    /// Cancel, Escape, or the dialog going away for any other reason refuse
    /// through `ConfirmReply`'s drop. Clicking the backdrop does nothing, because the
    /// click that focuses Blanco's window would otherwise refuse the write.
    fn show_mcp_write_confirmation(
        &mut self,
        confirmation: WriteConfirmation,
        reply: ConfirmReply<WriteAnswer>,
        waiting: channel::Receiver<QueuedConfirmation>,
        abandoned: Rc<Cell<bool>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_prod = confirmation
            .environment
            .is_some_and(blanco_core::EnvironmentType::confirms_writes);
        let title = confirmation.title();
        let target = confirmation.target();
        let sql_view = cx.new(|cx| {
            let mut view =
                SqlView::new(usize::MAX, confirmation.language, cx).show_copy_button(false);
            view.append_text(&SqlViewMessage::SqlStatement(confirmation.sql), cx);
            view
        });
        let remember_label = (!confirmation.rememberable_kinds.is_empty()).then(|| {
            t!(
                "shell.mcp_write.remember",
                kinds = confirmation.rememberable_kinds.join(", ")
            )
            .into_owned()
        });
        let remember_tooltip = t!(
            "shell.mcp_write.remember_tooltip",
            connection = confirmation.connection_name
        )
        .into_owned();
        let reason_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(3, 6)
                .placeholder(t!("shell.mcp_write.reason_placeholder"))
        });
        let giving_reason = Rc::new(Cell::new(false));
        window.open_dialog(cx, move |dialog, window, cx| {
            let reply_on_run = reply.clone();
            let reply_on_remember = reply.clone();
            let reply_on_reason = reply.clone();
            let reply_on_close = reply.clone();
            let abandoned = abandoned.get();
            let waiting_count = waiting.len();
            let is_giving_reason = giving_reason.get() && !abandoned;
            let width = px(760.).min(window.viewport_size().width - px(48.));
            dialog
                .title(title.clone())
                .w(width)
                .overlay_closable(false)
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(SharedString::from(t!(
                                    "shell.mcp_write.connected_through",
                                    target = target
                                ))),
                        )
                        .child(
                            div()
                                .h(px(320.))
                                .min_h_0()
                                .overflow_hidden()
                                .rounded(cx.theme().radius)
                                .border_1()
                                .border_color(cx.theme().border)
                                .child(sql_view.clone()),
                        )
                        .when(is_giving_reason, |this| {
                            this.child(
                                v_flex()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(SharedString::from(t!(
                                                "shell.mcp_write.reason_label"
                                            ))),
                                    )
                                    .child(Textarea::new(&reason_input)),
                            )
                        })
                        .when(abandoned, |this| {
                            this.child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().danger)
                                    .child(SharedString::from(t!("shell.mcp_write.abandoned"))),
                            )
                        })
                        .when(waiting_count > 0, |this| {
                            this.child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(SharedString::from(if waiting_count == 1 {
                                        t!("shell.mcp_write.waiting_one")
                                    } else {
                                        t!("shell.mcp_write.waiting_other", count = waiting_count)
                                    })),
                            )
                        }),
                )
                .footer(if is_giving_reason {
                    let reason_input = reason_input.clone();
                    let giving_reason = giving_reason.clone();
                    DialogFooter::new()
                        .child(
                            Button::new("mcp-write-reason-back")
                                .label(t!("shell.mcp_write.reason_back"))
                                .outline()
                                .on_click(move |_, window, _| {
                                    giving_reason.set(false);
                                    window.refresh();
                                }),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("mcp-write-reason-send")
                                    .debug_selector(|| "mcp-write-reason-send".to_string())
                                    .primary()
                                    .label(t!("shell.mcp_write.reason_send"))
                                    .on_click(move |_, _, cx| {
                                        let reason =
                                            reason_input.read(cx).value().trim().to_string();
                                        reply_on_reason.answer(if reason.is_empty() {
                                            WriteAnswer::Refuse
                                        } else {
                                            WriteAnswer::RefuseWithReason(reason)
                                        });
                                    }),
                            ),
                        )
                } else {
                    let reason_input = reason_input.clone();
                    let giving_reason = giving_reason.clone();
                    DialogFooter::new()
                        .child(
                            DialogClose::new().child(
                                Button::new("mcp-write-cancel")
                                    .label(t!("shell.common.cancel"))
                                    .outline(),
                            ),
                        )
                        .child(
                            Button::new("mcp-write-decline-with-reason")
                                .debug_selector(|| "mcp-write-decline-with-reason".to_string())
                                .label(t!("shell.mcp_write.decline_with_reason"))
                                .outline()
                                .disabled(abandoned)
                                .on_click(move |_, window, cx| {
                                    giving_reason.set(true);
                                    reason_input.focus_handle(cx).focus(window, cx);
                                    window.refresh();
                                }),
                        )
                        .when_some(remember_label.clone(), |footer, label| {
                            footer.child(
                                DialogAction::new().child(
                                    Button::new("mcp-write-remember")
                                        .debug_selector(|| "mcp-write-remember".to_string())
                                        .outline()
                                        .label(label)
                                        .tooltip(remember_tooltip.clone())
                                        .disabled(abandoned)
                                        .on_click(move |_, _, _| {
                                            reply_on_remember.answer(WriteAnswer::RunAndRemember)
                                        }),
                                ),
                            )
                        })
                        .child(
                            DialogAction::new().child(
                                Button::new("mcp-write-run")
                                    .debug_selector(|| "mcp-write-run".to_string())
                                    .danger()
                                    .label(if is_prod {
                                        t!("shell.mcp_write.run_on_prod")
                                    } else {
                                        t!("shell.mcp_write.run")
                                    })
                                    .disabled(abandoned)
                                    .on_click(move |_, _, _| reply_on_run.answer(WriteAnswer::Run)),
                            ),
                        )
                })
                .on_close(move |_, _, _| reply_on_close.answer(WriteAnswer::Refuse))
        });
    }

    /// Open the database file at `path` in a new query tab: through its
    /// saved connection when there is one, otherwise through a temporary
    /// connection that can be saved later. SQLite and DuckDB files are
    /// recognised by their header, whatever their extension.
    pub(crate) fn open_database_file(
        &mut self,
        path: &std::path::Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(db_type) = database_file::database_file_type(path) else {
            window.push_notification(
                (
                    NotificationType::Error,
                    SharedString::from(t!(
                        "shell.database_file.not_a_database",
                        path = path.display()
                    )),
                ),
                cx,
            );
            return;
        };
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        self.open_file_connection(db_type, &path, false, window, cx);
    }

    /// Ask where to create a new `db_type` database file, create it and open
    /// it like an existing one. An existing file is left alone: replacing a
    /// database is not something a New command should do.
    fn new_database_file(
        &mut self,
        db_type: database::DatabaseType,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let directory = dirs::document_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let suggested_name = match db_type {
            database::DatabaseType::DuckDb => "database.duckdb",
            _ => "database.db",
        };
        let path = cx.prompt_for_new_path(&directory, Some(suggested_name));
        cx.spawn_in(window, async move |app, cx| {
            let path = match path.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(error)) => {
                    tracing::error!("Could not open the save dialog: {error:#}");
                    return;
                }
            };
            app.update_in(cx, |app, window, cx| {
                if path.exists() {
                    window.push_notification(
                        (
                            NotificationType::Error,
                            SharedString::from(t!(
                                "shell.database_file.already_exists",
                                path = path.display()
                            )),
                        ),
                        cx,
                    );
                    return;
                }
                app.open_file_connection(db_type, &path, true, window, cx);
            })
            .log_err();
        })
        .detach();
    }

    /// Open a query tab on the `db_type` database at `path`, adding a
    /// temporary connection unless one already exists. `create` makes sure a
    /// new file is written as a database before anything else opens it.
    pub(crate) fn open_file_connection(
        &mut self,
        db_type: database::DatabaseType,
        path: &std::path::Path,
        create: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(connection) = self.sidebar.read(cx).file_connection_for(db_type, path) {
            self.open_query_tab_for_file(&connection, window, cx);
            return;
        }

        let connection = self.sidebar.update(cx, |sidebar, cx| {
            sidebar.add_temporary_file_connection(db_type, path, cx)
        });
        let (Some(config), Some(connection_id)) =
            (connection.to_connection_config(), connection.id)
        else {
            return;
        };
        let db_service = database::DatabaseService::global(cx).clone();
        cx.spawn_in(window, async move |app, cx| {
            db_service.add_connection_config(config).await;
            // Connecting creates the file. Some backends write nothing to it
            // until a statement does.
            let created = match db_type.dialect().new_file_statement().filter(|_| create) {
                Some(statement) => database::DatabaseServiceTrait::execute_script(
                    &db_service,
                    connection_id,
                    None,
                    statement,
                )
                .await
                .map(|_| ()),
                None if create => db_service
                    .get_or_create_connection(connection_id, None)
                    .await
                    .map(|_| ()),
                None => Ok(()),
            };
            app.update_in(cx, |app, window, cx| {
                if let Err(error) = created {
                    window.push_notification(
                        (
                            NotificationType::Error,
                            SharedString::from(t!(
                                "shell.database_file.create_failed",
                                error = format!("{error:#}")
                            )),
                        ),
                        cx,
                    );
                    return;
                }
                app.sidebar.update(cx, |sidebar, cx| {
                    sidebar.expand_connection(connection_id, window, cx);
                });
                app.open_query_tab_for_file(&connection, window, cx);
            })
            .log_err();
        })
        .detach();
    }

    fn open_query_tab_for_file(
        &mut self,
        connection: &ConnectionData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(connection_id) = connection.id else {
            return;
        };
        let action = CreateNewQueryTab {
            table_name: None,
            inspect_key: false,
            context: ConnectionContext {
                connection_id,
                connection_name: connection.name.clone(),
                db_type: connection.db_type,
                database_name: connection
                    .db_type
                    .dialect()
                    .file_database_name()
                    .to_string(),
                schema_name: None,
                environment_type: Some(connection.environment_type),
            },
        };
        self.on_create_new_query_tab(&action, window, cx);
    }

    /// Synchronously load the persisted query tabs from the app database. Blocks
    /// on the tokio runtime because the app cannot render until it knows which
    /// tabs to restore. Load failures degrade to an empty tab set.
    fn load_saved_dashboards(window_id: i64, cx: &mut Context<Self>) -> Vec<(i64, bool)> {
        let app_database = AppDatabase::global(cx);
        gpui_tokio::Tokio::handle(cx)
            .block_on(app_database.load_window_dashboards(window_id))
            .unwrap_or_else(|error| {
                error!("Failed to load the open dashboards: {error}");
                Vec::new()
            })
    }

    fn load_saved_tabs(window_id: i64, cx: &mut Context<Self>) -> Vec<app_database::QueryTabData> {
        info!("Loading saved tabs of window {window_id} from database");
        let app_database = AppDatabase::global(cx);
        gpui_tokio::Tokio::handle(cx).block_on(async {
            match app_database.load_query_tabs(window_id).await {
                Ok(tabs) => {
                    info!("Loaded {} tabs from database", tabs.len());
                    for tab in &tabs {
                        debug!(
                            "Tab '{}' (db_id: {:?}, connection_id: {:?}, content_len: {})",
                            tab.title,
                            tab.id,
                            tab.connection_id,
                            tab.content.len()
                        );
                    }
                    tabs
                }
                Err(e) => {
                    error!("Failed to load tabs: {}", e);
                    Vec::new()
                }
            }
        })
    }

    /// Wire the cross-panel event subscriptions and window observers. Returns
    /// the subscription guards to be stored on the app so they live as long as
    /// it does.
    fn wire_subscriptions(
        sidebar: &Entity<ConnectionsPanel>,
        snippets_panel: &Entity<SnippetsPanel>,
        history_panel: &Entity<HistoryPanel>,
        editor_panel: &Entity<EditorPanel>,
        status_bar: &Entity<StatusBarState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        let mut subscriptions = Vec::new();

        // Sidebar: open the edit-connection modal, and the first-run dialog.
        subscriptions.push(cx.subscribe_in(
            sidebar,
            window,
            move |app, sidebar, event, window, cx| match event {
                ConnectionsPanelEvent::EditConnection {
                    connection_data, ..
                } => {
                    app.edit_connection_with_secrets(*connection_data.clone(), window, cx);
                }
                ConnectionsPanelEvent::DuplicateConnection { connection_data } => {
                    app.open_new_connection_modal(Some(*connection_data.clone()), None, window, cx);
                }
                ConnectionsPanelEvent::SaveTemporaryConnection { connection_data } => {
                    let temporary_id = connection_data.id;
                    let prefill = ConnectionData {
                        id: None,
                        ..*connection_data.clone()
                    };
                    app.open_new_connection_modal(Some(prefill), temporary_id, window, cx);
                }
                // First-run experience: if the initial load found no saved connections,
                // greet the user with the new connection dialog instead of an empty window.
                // Not when Blanco was started to open a database file.
                ConnectionsPanelEvent::FirstLoadCompleted => {
                    let opening_files = cx
                        .try_global::<database_file::OpenFileRequests>()
                        .is_some_and(|requests| requests.at_launch);
                    if sidebar.read(cx).connections.is_empty() && !opening_files {
                        app.on_new_connection_modal(&OpenNewConnectionModal, window, cx);
                    }
                }
            },
        ));

        // Snippets panel: deletion already refreshes the panel itself.
        subscriptions.push(cx.subscribe_in(
            snippets_panel,
            window,
            move |app, _snippets_panel, event, window, cx| match event {
                SnippetsPanelEvent::SnippetDeleted => {}
                SnippetsPanelEvent::OpenSnippet(id) => {
                    app.editor_panel.update(cx, |panel, cx| {
                        panel.open_snippet_tab(*id, window, cx);
                    });
                }
                SnippetsPanelEvent::SnippetRenamed { id, name } => {
                    app.editor_panel.update(cx, |panel, cx| {
                        panel.rename_snippet_tabs(*id, name, cx);
                    });
                }
            },
        ));

        // History panel: drop a saved query into the active editor tab.
        subscriptions.push(cx.subscribe_in(
            history_panel,
            window,
            move |app, _history_panel, event, window, cx| match event {
                HistoryPanelEvent::InsertQuery(query) => {
                    let query = query.clone();
                    app.editor_panel.update(cx, |editor_panel, cx| {
                        editor_panel.insert_into_active_query(&query, window, cx);
                    });
                }
            },
        ));

        // Editor panel: keep the history panel in sync as queries run.
        subscriptions.push(cx.subscribe_in(
            editor_panel,
            window,
            move |app, _editor_panel, event, _window, cx| match event {
                EditorPanelEvent::QueryRecorded => {
                    app.history_panel.update(cx, |panel, cx| {
                        panel.reload(cx);
                    });
                }
                EditorPanelEvent::QueryRunReplaced { tab } => {
                    app.resolve_mcp_run(*tab, Err(RUN_CANCELLED.to_string()));
                }
                EditorPanelEvent::QueryRunEnded { tab, outcome } => {
                    app.resolve_mcp_run(*tab, outcome.clone());
                    app.follow_active_tab(cx);
                }
            },
        ));

        // Switch theme with the system appearance when Follow System is on.
        subscriptions.push(cx.observe_window_appearance(window, |_, window, cx| {
            crate::settings::follow_system_appearance(window.appearance(), cx);
            cx.notify();
        }));

        // Select the active tab's table in the sidebar as tabs change.
        subscriptions.push(cx.observe(editor_panel, |app, _, cx| app.follow_active_tab(cx)));

        // Re-render the status bar whenever the activity state changes.
        subscriptions.push(cx.observe(status_bar, |_, _, cx| cx.notify()));

        // Persist window geometry as it changes (debounced in the handler).
        subscriptions.push(cx.observe_window_bounds(window, |this, window, cx| {
            this.persist_window_bounds(window, cx);
        }));

        subscriptions
    }

    /// Select the active tab's table in the sidebar when it changed since the
    /// last time, unless the setting is off.
    fn follow_active_tab(&mut self, cx: &mut Context<Self>) {
        if !AppSettings::global(cx).settings.general.follow_active_tab {
            return;
        }
        let target = self.editor_panel.read(cx).active_reveal_target(cx);
        if target == self.revealed_target {
            return;
        }
        self.revealed_target = target.clone();
        if let Some(target) = target {
            self.sidebar
                .update(cx, |sidebar, cx| sidebar.reveal(target, cx));
        }
    }

    pub(crate) fn terminal_panel(&self) -> &Entity<TerminalPanel> {
        &self.terminal_panel
    }

    /// Size the terminals under the editor.
    #[cfg(feature = "screenshots")]
    pub(crate) fn set_terminal_height(
        &mut self,
        height: gpui::Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal_resize_state.update(cx, |state, cx| {
            state.resize_panel(1, height, window, cx);
        });
    }

    pub(crate) fn editor_panel(&self) -> &Entity<EditorPanel> {
        &self.editor_panel
    }

    #[cfg(test)]
    pub(crate) fn window_id(&self) -> i64 {
        self.window_id
    }

    pub(crate) fn sidebar(&self) -> &Entity<ConnectionsPanel> {
        &self.sidebar
    }

    /// Show a tab moved here from another window.
    pub(crate) fn adopt_tab(
        &mut self,
        tab: crate::editor::MovedTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor_panel
            .update(cx, |panel, cx| panel.adopt_tab(tab, window, cx));
    }

    /// Whether the window may close now. Closing one of several windows
    /// discards its tabs, so unsaved changes to their files are asked about
    /// first. The last window closing quits, which keeps the tabs but not
    /// edits in their results that are not committed, which are asked about.
    pub(crate) fn may_close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.close_confirmed {
            return true;
        }
        if crate::windows::count(cx) <= 1 {
            let names = self.editor_panel.read(cx).result_edit_tab_names(cx);
            if names.is_empty() {
                return true;
            }
            Self::confirm_quit_discarding_edits(names, window, cx);
            return false;
        }
        let unsaved = self.editor_panel.read(cx).unsaved_tab_names(cx);
        if unsaved.is_empty() {
            return true;
        }
        let message = match unsaved.as_slice() {
            [name] => t!("shell.close_window.unsaved_one", name = name).into_owned(),
            names => t!(
                "shell.close_window.unsaved_other",
                count = names.len(),
                names = names.join(", ")
            )
            .into_owned(),
        };
        let app = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let app = app.clone();
            dialog
                .title(SharedString::from(t!("shell.close_window.title")))
                .child(message.clone())
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new().child(
                                Button::new("close-window-cancel")
                                    .label(t!("shell.common.cancel"))
                                    .outline(),
                            ),
                        )
                        .child(
                            Button::new("close-window-discard")
                                .danger()
                                .label(t!("shell.close_window.close"))
                                .on_click(move |_, window, cx| {
                                    app.update(cx, |app, _| app.close_confirmed = true)
                                        .log_err();
                                    window.close_dialog(cx);
                                    window.remove_window();
                                }),
                        ),
                )
        });
        false
    }

    fn on_close_window(&mut self, _: &CloseWindow, window: &mut Window, cx: &mut Context<Self>) {
        if self.may_close_window(window, cx) {
            window.remove_window();
        }
    }

    fn on_move_tab_to_new_window(
        &mut self,
        _: &MoveTabToNewWindow,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor_panel.update(cx, |panel, cx| {
            let active = panel.active_tab_index();
            panel.move_tab_to_new_window(active, cx);
        });
    }

    /// Store the window's geometry and display so the next start reopens it
    /// there. Called on every resize and move, so the write is debounced to
    /// avoid hammering the database during a drag.
    fn persist_window_bounds(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (maximized, bounds) = match window.window_bounds() {
            gpui::WindowBounds::Maximized(bounds) => (true, bounds),
            gpui::WindowBounds::Fullscreen(bounds) => (true, bounds),
            gpui::WindowBounds::Windowed(bounds) => (false, bounds),
        };
        let geometry = app_database::WindowGeometry {
            x: f32::from(bounds.origin.x),
            y: f32::from(bounds.origin.y),
            width: f32::from(bounds.size.width),
            height: f32::from(bounds.size.height),
            maximized,
        };
        let display_uuid = crate::windows::display_uuid(window, cx);
        let window_id = self.window_id;
        let db = AppDatabase::global(cx).clone();
        self._save_window_bounds_task = cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(500))
                .await;
            if let Err(error) = db
                .save_window_geometry(window_id, geometry, display_uuid)
                .await
            {
                error!("Failed to save the window's geometry: {error}");
            }
        });
    }

    fn render_status_bar(&self, cx: &Context<Self>) -> StatusBar {
        let line = self.status_bar.read(cx).display();
        let leading = match line.kind {
            StatusKind::Busy => Spinner::new().xsmall().into_any_element(),
            StatusKind::Ok => Icon::new(IconName::CircleCheck)
                .xsmall()
                .text_color(cx.theme().success)
                .into_any_element(),
            StatusKind::Err => Icon::new(IconName::CircleX)
                .xsmall()
                .text_color(cx.theme().danger)
                .into_any_element(),
            StatusKind::Idle => Icon::new(IconName::Check)
                .xsmall()
                .text_color(cx.theme().muted_foreground)
                .into_any_element(),
        };

        StatusBar::new()
            .left(
                h_flex()
                    .items_center()
                    .gap_1()
                    .child(leading)
                    .child(line.text),
            )
            .right(
                h_flex()
                    .items_center()
                    .gap_1()
                    // Tests build the app without the MCP service.
                    .when(cx.has_global::<crate::mcp::McpService>(), |this| {
                        this.child(self.render_mcp_button(cx))
                    })
                    .child(self.render_terminal_toggle(cx)),
            )
    }

    /// The window title bar: app logo and menu bar on the left, the sidebar
    /// toggle on the right. `TitleBar` lays its children out left of the window
    /// controls, so a trailing child lands next to minimize/maximize/close.
    fn render_title_bar(&self, window: &mut Window, cx: &Context<Self>) -> impl IntoElement {
        // On macOS the logo sits beside the 12px traffic lights with no menu
        // bar after it, where the size used elsewhere dwarfs the controls.
        let logo_height = if cfg!(target_os = "macos") {
            px(18.)
        } else {
            px(28.)
        };
        let app = cx.entity().downgrade();
        TitleBar::new()
            .on_close_window(move |_, window, cx| {
                app.update(cx, |app, cx| app.on_close_window(&CloseWindow, window, cx))
                    .log_err();
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .w_full()
                    // macOS has no window controls after the toggle, so without
                    // this it touches the window edge instead of lining up with
                    // the cards below.
                    .when(cfg!(target_os = "macos"), |this| this.pr(PANEL_GAP))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_x_3()
                            .child(
                                svg()
                                    .h(logo_height)
                                    .w(logo_height * LOGO_ASPECT_RATIO)
                                    .text_color(window.text_style().color)
                                    .path("images/blanco.svg"),
                            )
                            .children(self.app_menu_bar.clone()),
                    )
                    .child(self.render_palette_trigger(window, cx))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_x_2()
                            .children(self.render_update_button(cx))
                            .child(self.render_sidebar_toggle(cx))
                            .child(self.render_row_detail_toggle(cx)),
                    ),
            )
    }

    /// Looks like a search field but only opens the command palette's table
    /// search, so the palette can be found without knowing its shortcut.
    fn render_palette_trigger(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let shortcut = Kbd::binding_for_action(&GoToTable, None, window);
        h_flex()
            .id("palette-trigger")
            .items_center()
            .justify_between()
            .gap_8()
            .h(TITLE_BAR_FIELD_HEIGHT)
            .relative()
            .top(TITLE_BAR_FIELD_OFFSET)
            .w(px(420.))
            .px_3()
            .rounded_md()
            .bg(cx.theme().input_background())
            .border_1()
            .border_color(cx.theme().border)
            .text_color(cx.theme().muted_foreground)
            .text_sm()
            .cursor_pointer()
            .hover(|this| this.border_color(cx.theme().accent_foreground))
            .on_click(|_, window, cx| {
                window.dispatch_action(Box::new(GoToTable), cx);
            })
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::Search).size(px(14.)))
                    .child(SharedString::from(t!("shell.title_bar.search_tables"))),
            )
            .when_some(shortcut, |this, kbd| this.child(kbd))
    }

    /// Offers a newer release, boxed like the palette trigger beside it, so it
    /// takes the same height and offset to line up with it.
    fn render_update_button(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        app_update::update_button(cx).map(|button| {
            button
                .h(TITLE_BAR_FIELD_HEIGHT)
                .relative()
                .top(TITLE_BAR_FIELD_OFFSET)
        })
    }

    fn render_sidebar_toggle(&self, _cx: &Context<Self>) -> impl IntoElement {
        Button::new("toggle-sidebar")
            .ghost()
            .small()
            .icon(if self.sidebar_collapsed {
                Icon::new(IconName::PanelLeftOpen).size_4()
            } else {
                Icon::new(IconName::PanelLeftClose).size_4()
            })
            .tooltip(SharedString::from(t!("shell.title_bar.toggle_sidebar")))
            .on_click(|_, window, cx| {
                window.dispatch_action(Box::new(ToggleSidebar), cx);
            })
    }

    fn render_mcp_button(&self, cx: &Context<Self>) -> impl IntoElement {
        let editor_panel = self.editor_panel.downgrade();
        crate::mcp::controls::footer_button(
            move |window, cx| {
                if let Err(error) =
                    editor_panel.update(cx, |panel, cx| panel.show_mcp_settings(window, cx))
                {
                    tracing::warn!("Failed to open the MCP settings: {error}");
                }
            },
            cx,
        )
    }

    fn render_terminal_toggle(&self, cx: &Context<Self>) -> impl IntoElement {
        crate::status_bar::status_bar_button("toggle-terminal", IconName::SquareTerminal)
            .selected(self.terminal_panel.read(cx).is_open())
            .tooltip(SharedString::from(t!("editor.toggle_terminal")))
            .on_click(|_, window, cx| {
                window.dispatch_action(Box::new(OpenTerminal), cx);
            })
    }

    /// The editor card, with the terminals' card under it while they are open.
    fn render_editor_area(&self, cx: &Context<Self>) -> impl IntoElement {
        let card = || {
            div()
                .flex()
                .flex_1()
                // Let this shrink below its content width, or the panel grows
                // to fit the widest tab and the tab bar never scrolls.
                .min_w_0()
                .size_full()
                .overflow_hidden()
                // The shell is the darkest surface. These cards hold the
                // editor and the terminals, so they take the content surface
                // the active tab is painted with.
                .bg(cx.theme().tab_active)
                .rounded(PANEL_RADIUS)
                .border_1()
                .border_color(cx.theme().border)
        };
        let editor = card().child(self.editor_panel.clone());
        if !self.terminal_panel.read(cx).is_open() {
            return editor.into_any_element();
        }
        v_resizable("editor-terminal-split")
            .with_state(&self.terminal_resize_state)
            .invisible_handles()
            .child(resizable_panel().child(div().size_full().pb(PANEL_GAP / 2.).child(editor)))
            .child(
                resizable_panel().size(px(260.)).child(
                    div()
                        .size_full()
                        .pt(PANEL_GAP / 2.)
                        .child(card().child(self.terminal_panel.clone())),
                ),
            )
            .into_any_element()
    }

    fn render_row_detail_toggle(&self, cx: &Context<Self>) -> impl IntoElement {
        Button::new("toggle-row-detail-sidebar")
            .ghost()
            .small()
            .icon(if self.row_detail.read(cx).is_open() {
                Icon::new(IconName::PanelRightClose).size_4()
            } else {
                Icon::new(IconName::PanelRightOpen).size_4()
            })
            .tooltip(SharedString::from(t!("shell.title_bar.toggle_row_detail")))
            .on_click(|_, window, cx| {
                window.dispatch_action(Box::new(ToggleRowDetail), cx);
            })
    }

    /// The icon rail on the left edge of the sidebar: one button per
    /// [`SidebarTab`] at the top and a settings shortcut pinned to the bottom.
    /// It sits outside the resizable group so that collapsing the sidebar
    /// leaves the rail in place without disturbing the panel's stored width.
    fn render_sidebar_rail(&self, cx: &Context<Self>) -> impl IntoElement {
        let collapsed = self.sidebar_collapsed;
        // The rail is the activity bar, so its resting icons take the inactive
        // tab colour (overlay0 in Catppuccin, what VS Code uses for
        // `activityBar.inactiveForeground`) rather than `muted_foreground`,
        // which is tuned for secondary text and reads far too bright on icons.
        let inactive = cx.theme().tab_foreground;
        let active = cx.theme().foreground;
        v_flex()
            .flex_none()
            .w(SIDEBAR_RAIL_WIDTH)
            .h_full()
            .items_center()
            .py(PANEL_GAP)
            .gap_1()
            // The rail supplies the whole gap to whichever card follows it,
            // mirroring the shell's inset on its left, so the icons sit
            // centred between the window edge and the card border.
            .mr(PANEL_GAP)
            .children(SidebarTab::ALL.into_iter().enumerate().map(|(ix, tab)| {
                let is_active = !collapsed && tab == self.sidebar_tab;
                Button::new(("sidebar-rail", ix))
                    .ghost()
                    // `Button::icon` scales the icon from the button size, and
                    // a child-bearing button only derives padding from
                    // `Sizable::size`, so the box is sized explicitly to get a
                    // 24px glyph in a 36px hit target.
                    .w(px(36.))
                    .h(px(36.))
                    .px_0()
                    .justify_center()
                    .child(Icon::from(tab.icon()).size_6().text_color(if is_active {
                        active
                    } else {
                        inactive
                    }))
                    .tooltip(tab.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_sidebar_tab(tab, cx);
                    }))
            }))
            .child(div().flex_1())
            .child(
                Button::new("sidebar-rail-settings")
                    .ghost()
                    .w(px(36.))
                    .h(px(36.))
                    .px_0()
                    .justify_center()
                    .child(
                        Icon::from(BlancoIcon::Settings)
                            .size_6()
                            .text_color(inactive),
                    )
                    .tooltip(SharedString::from(t!("shell.sidebar.settings")))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(OpenSettings), cx);
                    }),
            )
    }

    /// The left sidebar card: the panel selected in the rail.
    fn render_sidebar_panel(&self, cx: &Context<Self>) -> ResizablePanel {
        resizable_panel()
            // Kept in the tree while collapsed rather than omitted, so the
            // group's state retains the width across a collapse/re-open.
            .visible(!self.sidebar_collapsed)
            .size(px(288.))
            .size_range(px(288.)..px(500.))
            .flex_none()
            .child(
                div().size_full().pr(PANEL_GAP / 2.).child(
                    div()
                        .w_full()
                        .h_full()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .bg(cx.theme().sidebar)
                        .rounded(PANEL_RADIUS)
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(
                            // Same inset as the editor card's tab bar so the
                            // filter and search inputs line up with it.
                            div()
                                .flex_1()
                                .min_h_0()
                                .overflow_hidden()
                                .pt(PANEL_GAP)
                                .map(|this| match self.sidebar_tab {
                                    SidebarTab::Connections => this.child(self.sidebar.clone()),
                                    SidebarTab::Snippets => this.child(self.snippets_panel.clone()),
                                    SidebarTab::History => this.child(self.history_panel.clone()),
                                    SidebarTab::OpenTabs => {
                                        this.child(self.open_tabs_panel.clone())
                                    }
                                    SidebarTab::Dashboards => {
                                        this.child(self.dashboards_panel.clone())
                                    }
                                }),
                        ),
                ),
            )
    }

    /// The right sidebar card with the row detail panel, kept in the tree
    /// while closed so the group's state retains its width.
    fn render_row_detail_panel(&self, cx: &Context<Self>) -> ResizablePanel {
        resizable_panel()
            .visible(self.row_detail.read(cx).is_open())
            .size(px(crate::results_panel::ROW_DETAIL_WIDTH))
            .size_range(px(280.)..px(720.))
            .flex_none()
            .child(
                div().size_full().pl(PANEL_GAP / 2.).child(
                    div()
                        .size_full()
                        .overflow_hidden()
                        .bg(cx.theme().sidebar)
                        .rounded(PANEL_RADIUS)
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(self.row_detail.clone()),
                ),
            )
    }

    #[cfg(test)]
    pub(crate) fn row_detail(&self) -> &Entity<crate::results_panel::RowDetailPanel> {
        &self.row_detail
    }

    /// Rail click: switch to `tab` and make sure the sidebar is open, or
    /// collapse it when the already visible section is clicked again.
    pub(crate) fn select_sidebar_tab(&mut self, tab: SidebarTab, cx: &mut Context<Self>) {
        if tab == self.sidebar_tab && !self.sidebar_collapsed {
            self.sidebar_collapsed = true;
        } else {
            self.sidebar_tab = tab;
            self.sidebar_collapsed = false;
            // Pick up queries run since this panel was last shown.
            if tab == SidebarTab::History {
                self.history_panel.update(cx, |panel, cx| {
                    panel.reload(cx);
                });
            }
        }
        cx.notify();
    }

    #[cfg(test)]
    pub fn command_palette(&self) -> &Entity<CommandPalette> {
        &self.command_palette
    }

    #[cfg(test)]
    pub fn sidebar_collapsed(&self) -> bool {
        self.sidebar_collapsed
    }

    #[cfg(test)]
    pub fn sidebar_tab(&self) -> SidebarTab {
        self.sidebar_tab
    }

    #[cfg(test)]
    pub fn snippets_panel(&self) -> &Entity<SnippetsPanel> {
        &self.snippets_panel
    }

    #[cfg(test)]
    pub fn open_tabs_panel(&self) -> &Entity<OpenTabsPanel> {
        &self.open_tabs_panel
    }

    fn on_quit(&mut self, _: &Quit, window: &mut Window, cx: &mut Context<Self>) {
        let names: Vec<String> = crate::windows::apps(cx)
            .iter()
            .flat_map(|app| {
                app.read(cx)
                    .editor_panel()
                    .read(cx)
                    .result_edit_tab_names(cx)
            })
            .collect();
        if names.is_empty() {
            McpService::stop(cx);
            cx.quit();
        } else {
            Self::confirm_quit_discarding_edits(names, window, cx);
        }
    }

    /// Ask before quitting while the results of the tabs `names` hold edits
    /// not yet committed, which quitting loses.
    fn confirm_quit_discarding_edits(names: Vec<String>, window: &mut Window, cx: &mut App) {
        let message = match names.as_slice() {
            [name] => t!("shell.quit_with_edits.edits_one", name = name).into_owned(),
            names => t!(
                "shell.quit_with_edits.edits_other",
                count = names.len(),
                names = names.join(", ")
            )
            .into_owned(),
        };
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title(SharedString::from(t!("shell.quit_with_edits.title")))
                .child(message.clone())
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new().child(
                                Button::new("quit-with-edits-cancel")
                                    .label(t!("shell.common.cancel"))
                                    .outline(),
                            ),
                        )
                        .child(
                            Button::new("quit-with-edits-quit")
                                .danger()
                                .label(t!("shell.quit_with_edits.quit"))
                                .on_click(|_, window, cx| {
                                    window.close_dialog(cx);
                                    McpService::stop(cx);
                                    cx.quit();
                                }),
                        ),
                )
        });
    }

    fn toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        cx.notify();
    }

    fn on_open_terminal(&mut self, _: &OpenTerminal, window: &mut Window, cx: &mut Context<Self>) {
        self.terminal_panel
            .update(cx, |panel, cx| panel.toggle(window, cx));
    }

    fn on_settings(&mut self, _: &OpenSettings, window: &mut Window, cx: &mut Context<Self>) {
        self.editor_panel.update(cx, |panel, cx| {
            panel.add_settings_tab(window, cx);
        });
    }

    fn on_activate_editor_tab(
        &mut self,
        action: &ActivateEditorTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = action.index;
        self.editor_panel.update(cx, |panel, cx| {
            panel.activate_tab(index, window, cx);
        });
    }

    fn on_open_sql_file(
        &mut self,
        action: &OpenSqlFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let context = action.context.clone();
        self.editor_panel.update(cx, |panel, cx| {
            panel.prompt_open_sql_files(context, window, cx)
        });
    }

    fn on_save_tab(&mut self, _: &SaveTab, window: &mut Window, cx: &mut Context<Self>) {
        self.editor_panel
            .update(cx, |panel, cx| panel.save_active_tab(window, cx));
    }

    fn on_save_tab_as(&mut self, _: &SaveTabAs, window: &mut Window, cx: &mut Context<Self>) {
        self.editor_panel
            .update(cx, |panel, cx| panel.save_active_tab_as(window, cx));
    }

    fn on_run_sql_file(
        &mut self,
        action: &RunSqlFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let context = action.context.clone();
        self.editor_panel.update(cx, |panel, cx| {
            panel.prompt_run_sql_file(context, window, cx)
        });
    }

    fn on_close_active_tab(
        &mut self,
        _: &CloseActiveTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor_panel.update(cx, |panel, cx| {
            panel.close_active_tab(window, cx);
        });
    }

    /// Close the tabs `scope` names around the active tab.
    /// Run `f` on the results of the active tab, when it has any.
    fn with_active_results(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(
            &mut crate::results_panel::ResultsPanel,
            &mut Context<crate::results_panel::ResultsPanel>,
        ),
    ) {
        if let Some(panel) = self.editor_panel.read(cx).active_results_panel() {
            panel.update(cx, f);
        }
    }

    fn close_tabs(&mut self, scope: CloseScope, window: &mut Window, cx: &mut Context<Self>) {
        self.editor_panel.update(cx, |panel, cx| {
            panel.close_tabs_around_active(scope, window, cx);
        });
    }

    fn on_switch_theme(
        &mut self,
        action: &SwitchTheme,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::settings::apply_theme_by_name(&action.name, cx);
    }

    /// Add a snippet in the Snippets panel, where it is named, and open it.
    fn on_new_snippet(&mut self, _: &NewSnippet, window: &mut Window, cx: &mut Context<Self>) {
        self.show_snippets(cx);
        self.snippets_panel.update(cx, |panel, cx| {
            panel.create_item(false, None, window, cx);
        });
    }

    /// F2 in a snippet's editor renames the snippet in the Snippets panel.
    fn on_rename_snippet(
        &mut self,
        _: &RenameSnippet,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.editor_panel.read(cx).active_snippet_editor() else {
            return;
        };
        let editor = editor.read(cx);
        if !editor.focus_handle(cx).contains_focused(window, cx) {
            return;
        }
        let Some(id) = editor.snippet_id else {
            return;
        };
        self.show_snippets(cx);
        self.snippets_panel.update(cx, |panel, cx| {
            panel.rename_after_menu(id, window, cx);
        });
    }

    /// Show the Snippets panel, opening the sidebar if it is closed.
    fn show_snippets(&mut self, cx: &mut Context<Self>) {
        self.sidebar_tab = SidebarTab::Snippets;
        self.sidebar_collapsed = false;
        cx.notify();
    }

    fn on_open_snippet_editor(
        &mut self,
        action: &OpenSnippetEditor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = action.snippet_id {
            self.editor_panel.update(cx, |panel, cx| {
                panel.open_snippet_tab(id, window, cx);
            });
        } else {
            self.editor_panel.update(cx, |panel, cx| {
                panel.create_snippet_tab(window, cx);
            });
        }
    }

    fn on_refresh_snippets(
        &mut self,
        _: &RefreshSnippets,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.snippets_panel.update(cx, |panel, cx| {
            panel.refresh_snippets(cx);
        });
    }

    /// A new query tab on the active tab's connection and database.
    fn on_new_query_tab(&mut self, _: &NewQueryTab, window: &mut Window, cx: &mut Context<Self>) {
        let context = self.editor_panel.read(cx).active_context(cx).or_else(|| {
            self.sidebar
                .read(cx)
                .selected_table_context(cx)
                .map(|(context, _)| context)
        });
        if let Some(context) = context {
            let action = CreateNewQueryTab {
                context,
                table_name: None,
                inspect_key: false,
            };
            self.on_create_new_query_tab(&action, window, cx);
        }
    }

    fn on_activate_next_tab(
        &mut self,
        _: &ActivateNextTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let wrap = AppSettings::global(cx).settings.editor.tab_navigation_wraps;
        self.editor_panel.update(cx, |panel, cx| {
            panel.activate_adjacent_tab(1, wrap, window, cx)
        });
    }

    fn on_activate_previous_tab(
        &mut self,
        _: &ActivatePreviousTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let wrap = AppSettings::global(cx).settings.editor.tab_navigation_wraps;
        self.editor_panel.update(cx, |panel, cx| {
            panel.activate_adjacent_tab(-1, wrap, window, cx)
        });
    }

    fn on_toggle_results(&mut self, _: &ToggleResults, _: &mut Window, cx: &mut Context<Self>) {
        self.editor_panel
            .update(cx, |panel, cx| panel.toggle_results(cx));
    }

    fn on_toggle_focus_editor_results(
        &mut self,
        _: &ToggleFocusEditorResults,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor_panel.update(cx, |panel, cx| {
            panel.toggle_focus_editor_results(window, cx)
        });
    }

    fn on_cancel_query(&mut self, _: &CancelQuery, _: &mut Window, cx: &mut Context<Self>) {
        self.editor_panel
            .update(cx, |panel, cx| panel.abort_running_query(cx));
    }

    /// Import into the table selected in the sidebar.
    fn on_import_table_data(
        &mut self,
        _: &ImportTableData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar
            .update(cx, |sidebar, cx| match sidebar.selected_table_context(cx) {
                Some((context, table)) => {
                    sidebar.import_table_data(context, Some(table), window, cx)
                }
                None => window.push_notification(
                    (
                        NotificationType::Info,
                        SharedString::from(t!("shell.sidebar.select_table_to_import")),
                    ),
                    cx,
                ),
            });
    }

    /// Export the table selected in the sidebar.
    fn on_export_table_data(
        &mut self,
        _: &ExportTableData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar
            .update(cx, |sidebar, cx| match sidebar.selected_table_context(cx) {
                Some((context, table)) => {
                    sidebar.export_table_data(context, Some(table), window, cx)
                }
                None => window.push_notification(
                    (
                        NotificationType::Info,
                        SharedString::from(t!("shell.sidebar.select_table_to_export")),
                    ),
                    cx,
                ),
            });
    }

    /// Refresh the connection selected in the sidebar, else the active tab's.
    fn on_refresh_connections(
        &mut self,
        _: &RefreshConnections,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let connection_id = self
            .sidebar
            .read(cx)
            .selected_connection_id(cx)
            .or_else(|| {
                self.editor_panel
                    .read(cx)
                    .active_context(cx)
                    .map(|context| context.connection_id)
            });
        if let Some(connection_id) = connection_id {
            self.sidebar.update(cx, |sidebar, cx| {
                sidebar.refresh_connection(connection_id, cx)
            });
        }
    }

    fn on_import_connections(
        &mut self,
        _: &ImportConnections,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.import_connections(window, cx));
    }

    fn on_new_sqlite_database(
        &mut self,
        _: &NewSqliteDatabase,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.new_database_file(database::DatabaseType::SQLite, window, cx);
    }

    fn on_new_duckdb_database(
        &mut self,
        _: &NewDuckdbDatabase,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.new_database_file(database::DatabaseType::DuckDb, window, cx);
    }

    fn on_open_database_file(
        &mut self,
        _: &OpenDatabaseFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(t!("shell.database_file.open_prompt").into()),
        });
        cx.spawn_in(window, async move |app, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            app.update_in(cx, |app, window, cx| {
                for path in &paths {
                    app.open_database_file(path, window, cx);
                }
            })
            .log_err();
        })
        .detach();
    }

    fn on_export_connections(
        &mut self,
        _: &ExportConnections,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.export_connections(None, window, cx)
        });
    }

    fn on_reopen_closed_tab(
        &mut self,
        _: &ReopenClosedTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor_panel
            .update(cx, |panel, cx| panel.reopen_closed_tab(window, cx));
    }

    fn on_show_query_in_new_tab(
        &mut self,
        action: &ShowQueryInNewTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(connection) = self
            .sidebar
            .read(cx)
            .connections
            .iter()
            .find(|connection| connection.id == Some(action.connection_id))
            .cloned()
        else {
            return;
        };
        let context = ConnectionContext {
            connection_id: action.connection_id,
            connection_name: connection.name,
            db_type: connection.db_type,
            database_name: action.database_name.clone(),
            schema_name: action.schema_name.clone(),
            environment_type: Some(connection.environment_type),
        };
        self.editor_panel.update(cx, |panel, cx| {
            panel.create_and_add_tab_with_connection(
                window,
                TabCreationParams {
                    title: action.title.clone(),
                    content: Some(action.sql.clone()),
                    db_id: None,
                    last_run_at: None,
                    context,
                },
                cx,
            );
            panel.on_run_query(window, cx);
        });
    }

    /// Mark a connection as connected in this window's sidebar.
    pub(crate) fn on_database_connected(&mut self, connection_id: i64, cx: &mut Context<Self>) {
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.validate_connection_as_connected(connection_id, cx);
        });
    }

    pub(crate) fn on_database_disconnected(&mut self, connection_id: i64, cx: &mut Context<Self>) {
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.mark_connection_disconnected(connection_id, cx);
        });
    }

    fn on_create_new_query_tab(
        &mut self,
        action: &CreateNewQueryTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let context = &action.context;
        let title = match (&context.schema_name, &action.table_name) {
            (None, None) => context.database_name.clone(),
            (Some(schema), None) => format!("{}.{}", context.database_name, schema),
            (Some(schema), Some(table)) => {
                format!("{}.{}.{}", context.database_name, schema, table)
            }
            (None, Some(table)) => table.to_string(),
        };

        // Non-SQL backends (Redis) don't get a SELECT scaffold; a clicked key
        // opens the key inspector instead (handled below).
        let content = if context.dialect().supports_sql() {
            action.table_name.as_ref().map(|table| {
                context
                    .dialect()
                    .select_scaffold(context.schema_name.as_deref(), table, 100)
            })
        } else {
            None
        };

        self.editor_panel.update(cx, |panel, cx| {
            panel.create_and_add_tab_with_connection(
                window,
                TabCreationParams {
                    title,
                    content,
                    db_id: None,
                    last_run_at: None,
                    context: context.clone(),
                },
                cx,
            );
        });

        // The "Inspect Key" action drills the freshly opened tab straight into
        // the key inspector; plain "New Query" leaves the editor tab empty.
        if action.inspect_key
            && let Some(key) = action.table_name.clone()
        {
            self.open_redis_key(
                context.connection_id,
                context.database_name.clone(),
                key,
                window,
                cx,
            );
        }

        cx.notify();
    }

    fn on_create_new_script_tab(
        &mut self,
        action: &CreateNewScriptTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let context = &action.context;
        let title = match &context.schema_name {
            Some(schema) => t!(
                "shell.tabs.script_title",
                name = format!("{}.{}", context.database_name, schema)
            )
            .into_owned(),
            None => t!("shell.tabs.script_title", name = context.database_name).into_owned(),
        };

        self.editor_panel.update(cx, |panel, cx| {
            panel.create_and_add_script_tab(
                window,
                TabCreationParams {
                    title,
                    content: None,
                    db_id: None,
                    last_run_at: None,
                    context: context.clone(),
                },
                cx,
            );
        });

        cx.notify();
    }

    /// Inspect a Redis key in a background task and route the decoded value to
    /// the (freshly created, now active) query tab's results panel.
    fn open_redis_key(
        &mut self,
        connection_id: i64,
        database_name: String,
        key: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(results_panel) = self.editor_panel.read(cx).active_results_panel() else {
            return;
        };
        let db_service = database::DatabaseService::global(cx).clone();

        cx.spawn_in(window, async move |_, cx| {
            use database::DatabaseServiceTrait;
            let connection = match db_service
                .get_or_create_connection_by_id(connection_id, Some(&database_name))
                .await
            {
                Ok(connection) => connection,
                Err(e) => {
                    tracing::error!("Failed to open Redis connection: {e}");
                    return;
                }
            };
            let result = match connection.inspect_key(Some(&database_name), &key).await {
                Ok(result) => result,
                Err(e) => {
                    tracing::error!("Failed to inspect Redis key {key}: {e}");
                    return;
                }
            };
            results_panel
                .update_in(cx, |panel, window, cx| {
                    panel.set_key_value_result(result, window, cx);
                })
                .log_err();
        })
        .detach();
    }

    fn on_open_table_structure(
        &mut self,
        action: &OpenTableStructure,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak_tab = self.editor_panel.update(cx, |panel, cx| {
            panel.create_table_structure_tab(
                TableStructureParams {
                    context: action.context.clone(),
                    table_name: action.table_name.clone(),
                },
                window,
                cx,
            )
        });
        if let Some(tab) = weak_tab.upgrade() {
            tab.update(cx, |tab, cx| tab.reload(window, cx));
        }
        cx.notify();
    }

    fn on_new_table(&mut self, action: &NewTable, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.editor_panel.update(cx, |panel, cx| {
            panel.create_new_table_tab(action.context.clone(), window, cx)
        });
        // Loads the connection's flags and types for the type suggestions.
        tab.update(cx, |tab, cx| tab.reload(window, cx));
        cx.notify();
    }

    fn on_refresh_connection_tree(
        &mut self,
        action: &RefreshConnectionTree,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let connection_id = action.connection_id;
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.refresh_connection(connection_id, cx);
        });
    }

    fn on_open_object_ddl(
        &mut self,
        action: &OpenObjectDdl,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak_tab = self.editor_panel.update(cx, |panel, cx| {
            panel.create_object_ddl_tab(
                ObjectDdlParams {
                    kind: action.kind,
                    context: action.context.clone(),
                    object_name: action.object_name.clone(),
                },
                window,
                cx,
            )
        });

        let db_service = database::DatabaseService::global(cx).clone();
        let connection_id = action.context.connection_id;
        let database_name = action.context.database_name.clone();
        let schema_name = action.context.schema_name.clone();
        let object_name = action.object_name.clone();
        let kind = action.kind;
        let activity = ActivityReporter::global(cx).begin(
            t!(
                "shell.activity.loading_ddl",
                connection = action.context.connection_name
            )
            .into_owned(),
        );

        cx.spawn_in(window, async move |_, window| {
            let _activity = activity;
            use database::DatabaseServiceTrait;
            let result = match db_service
                .get_or_create_connection_by_id(connection_id, Some(&database_name))
                .await
            {
                Ok(connection) => {
                    connection
                        .object_ddl(kind, schema_name.as_deref(), &object_name)
                        .await
                }
                Err(e) => Err(e),
            };

            window
                .update(|window, cx| {
                    if let Some(tab) = weak_tab.upgrade() {
                        tab.update(cx, |tab, cx| match result {
                            Ok(ddl) => tab.set_ddl(ddl, cx),
                            Err(e) => tab.set_error(format!("{e:#}"), cx),
                        });
                    }
                    let _ = window;
                })
                .log_err();
        })
        .detach();

        cx.notify();
    }

    fn on_backup_database(
        &mut self,
        action: &BackupDatabase,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::backup::open_backup(action.context.clone(), window, cx);
    }

    fn on_restore_database(
        &mut self,
        action: &RestoreDatabase,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::backup::open_restore(action.context.clone(), window, cx);
    }

    fn on_new_dashboard(&mut self, _: &NewDashboard, window: &mut Window, cx: &mut Context<Self>) {
        crate::editor::dashboard::new_dashboard(self.editor_panel.downgrade(), window, cx);
    }

    fn on_open_dashboard(
        &mut self,
        action: &OpenDashboard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor_panel.update(cx, |panel, cx| {
            panel.open_dashboard_tab(action.dashboard_id, window, cx);
        });
    }

    fn on_add_to_dashboard(
        &mut self,
        action: &AddToDashboard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor_panel.update(cx, |panel, cx| {
            panel.add_result_to_dashboard(action.dashboard_id, window, cx);
        });
    }

    fn on_update_dashboard_panel(
        &mut self,
        _: &UpdateDashboardPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor_panel.update(cx, |panel, cx| {
            panel.update_linked_dashboard_panel(window, cx);
        });
    }

    fn on_open_connection_terminal(
        &mut self,
        action: &OpenConnectionTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let connection = (action.connection_id, action.connection_name.clone());
        self.terminal_panel.update(cx, |panel, cx| {
            panel.open_terminal_for(Some(connection), window, cx)
        });
    }

    fn on_open_process_list(
        &mut self,
        action: &OpenProcessList,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.editor_panel.update(cx, |panel, cx| {
            panel.create_process_list_tab(action.context.clone(), window, cx)
        });
        tab.update(cx, |tab, cx| tab.refresh(window, cx));
    }

    fn on_open_schema_graph(
        &mut self,
        action: &OpenSchemaGraph,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::editor::schema_graph::SchemaGraphParams;

        self.editor_panel.update(cx, |panel, cx| {
            panel.create_schema_graph_tab(
                SchemaGraphParams {
                    context: action.context.clone(),
                },
                window,
                cx,
            )
        });
        cx.notify();
    }

    fn on_new_connection_modal(
        &mut self,
        _: &OpenNewConnectionModal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_new_connection_modal(None, None, window, cx);
    }

    /// Open the new connection dialog, filled in from `prefill` when given.
    /// `prefill` has no id, so saving creates a connection. When it saves a
    /// temporary connection, `replaces_temporary` is that connection's id: the
    /// saved one takes its place in the sidebar and takes over its tabs.
    fn open_new_connection_modal(
        &mut self,
        prefill: Option<ConnectionData>,
        replaces_temporary: Option<i64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Create the modal content outside the builder so we can access it
        let modal_content =
            cx.new(|cx| NewConnectionModal::with_connection_data(window, cx, prefill));
        let content_for_focus = modal_content.clone();

        let sidebar = self.sidebar.clone();
        window.open_dialog(cx, move |modal, _window, _cx| {
            let content_clone = modal_content.clone();

            modal
                .title(SharedString::from(t!("shell.connection_dialog.new_title")))
                .h(gpui::px(700.))
                .w(gpui::px(650.))
                .child(modal_content.clone())
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("test-connection")
                                .label(t!("shell.connection_dialog.test"))
                                .on_click({
                                    let content = content_clone.clone();
                                    move |_, window, cx| {
                                        content.update(cx, |modal, cx| {
                                            modal.test_connection(window, cx);
                                        });
                                    }
                                }),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .child(Button::new("cancel").label(t!("shell.common.cancel")).outline().on_click(
                                    |_, window, cx| {
                                        window.close_dialog(cx);
                                    },
                                ))
                                .child(
                                    DialogAction::new()
                                        .child(Button::new("ok").primary().label(t!("shell.common.save"))),
                                ),
                        ),
                )
                .on_ok({
                    let content = content_clone;
                    let sidebar = sidebar.clone();
                    move |_, window, cx| {
                        if let Some(conn_data) = content.read(cx).get_connection_data(cx) {
                            let app_database = AppDatabase::global(cx).clone();
                            let db_service = database::DatabaseService::global(cx).clone();
                            let sidebar = sidebar.clone();
                            window
                                .spawn(cx, async move |cx| {
                                    let result: anyhow::Result<()> = async {
                                        let connection_id =
                                            app_database.save_connection(&conn_data).await?;
                                        tracing::info!("Connection saved with ID: {connection_id}");
                                        let mut connection_data = conn_data;
                                        connection_data.id = Some(connection_id);
                                        if let Err(error) =
                                            connection_credentials::write_connection(
                                                connection_id,
                                                &connection_data,
                                                cx,
                                            )
                                            .await
                                        {
                                            if let Err(cleanup_error) = app_database
                                                .delete_connection(connection_id)
                                                .await
                                            {
                                                tracing::error!(
                                                    "Failed to remove connection metadata after credential storage failed: {cleanup_error}"
                                                );
                                            }
                                            if let Err(cleanup_error) =
                                                connection_credentials::delete_connection(
                                                    connection_id,
                                                    cx,
                                                )
                                                .await
                                            {
                                                tracing::error!(
                                                    "Failed to remove partially saved credentials: {cleanup_error}"
                                                );
                                            }
                                            return Err(error);
                                        }
                                        if let Some(config) = connection_data.to_connection_config()
                                        {
                                            db_service
                                                .add_connection_config(config.without_secrets())
                                                .await;
                                        }
                                        sidebar.update_in(cx, |panel, _window, cx| {
                                            if let Some(temporary_id) = replaces_temporary {
                                                panel.close_temporary_connection(temporary_id, cx);
                                            }
                                            crate::windows::reload_connections(cx);
                                        })?;
                                        if let Some(temporary_id) = replaces_temporary {
                                            let context = ConnectionContext {
                                                connection_id,
                                                connection_name: connection_data.name.clone(),
                                                db_type: connection_data.db_type,
                                                database_name: String::new(),
                                                schema_name: None,
                                                environment_type: Some(
                                                    connection_data.environment_type,
                                                ),
                                            };
                                            cx.update(|_, cx| {
                                                crate::windows::move_tabs_to_connection(
                                                    temporary_id,
                                                    context,
                                                    cx,
                                                )
                                            })?;
                                        }
                                        Ok(())
                                    }
                                    .await;

                                    cx.update(|window, cx| match result {
                                        Ok(()) => window.push_notification(
                                            (
                                                NotificationType::Success,
                                                SharedString::from(t!("shell.connection_dialog.saved")),
                                            ),
                                            cx,
                                        ),
                                        Err(error) => {
                                            tracing::error!("Failed to save connection: {error:#}");
                                            window.push_notification(
                                                (
                                                    NotificationType::Error,
                                                    SharedString::from(t!(
                                                        "shell.connection_dialog.save_failed",
                                                        error = format!("{error:#}")
                                                    )),
                                                ),
                                                cx,
                                            );
                                        }
                                    })
                                    .log_err();
                                })
                                .detach();
                            true
                        } else {
                            window.push_notification(
                                (
                                    NotificationType::Error,
                                    SharedString::from(t!("shell.connection_dialog.required_fields")),
                                ),
                                cx,
                            );
                            false
                        }
                    }
                })
        });

        // Focus the first input field after the modal opens
        content_for_focus
            .read(cx)
            .focus_handle(cx)
            .focus(window, cx);
    }

    /// The sidebar keeps connections without their secrets, so fetch the
    /// stored ones for this connection first. The dialog is not opened when
    /// that fails: saving it with empty secret fields would delete them.
    fn edit_connection_with_secrets(
        &mut self,
        connection_data: ConnectionData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = database::DatabaseService::global(cx).secret_store();
        cx.spawn_in(window, async move |this, cx| {
            let hydrated =
                connection_credentials::hydrate_connection(store.as_ref(), connection_data).await;
            cx.update(|window, cx| match hydrated {
                Ok(connection_data) => {
                    this.update(cx, |app, cx| {
                        app.open_edit_connection_modal(connection_data, window, cx);
                    })
                    .log_err();
                }
                Err(error) => {
                    tracing::error!("Failed to load connection credentials: {error:#}");
                    window.push_notification(
                        (
                            NotificationType::Error,
                            SharedString::from(t!(
                                "shell.connection_dialog.credentials_failed",
                                error = format!("{error:#}")
                            )),
                        ),
                        cx,
                    );
                }
            })
            .log_err();
        })
        .detach();
    }

    fn open_edit_connection_modal(
        &mut self,
        connection_data: ConnectionData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Create the modal content with existing connection data
        let modal_content = cx.new(|cx| {
            NewConnectionModal::with_connection_data(window, cx, Some(connection_data.clone()))
        });
        let content_for_focus = modal_content.clone();

        let connection_data_clone = connection_data.clone();

        window.open_dialog(cx, move |modal, _window, _cx| {
            let content_clone = modal_content.clone();

            modal
                .title(SharedString::from(t!("shell.connection_dialog.edit_title")))
                .h(gpui::px(700.))
                .w(gpui::px(650.))
                .child(modal_content.clone())
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("test-connection")
                                .label(t!("shell.connection_dialog.test"))
                                .on_click({
                                    let content = content_clone.clone();
                                    move |_, window, cx| {
                                        content.update(cx, |modal, cx| {
                                            modal.test_connection(window, cx);
                                        });
                                    }
                                }),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new("cancel")
                                        .label(t!("shell.common.cancel"))
                                        .outline()
                                        .on_click(|_, window, cx| {
                                            window.close_dialog(cx);
                                        }),
                                )
                                .child(DialogAction::new().child(
                                    Button::new("ok").primary().label(t!("shell.common.save")),
                                )),
                        ),
                )
                .on_ok({
                    let content = content_clone;
                    let conn_data_ref = connection_data_clone.clone();
                    move |_, window, cx| {
                        if let Some(mut conn_data) = content.read(cx).get_connection_data(cx) {
                            let original_id = conn_data_ref.id;
                            conn_data.id = original_id;

                            let app_database = AppDatabase::global(cx).clone();
                            let db_service = database::DatabaseService::global(cx).clone();
                            let before_edit = conn_data_ref.clone();
                            window
                                .spawn(cx, async move |cx| {
                                    let result: anyhow::Result<()> = async {
                                        let connection_id =
                                            app_database.save_connection(&conn_data).await?;
                                        tracing::info!(
                                            "Connection updated with ID: {connection_id}"
                                        );
                                        let mut connection_data = conn_data;
                                        connection_data.id = Some(connection_id);
                                        connection_credentials::write_connection(
                                            connection_id,
                                            &connection_data,
                                            cx,
                                        )
                                        .await?;
                                        if let Some(config) = connection_data.to_connection_config()
                                        {
                                            db_service
                                                .add_connection_config(config.without_secrets())
                                                .await;
                                        }
                                        cx.update(|_, cx| {
                                            crate::object_index::ObjectIndex::forget_if_retargeted(
                                                &before_edit,
                                                &connection_data,
                                                cx,
                                            );
                                            crate::windows::reload_connections(cx)
                                        })?;
                                        Ok(())
                                    }
                                    .await;

                                    cx.update(|window, cx| match result {
                                        Ok(()) => window.push_notification(
                                            (
                                                NotificationType::Success,
                                                SharedString::from(t!(
                                                    "shell.connection_dialog.updated"
                                                )),
                                            ),
                                            cx,
                                        ),
                                        Err(error) => {
                                            tracing::error!(
                                                "Failed to update connection: {error:#}"
                                            );
                                            window.push_notification(
                                                (
                                                    NotificationType::Error,
                                                    SharedString::from(t!(
                                                        "shell.connection_dialog.update_failed",
                                                        error = format!("{error:#}")
                                                    )),
                                                ),
                                                cx,
                                            );
                                        }
                                    })
                                    .log_err();
                                })
                                .detach();
                            true
                        } else {
                            window.push_notification(
                                (
                                    NotificationType::Error,
                                    SharedString::from(t!(
                                        "shell.connection_dialog.required_fields"
                                    )),
                                ),
                                cx,
                            );
                            false
                        }
                    }
                })
        });

        // Focus the first input field after the modal opens
        content_for_focus
            .read(cx)
            .focus_handle(cx)
            .focus(window, cx);
    }

    fn on_commit_changes(
        &mut self,
        _: &CommitChanges,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Delegate commit to the editor panel (which will forward to results panel)
        self.editor_panel.update(cx, |panel, cx| {
            panel.commit_current_changes(window, cx);
        });
    }

    fn on_toggle_row_detail(
        &mut self,
        _: &ToggleRowDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.row_detail
            .update(cx, |row_detail, cx| row_detail.toggle(window, cx));
        cx.notify();
    }

    fn on_rollback_changes(
        &mut self,
        _: &RollbackChanges,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Delegate rollback to the editor panel (which will forward to results panel)
        self.editor_panel.update(cx, |panel, cx| {
            panel.rollback_current_changes(window, cx);
        });
    }

    fn on_rename_tab(&mut self, action: &RenameTab, _window: &mut Window, cx: &mut Context<Self>) {
        // Delegate tab renaming to the editor panel
        self.editor_panel.update(cx, |panel, cx| {
            panel.rename_tab(action.tab_index, &action.new_name, cx);
        });
        cx.notify();
    }

    fn on_toggle_render_whitespace(
        &mut self,
        _: &ToggleRenderWhitespace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_editor_setting(
            "editor.show_whitespace",
            |editor| &mut editor.show_whitespace,
            EditorPanel::set_all_editors_show_whitespace,
            window,
            cx,
        );
    }

    fn on_toggle_word_wrap(
        &mut self,
        _: &ToggleWordWrap,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_editor_setting(
            "editor.word_wrap",
            |editor| &mut editor.word_wrap,
            EditorPanel::set_all_editors_soft_wrap,
            window,
            cx,
        );
    }

    /// Flips the editor setting `setting` points at, saves it as `key` and
    /// gives every query tab's editor the new value through `apply`.
    fn toggle_editor_setting(
        &mut self,
        key: &'static str,
        setting: fn(&mut crate::settings::EditorSettings) -> &mut bool,
        apply: fn(&mut EditorPanel, bool, &mut Window, &mut Context<EditorPanel>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let value = setting(&mut AppSettings::global_mut(cx).settings.editor);
        *value = !*value;
        let new_value = *value;

        let db = AppDatabase::global(cx).clone();
        cx.spawn(async move |_, _| {
            if let Err(error) = db.save_setting(key, &new_value.to_string(), false).await {
                tracing::error!("Failed to save setting {key}: {error}");
            }
        })
        .detach();

        self.editor_panel.update(cx, |panel, cx| {
            apply(panel, new_value, window, cx);
        });
        cx.notify();
    }

    fn on_increase_editor_font_size(
        &mut self,
        _: &IncreaseEditorFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::settings::adjust_editor_font_size(1.0, cx);
        self.save_editor_font_size(cx);
    }

    fn on_decrease_editor_font_size(
        &mut self,
        _: &DecreaseEditorFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::settings::adjust_editor_font_size(-1.0, cx);
        self.save_editor_font_size(cx);
    }

    fn on_reset_editor_font_size(
        &mut self,
        _: &ResetEditorFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::settings::set_editor_font_size(
            crate::settings::EditorSettings::DEFAULT_FONT_SIZE,
            cx,
        );
        self.save_editor_font_size(cx);
    }

    /// Persist the editor font size once the shortcut stops repeating. Each
    /// call replaces the pending save, so held keys write the final size once
    /// and never an older one after a newer one.
    fn save_editor_font_size(&mut self, cx: &mut Context<Self>) {
        let db = AppDatabase::global(cx).clone();
        let font_size = AppSettings::global(cx)
            .settings
            .editor
            .font_size
            .to_string();
        self._save_editor_font_size_task = cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(500))
                .await;
            if let Err(error) = db.save_setting("editor.font_size", &font_size, false).await {
                tracing::error!("Failed to save editor font size: {error}");
            }
        });
    }

    fn on_run_query(&mut self, _: &RunQuery, window: &mut Window, cx: &mut Context<Self>) {
        self.editor_panel.update(cx, |panel, cx| {
            panel.on_run_query(window, cx);
        });
    }

    fn on_explain_query(&mut self, _: &ExplainQuery, window: &mut Window, cx: &mut Context<Self>) {
        self.editor_panel.update(cx, |panel, cx| {
            panel.on_explain_query(ExplainMode::Estimated, window, cx);
        });
    }

    fn on_explain_analyze_query(
        &mut self,
        _: &ExplainAnalyzeQuery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor_panel.update(cx, |panel, cx| {
            panel.on_explain_query(ExplainMode::Analyze, window, cx);
        });
    }

    fn on_connect_to_connection(
        &mut self,
        action: &ConnectToConnection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let connection_id = action.connection_id;
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.expand_connection(connection_id, window, cx);
        });
    }

    fn on_toggle_command_palette(
        &mut self,
        _: &ToggleCommandPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.command_palette.update(cx, |palette, cx| {
            palette.toggle(PaletteMode::Commands, window, cx);
        });
    }

    fn on_go_to_table(&mut self, _: &GoToTable, window: &mut Window, cx: &mut Context<Self>) {
        self.command_palette.update(cx, |palette, cx| {
            palette.toggle(PaletteMode::Objects, window, cx);
        });
    }
}

impl Focusable for BlancoApp {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for BlancoApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let row_detail_open = self.row_detail.read(cx).is_open();
        div()
            .track_focus(&self.focus_handle)
            .key_context("BlancoApp")
            .flex()
            .flex_col()
            .on_action(cx.listener(Self::on_quit))
            .on_action(|_: &CheckForUpdates, _, cx| app_update::check_for_updates(cx))
            .on_action(cx.listener(Self::on_close_window))
            .on_action(cx.listener(Self::on_move_tab_to_new_window))
            .on_action(cx.listener(Self::toggle_sidebar))
            .on_action(cx.listener(Self::on_settings))
            .on_action(cx.listener(Self::on_open_terminal))
            .on_action(cx.listener(Self::on_create_new_query_tab))
            .on_action(cx.listener(|_, _: &OpenThemesFolder, _, cx| {
                let dir = crate::custom_themes::themes_dir();
                if let Err(error) = std::fs::create_dir_all(&dir) {
                    tracing::error!("Failed to create {}: {error}", dir.display());
                }
                cx.open_with_system(&dir);
            }))
            .on_action(cx.listener(Self::on_refresh_connection_tree))
            .on_action(cx.listener(Self::on_create_new_script_tab))
            .on_action(cx.listener(Self::on_open_table_structure))
            .on_action(cx.listener(Self::on_open_object_ddl))
            .on_action(cx.listener(Self::on_open_schema_graph))
            .on_action(cx.listener(Self::on_new_table))
            .on_action(cx.listener(Self::on_open_process_list))
            .on_action(cx.listener(Self::on_open_connection_terminal))
            .on_action(cx.listener(Self::on_new_dashboard))
            .on_action(cx.listener(Self::on_open_dashboard))
            .on_action(cx.listener(Self::on_add_to_dashboard))
            .on_action(cx.listener(Self::on_update_dashboard_panel))
            .on_action(cx.listener(Self::on_backup_database))
            .on_action(cx.listener(Self::on_restore_database))
            .on_action(cx.listener(Self::on_new_connection_modal))
            .on_action(cx.listener(Self::on_new_snippet))
            .on_action(cx.listener(Self::on_commit_changes))
            .on_action(cx.listener(Self::on_toggle_row_detail))
            .on_action(cx.listener(Self::on_rollback_changes))
            .on_action(cx.listener(Self::on_rename_tab))
            .on_action(cx.listener(Self::on_open_snippet_editor))
            .on_action(cx.listener(Self::on_refresh_snippets))
            .on_action(cx.listener(Self::on_activate_editor_tab))
            .on_action(cx.listener(Self::on_close_active_tab))
            .on_action(cx.listener(Self::on_rename_snippet))
            // The editor and its results handle these themselves while they
            // have focus. They reach here from elsewhere, such as the command
            // palette after it gives focus back to the sidebar, and go to the
            // active tab.
            .on_action(cx.listener(|this, _: &FormatQuery, window, cx| {
                this.editor_panel
                    .update(cx, |panel, cx| panel.format_current_query(window, cx));
            }))
            .on_action(cx.listener(|this, _: &ToggleLineComment, window, cx| {
                this.editor_panel
                    .update(cx, |panel, cx| panel.toggle_line_comment(window, cx));
            }))
            .on_action(cx.listener(|this, _: &UpperCaseKeywords, window, cx| {
                this.editor_panel.update(cx, |panel, cx| {
                    panel.change_keyword_case(KeywordCase::Upper, window, cx)
                });
            }))
            .on_action(cx.listener(|this, _: &LowerCaseKeywords, window, cx| {
                this.editor_panel.update(cx, |panel, cx| {
                    panel.change_keyword_case(KeywordCase::Lower, window, cx)
                });
            }))
            .on_action(cx.listener(|this, _: &ToggleFilterBar, window, cx| {
                this.with_active_results(cx, |panel, cx| panel.toggle_filter_bar(window, cx));
            }))
            .on_action(cx.listener(|this, _: &ClearCompareSelection, _, cx| {
                this.with_active_results(cx, |panel, cx| panel.clear_compare_selection(cx));
            }))
            .on_action(cx.listener(|this, _: &CopyAsCSV, window, cx| {
                this.with_active_results(cx, |panel, cx| panel.copy_selected_as("csv", window, cx));
            }))
            .on_action(cx.listener(|this, _: &CopyAsTSV, window, cx| {
                this.with_active_results(cx, |panel, cx| panel.copy_selected_as("tsv", window, cx));
            }))
            .on_action(cx.listener(|this, _: &CopyAsJSON, window, cx| {
                this.with_active_results(cx, |panel, cx| {
                    panel.copy_selected_as("json", window, cx)
                });
            }))
            .on_action(cx.listener(|this, _: &CopyAsSQL, window, cx| {
                this.with_active_results(cx, |panel, cx| panel.copy_selected_as("sql", window, cx));
            }))
            .on_action(cx.listener(|this, _: &CopyAsVALUES, window, cx| {
                this.with_active_results(cx, |panel, cx| {
                    panel.copy_selected_as("values", window, cx)
                });
            }))
            .on_action(cx.listener(|this, _: &CopyAsMarkdown, window, cx| {
                this.with_active_results(cx, |panel, cx| {
                    panel.copy_selected_as("markdown", window, cx)
                });
            }))
            .on_action(cx.listener(|this, _: &CopyAsHTML, window, cx| {
                this.with_active_results(cx, |panel, cx| {
                    panel.copy_selected_as("html", window, cx)
                });
            }))
            .on_action(cx.listener(|this, _: &ExportAsCSV, window, cx| {
                this.with_active_results(cx, |panel, cx| {
                    panel.export_selected_as("csv", window, cx)
                });
            }))
            .on_action(cx.listener(|this, _: &ExportAsTSV, window, cx| {
                this.with_active_results(cx, |panel, cx| {
                    panel.export_selected_as("tsv", window, cx)
                });
            }))
            .on_action(cx.listener(|this, _: &ExportAsJSON, window, cx| {
                this.with_active_results(cx, |panel, cx| {
                    panel.export_selected_as("json", window, cx)
                });
            }))
            .on_action(cx.listener(|this, _: &ExportAsSQL, window, cx| {
                this.with_active_results(cx, |panel, cx| {
                    panel.export_selected_as("sql", window, cx)
                });
            }))
            .on_action(cx.listener(|this, _: &ExportAsMarkdown, window, cx| {
                this.with_active_results(cx, |panel, cx| {
                    panel.export_selected_as("markdown", window, cx)
                });
            }))
            .on_action(cx.listener(|this, _: &ExportAsHTML, window, cx| {
                this.with_active_results(cx, |panel, cx| {
                    panel.export_selected_as("html", window, cx)
                });
            }))
            .on_action(cx.listener(|this, _: &CloseOtherTabs, window, cx| {
                this.close_tabs(CloseScope::Others, window, cx)
            }))
            .on_action(cx.listener(|this, _: &CloseTabsToTheLeft, window, cx| {
                this.close_tabs(CloseScope::Left, window, cx)
            }))
            .on_action(cx.listener(|this, _: &CloseTabsToTheRight, window, cx| {
                this.close_tabs(CloseScope::Right, window, cx)
            }))
            .on_action(cx.listener(|this, _: &CloseAllTabs, window, cx| {
                this.close_tabs(CloseScope::All, window, cx)
            }))
            .on_action(cx.listener(Self::on_open_sql_file))
            .on_action(cx.listener(Self::on_save_tab))
            .on_action(cx.listener(Self::on_save_tab_as))
            .on_action(cx.listener(Self::on_run_sql_file))
            .on_action(cx.listener(Self::on_switch_theme))
            .on_action(cx.listener(Self::on_toggle_render_whitespace))
            .on_action(cx.listener(Self::on_toggle_word_wrap))
            .on_action(cx.listener(Self::on_increase_editor_font_size))
            .on_action(cx.listener(Self::on_decrease_editor_font_size))
            .on_action(cx.listener(Self::on_reset_editor_font_size))
            .on_action(cx.listener(Self::on_run_query))
            .on_action(cx.listener(Self::on_explain_query))
            .on_action(cx.listener(Self::on_explain_analyze_query))
            .on_action(cx.listener(Self::on_connect_to_connection))
            .on_action(cx.listener(Self::on_toggle_command_palette))
            .on_action(cx.listener(Self::on_go_to_table))
            .on_action(cx.listener(Self::on_import_connections))
            .on_action(cx.listener(Self::on_export_connections))
            .on_action(cx.listener(Self::on_open_database_file))
            .on_action(cx.listener(Self::on_new_sqlite_database))
            .on_action(cx.listener(Self::on_new_duckdb_database))
            .on_action(cx.listener(Self::on_new_query_tab))
            .on_action(cx.listener(Self::on_activate_next_tab))
            .on_action(cx.listener(Self::on_activate_previous_tab))
            .on_action(cx.listener(Self::on_toggle_results))
            .on_action(cx.listener(Self::on_toggle_focus_editor_results))
            .on_action(cx.listener(Self::on_cancel_query))
            .on_action(cx.listener(Self::on_import_table_data))
            .on_action(cx.listener(Self::on_export_table_data))
            .on_action(cx.listener(Self::on_refresh_connections))
            .drag_over::<ExternalPaths>(|style, _, _, cx| style.bg(cx.theme().drop_target))
            // A SQLite or DuckDB database opens as a connection; any other
            // file is SQL for the editor.
            .on_drop(cx.listener(|app, paths: &ExternalPaths, window, cx| {
                let (databases, sql_files): (Vec<_>, Vec<_>) = paths
                    .paths()
                    .iter()
                    .cloned()
                    .partition(|path| database_file::database_file_type(path).is_some());
                for path in &databases {
                    app.open_database_file(path, window, cx);
                }
                if !sql_files.is_empty() {
                    app.editor_panel.update(cx, |panel, cx| {
                        panel.open_dropped_sql_files(sql_files, window, cx)
                    });
                }
            }))
            .on_action(cx.listener(Self::on_reopen_closed_tab))
            .on_action(cx.listener(Self::on_show_query_in_new_tab))
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            // Title bar
            .child(self.render_title_bar(window, cx))
            // Main content area: the cards, inset from the window edges. The
            // vertical insets are kept minimal so the cards sit close under the
            // title bar and just above the status bar; only the sides and the
            // split between the cards get the full gap.
            .child(
                div()
                    .flex()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .overflow_hidden()
                    .px(PANEL_GAP)
                    .pb(px(2.))
                    .pt(px(1.))
                    .child(self.render_sidebar_rail(cx))
                    .child(
                        div().flex_1().min_w_0().h_full().child(
                            h_resizable("main-layout")
                                .with_state(&self.main_resize_state)
                                // The cards draw their own borders, so the handle
                                // only needs to stay draggable; its line would
                                // otherwise float in the gutter and overshoot the
                                // rounded corners.
                                .invisible_handles()
                                // Left side: the sidebar body next to the rail
                                .child(self.render_sidebar_panel(cx))
                                // Main panel
                                .child(
                                    resizable_panel().child(
                                        div()
                                            .size_full()
                                            // The other half of the gap comes from
                                            // the sidebar body. While collapsed
                                            // the rail's margin is the whole gap.
                                            .when(!self.sidebar_collapsed, |this| {
                                                this.pl(PANEL_GAP / 2.)
                                            })
                                            .when(row_detail_open, |this| this.pr(PANEL_GAP / 2.))
                                            .child(self.render_editor_area(cx)),
                                    ),
                                )
                                .child(self.render_row_detail_panel(cx)),
                        ),
                    ),
            )
            // Status bar pinned to the bottom, spanning the full window width.
            .child(self.render_status_bar(cx))
            .child(self.command_palette.clone())
    }
}

/// Width over height of `images/blanco.svg` (2304x512).
const LOGO_ASPECT_RATIO: f32 = 4.5;

/// Height of the boxed controls in the title bar: the palette trigger and
/// the update button.
const TITLE_BAR_FIELD_HEIGHT: gpui::Pixels = px(26.);

/// The title bar centers its children above its bottom border, but the themes
/// paint that border in the background colour and the cards start 1px below
/// it, so the band the boxed controls visibly sit in reaches 2px further down.
/// Half of that recenters them.
const TITLE_BAR_FIELD_OFFSET: gpui::Pixels = px(1.);

/// Bind the app's keys and install its menus. Called once at startup.
pub(crate) fn init_menus(cx: &mut App) {
    // User-customizable shortcuts, resolved from settings (defaults overlaid
    // with any user overrides).
    let settings = AppSettings::global(cx).settings.clone();
    let bindings = crate::keybindings::customizable_key_bindings(&settings, cx);
    cx.bind_keys(bindings);

    // Quit is platform-fixed and not user-configurable.
    cx.bind_keys([
        #[cfg(target_os = "macos")]
        gpui::KeyBinding::new("cmd-q", Quit, None),
        #[cfg(not(target_os = "macos"))]
        gpui::KeyBinding::new("alt-f4", CloseWindow, None),
    ]);

    // Results-table cell editing. "DataTable" is the table's own key context;
    // "CellEditor" wraps the inline cell input, so its bindings win over the
    // table's tab -> SelectNextColumn while an edit is in flight (the input's
    // own tab -> IndentInline binding matches first but is unhandled for
    // single-line inputs, so the keystroke falls through to these).
    cx.bind_keys([
        gpui::KeyBinding::new("enter", StartCellEdit, Some("DataTable")),
        gpui::KeyBinding::new("f2", StartCellEdit, Some("DataTable")),
        gpui::KeyBinding::new("tab", EditNextCell, Some("CellEditor")),
        gpui::KeyBinding::new("shift-tab", EditPrevCell, Some("CellEditor")),
        // The row detail panel's fields are text areas, which leave alt-up
        // and alt-down unbound.
        gpui::KeyBinding::new(
            "alt-down",
            RowDetailNextRow,
            Some(crate::results_panel::ROW_DETAIL_CONTEXT),
        ),
        gpui::KeyBinding::new(
            "alt-up",
            RowDetailPreviousRow,
            Some(crate::results_panel::ROW_DETAIL_CONTEXT),
        ),
        crate::keybindings::host_key_binding(
            "secondary-r",
            ToggleCellExpression,
            Some("CellEditor"),
            cx,
        ),
        crate::keybindings::host_key_binding(
            "secondary-r",
            ToggleCellExpression,
            Some("ExpandedCellEditor"),
            cx,
        ),
        crate::keybindings::host_key_binding(
            "secondary-r",
            ToggleCellExpression,
            Some(crate::results_panel::ROW_DETAIL_CONTEXT),
            cx,
        ),
        // The binary viewer holds no input whose own escape binding would
        // reach the overlay, and the pair editor may have none focused.
        gpui::KeyBinding::new(
            "escape",
            gpui_component::input::Escape,
            Some("CellOverlayEditor"),
        ),
    ]);

    // Adding and removing conditions in the result filter bar.
    cx.bind_keys(crate::results_panel::filter_bar::key_bindings());

    // Clipboard shortcuts inside a terminal tab. Plain ctrl-c/ctrl-v must reach
    // the shell (interrupt, literal), so the shifted chords copy and paste.
    // tab/shift-tab are bound to focus navigation on the Root context, which
    // would win over the terminal's raw key handler; re-bind them here so they
    // reach the program (Claude Code cycles modes with shift-tab, TUIs use tab).
    cx.bind_keys([
        gpui::KeyBinding::new(
            "tab",
            blanco_terminal::view::SendKeystroke("tab".into()),
            Some("Terminal"),
        ),
        gpui::KeyBinding::new(
            "shift-tab",
            blanco_terminal::view::SendKeystroke("shift-tab".into()),
            Some("Terminal"),
        ),
        gpui::KeyBinding::new(
            "ctrl-shift-c",
            blanco_terminal::view::Copy,
            Some("Terminal"),
        ),
        gpui::KeyBinding::new(
            "ctrl-shift-v",
            blanco_terminal::view::Paste,
            Some("Terminal"),
        ),
        gpui::KeyBinding::new(
            "shift-insert",
            blanco_terminal::view::Paste,
            Some("Terminal"),
        ),
        gpui::KeyBinding::new(
            "ctrl-shift-a",
            blanco_terminal::view::SelectAll,
            Some("Terminal"),
        ),
        gpui::KeyBinding::new(
            "ctrl-shift-k",
            blanco_terminal::view::ClearScrollback,
            Some("Terminal"),
        ),
        #[cfg(target_os = "macos")]
        gpui::KeyBinding::new("cmd-c", blanco_terminal::view::Copy, Some("Terminal")),
        #[cfg(target_os = "macos")]
        gpui::KeyBinding::new("cmd-v", blanco_terminal::view::Paste, Some("Terminal")),
        #[cfg(target_os = "macos")]
        gpui::KeyBinding::new(
            "cmd-k",
            blanco_terminal::view::ClearScrollback,
            Some("Terminal"),
        ),
    ]);

    set_menus(cx);
}

/// Hand the menus to the platform, and on Linux and Windows to the app menu
/// bar. Done again when the language changes, since both keep their labels.
pub(crate) fn set_menus(cx: &mut App) {
    cx.set_menus(build_menu());

    if !cfg!(target_os = "macos") {
        let menu = build_menu().into_iter().map(|menu| menu.owned()).collect();
        GlobalState::global_mut(cx).set_app_menus(menu);
    }
}

fn build_menu() -> Vec<Menu> {
    // macOS always shows the first menu as the application menu, titled with
    // the app's name, and that is where Settings and Quit belong there.
    let mut file_items = vec![
        MenuItem::action(t!("menu.new_window"), NewWindow),
        MenuItem::separator(),
        MenuItem::submenu(Menu {
            name: t!("menu.new").into(),
            items: vec![
                MenuItem::action(t!("menu.new_sqlite_database"), NewSqliteDatabase),
                MenuItem::action(t!("menu.new_duckdb_database"), NewDuckdbDatabase),
            ],
            disabled: false,
        }),
        MenuItem::submenu(Menu {
            name: t!("menu.open").into(),
            items: vec![MenuItem::action(
                t!("menu.open_database_file"),
                OpenDatabaseFile,
            )],
            disabled: false,
        }),
        MenuItem::action(t!("menu.save"), SaveTab),
        MenuItem::action(t!("menu.save_as"), SaveTabAs),
        MenuItem::separator(),
        MenuItem::action(t!("menu.new_connection"), OpenNewConnectionModal),
        MenuItem::action(t!("menu.import_connections"), ImportConnections),
        MenuItem::action(t!("menu.export_connections"), ExportConnections),
        MenuItem::action(t!("menu.toggle_terminal"), OpenTerminal),
        MenuItem::action(t!("menu.new_snippet"), NewSnippet),
        MenuItem::separator(),
        MenuItem::action(t!("menu.close_window"), CloseWindow),
    ];
    let mut menus = Vec::new();
    if cfg!(target_os = "macos") {
        menus.push(Menu {
            name: "Blanco".into(),
            items: vec![
                MenuItem::action(t!("menu.settings_dialog"), OpenSettings),
                MenuItem::action(t!("menu.check_for_updates_dialog"), CheckForUpdates),
                MenuItem::separator(),
                MenuItem::action(t!("menu.quit_blanco"), Quit),
            ],
            disabled: false,
        });
    } else {
        file_items.extend([
            MenuItem::action(t!("menu.settings"), OpenSettings),
            MenuItem::action(t!("menu.check_for_updates"), CheckForUpdates),
            MenuItem::separator(),
            MenuItem::action(t!("menu.quit"), Quit),
        ]);
    }
    menus.extend([
        Menu {
            name: t!("menu.file").into(),
            items: file_items,
            disabled: false,
        },
        Menu {
            name: t!("menu.edit").into(),
            items: vec![
                MenuItem::action(t!("menu.undo"), gpui_component::input::Undo),
                MenuItem::action(t!("menu.redo"), gpui_component::input::Redo),
                MenuItem::separator(),
                MenuItem::action(t!("menu.cut"), gpui_component::input::Cut),
                MenuItem::action(t!("menu.copy"), gpui_component::input::Copy),
                MenuItem::action(t!("menu.paste"), gpui_component::input::Paste),
                MenuItem::separator(),
                MenuItem::action(t!("menu.select_all"), gpui_component::input::SelectAll),
                MenuItem::separator(),
                MenuItem::action(
                    t!("settings.keybindings.actions.ToggleLineComment"),
                    ToggleLineComment,
                ),
            ],
            disabled: false,
        },
        Menu {
            name: t!("menu.view").into(),
            items: vec![
                MenuItem::action(t!("menu.render_whitespace"), ToggleRenderWhitespace),
                MenuItem::action(t!("menu.word_wrap"), ToggleWordWrap),
                MenuItem::separator(),
                MenuItem::action(t!("menu.increase_editor_font_size"), IncreaseEditorFontSize),
                MenuItem::action(t!("menu.decrease_editor_font_size"), DecreaseEditorFontSize),
                MenuItem::action(t!("menu.reset_editor_font_size"), ResetEditorFontSize),
                MenuItem::separator(),
                MenuItem::action(t!("menu.row_detail"), ToggleRowDetail),
            ],
            disabled: false,
        },
    ]);
    menus
}

/// Show one queued MCP request with `show` and pass the user's answer to the
/// waiting tool call. A caller that gave up while queued is skipped, and one
/// that gives up while the dialog is open leaves it up, marked abandoned,
/// until the user closes it. False once the window is gone.
async fn ask_user<A: Refusal + 'static>(
    weak_app: &gpui::WeakEntity<BlancoApp>,
    cx: &mut gpui::AsyncWindowContext,
    reply: channel::Sender<A>,
    show: impl FnOnce(
        &mut BlancoApp,
        ConfirmReply<A>,
        Rc<Cell<bool>>,
        &mut Window,
        &mut Context<BlancoApp>,
    ),
) -> bool {
    if reply.is_closed() {
        return true;
    }
    let (answer_sender, answer_receiver) = channel::bounded(1);
    let abandoned = Rc::new(Cell::new(false));
    if weak_app
        .update_in(cx, |app, window, cx| {
            show(
                app,
                ConfirmReply::new(answer_sender),
                abandoned.clone(),
                window,
                cx,
            );
        })
        .is_err()
    {
        return false;
    }
    let answer = smol::future::or(
        async {
            Some(
                answer_receiver
                    .recv()
                    .await
                    .unwrap_or_else(|_| A::refusal()),
            )
        },
        async {
            reply.closed().await;
            None
        },
    )
    .await;
    match answer {
        Some(answer) => {
            if reply.try_send(answer).is_err() {
                tracing::warn!("An MCP confirmation arrived after the tool call gave up");
            }
            true
        }
        None => {
            // Closing it from here could pop a dialog the user opened on
            // top, so it stays up with its buttons disabled until they
            // dismiss it.
            abandoned.set(true);
            if weak_app
                .update_in(cx, |_, window, _| window.refresh())
                .is_err()
            {
                return false;
            }
            answer_receiver.recv().await.ok();
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_harness::FullAppHarness;
    use gpui::{TestAppContext, VisualTestContext};

    #[gpui::test]
    async fn test_sidebar_rail_reopens_and_collapses(cx: &mut TestAppContext) {
        let harness = FullAppHarness::new(cx);
        let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
        let app = harness.app;

        cx.update(|window, cx| {
            let handle = app.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
            window.dispatch_action(Box::new(ToggleSidebar), cx);
        });
        cx.run_until_parked();
        assert!(app.read_with(&cx, |app, _| app.sidebar_collapsed()));

        app.update(&mut cx, |app, cx| {
            app.select_sidebar_tab(SidebarTab::History, cx)
        });
        cx.run_until_parked();
        app.read_with(&cx, |app, _| {
            assert!(
                !app.sidebar_collapsed(),
                "clicking a rail icon should re-open"
            );
            assert_eq!(app.sidebar_tab(), SidebarTab::History);
        });

        app.update(&mut cx, |app, cx| {
            app.select_sidebar_tab(SidebarTab::History, cx)
        });
        cx.run_until_parked();
        app.read_with(&cx, |app, _| {
            assert!(
                app.sidebar_collapsed(),
                "clicking the active icon should collapse"
            );
            assert_eq!(app.sidebar_tab(), SidebarTab::History);
        });

        app.update(&mut cx, |app, cx| {
            app.select_sidebar_tab(SidebarTab::Snippets, cx)
        });
        cx.run_until_parked();
        app.read_with(&cx, |app, _| {
            assert!(!app.sidebar_collapsed());
            assert_eq!(app.sidebar_tab(), SidebarTab::Snippets);
        });
    }

    #[gpui::test]
    async fn test_new_table_opens_a_structure_tab_creating_a_table(cx: &mut TestAppContext) {
        let harness = FullAppHarness::new(cx);
        let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
        let editor_panel = harness.editor_panel(&cx);
        let app = harness.app;
        let context = editor_panel.read_with(&cx, |panel, cx| {
            panel
                .active_context(cx)
                .expect("the harness tab has a context")
        });

        cx.update(|window, cx| {
            let handle = app.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
            window.dispatch_action(Box::new(NewTable { context }), cx);
        });
        cx.run_until_parked();

        let tab = editor_panel
            .read_with(&cx, |panel, _| panel.active_structure_tab())
            .expect("a structure tab should be active");
        tab.read_with(&cx, |tab, _| {
            assert!(tab.is_creating());
            assert_eq!(tab.title, "New table");
        });
    }

    /// Editor actions run from outside the editor, as the command palette
    /// does after giving focus back to the sidebar, reach the active tab.
    #[gpui::test]
    async fn test_editor_actions_reach_the_active_tab_without_focus(cx: &mut TestAppContext) {
        let harness = FullAppHarness::new(cx);
        let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
        let editor_panel = harness.editor_panel(&cx);
        let app = harness.app;

        let text = |cx: &mut VisualTestContext| {
            editor_panel.read_with(cx, |panel, cx| {
                let tab = panel.active_query_tab().expect("a query tab");
                tab.editor.read(cx).text().to_string()
            })
        };
        editor_panel.update_in(&mut cx, |panel, window, cx| {
            let tab = panel.active_query_tab().expect("a query tab");
            tab.editor.update(cx, |state, cx| {
                state.set_value("select 1 from t", window, cx)
            });
        });

        // Focus is on the app, outside the editor panel.
        cx.update(|window, cx| {
            let handle = app.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
            window.dispatch_action(Box::new(UpperCaseKeywords), cx);
        });
        cx.run_until_parked();
        assert_eq!(text(&mut cx), "SELECT 1 FROM t");
    }

    #[gpui::test]
    async fn test_open_tabs_panel_groups_tabs_by_connection(cx: &mut TestAppContext) {
        let harness = FullAppHarness::new(cx);
        let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
        let app = harness.app;

        app.update(&mut cx, |app, cx| {
            app.select_sidebar_tab(SidebarTab::OpenTabs, cx)
        });
        cx.update(|window, cx| {
            let handle = app.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
            window.dispatch_action(Box::new(OpenSettings), cx);
        });
        cx.run_until_parked();

        let groups = app.read_with(&cx, |app, cx| {
            app.open_tabs_panel().read(cx).group_titles(cx)
        });
        assert_eq!(
            groups.len(),
            2,
            "one connection group and Other: {groups:?}"
        );
        assert!(groups[0].0.is_some());
        assert_eq!(groups[0].1, vec!["Test Query".to_string()]);
        assert_eq!(groups[1].0, None, "the settings tab has no connection");
        assert_eq!(groups[1].1.len(), 1);
    }

    #[gpui::test]
    async fn test_open_tabs_panel_scrolls_to_the_active_tab(cx: &mut TestAppContext) {
        let harness = FullAppHarness::new(cx);
        let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
        let editor_panel = harness.editor_panel(&cx);
        let app = harness.app;

        app.update(&mut cx, |app, cx| {
            app.select_sidebar_tab(SidebarTab::OpenTabs, cx)
        });
        editor_panel.update_in(&mut cx, |panel, window, cx| {
            let context = panel
                .active_context(cx)
                .expect("the harness tab has a context");
            for number in 0..60 {
                panel.create_and_add_tab_with_connection(
                    window,
                    TabCreationParams {
                        title: format!("Query {number}"),
                        content: None,
                        db_id: None,
                        last_run_at: None,
                        context: context.clone(),
                    },
                    cx,
                );
            }
            panel.activate_tab(0, window, cx);
        });
        cx.run_until_parked();
        let at_top = app.read_with(&cx, |app, cx| {
            app.open_tabs_panel().read(cx).scroll_offset_y()
        });
        assert_eq!(at_top, gpui::px(0.));

        editor_panel.update_in(&mut cx, |panel, window, cx| {
            panel.activate_tab(60, window, cx)
        });
        cx.run_until_parked();
        let scrolled = app.read_with(&cx, |app, cx| {
            app.open_tabs_panel().read(cx).scroll_offset_y()
        });
        assert!(
            scrolled < gpui::px(0.),
            "the list should scroll down to the last tab, offset {scrolled:?}"
        );
    }

    /// The close button sits inside a row, or a tab of the strip, that
    /// activates its tab on click, so closing must not count as that click.
    #[gpui::test]
    async fn test_closing_another_tab_keeps_the_active_tab(cx: &mut TestAppContext) {
        let harness = FullAppHarness::new(cx);
        let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
        let editor_panel = harness.editor_panel(&cx);
        let app = harness.app;

        app.update(&mut cx, |app, cx| {
            app.select_sidebar_tab(SidebarTab::OpenTabs, cx)
        });
        editor_panel.update_in(&mut cx, |panel, window, cx| {
            let context = panel
                .active_context(cx)
                .expect("the harness tab has a context");
            for title in ["a", "b", "c", "d", "e"] {
                panel.create_and_add_tab_with_connection(
                    window,
                    TabCreationParams {
                        title: title.into(),
                        content: None,
                        db_id: None,
                        last_run_at: None,
                        context: context.clone(),
                    },
                    cx,
                );
            }
            panel.activate_tab(2, window, cx);
        });
        cx.run_until_parked();
        // Without saved connections the app starts behind a dialog.
        cx.update(|window, cx| window.close_all_dialogs(cx));
        cx.run_until_parked();

        // One tab after the active one and one before it, from each place.
        // The list shows a row's button only while the row is hovered.
        for (hovered, selector, remaining) in [
            (
                Some("open-tab-4"),
                "open-tab-close-4",
                vec!["Test Query", "a", "b", "c", "e"],
            ),
            (
                Some("open-tab-1"),
                "open-tab-close-1",
                vec!["Test Query", "b", "c", "e"],
            ),
            (None, "close-tab-2", vec!["Test Query", "b", "e"]),
            (None, "close-tab-0", vec!["b", "e"]),
        ] {
            if let Some(row) = hovered {
                let row = cx
                    .debug_bounds(row)
                    .unwrap_or_else(|| panic!("{row} should be drawn"))
                    .center();
                cx.simulate_mouse_move(row, None, gpui::Modifiers::none());
                cx.run_until_parked();
            }
            let button = cx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} should be drawn"))
                .center();
            cx.simulate_click(button, gpui::Modifiers::none());
            cx.run_until_parked();
            editor_panel.read_with(&cx, |panel, cx| {
                let titles = panel.tab_titles(cx);
                assert_eq!(titles, remaining, "after {selector}");
                assert_eq!(titles[panel.active_tab_index()], "b", "after {selector}");
            });
        }
    }

    #[gpui::test]
    async fn test_editor_font_size_actions_step_clamp_and_reset(cx: &mut TestAppContext) {
        use crate::settings::EditorSettings;

        let harness = FullAppHarness::new(cx);
        let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
        let app = harness.app;
        let font_size = |cx: &VisualTestContext| {
            cx.read(|cx| AppSettings::global(cx).settings.editor.font_size)
        };
        let dispatch = |action: Box<dyn gpui::Action>, cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                let handle = app.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
                window.dispatch_action(action, cx);
            });
            cx.run_until_parked();
        };

        assert_eq!(font_size(&cx), EditorSettings::DEFAULT_FONT_SIZE);
        dispatch(Box::new(IncreaseEditorFontSize), &mut cx);
        assert_eq!(font_size(&cx), EditorSettings::DEFAULT_FONT_SIZE + 1.0);

        for _ in 0..40 {
            dispatch(Box::new(DecreaseEditorFontSize), &mut cx);
        }
        assert_eq!(font_size(&cx), EditorSettings::MIN_FONT_SIZE);

        dispatch(Box::new(ResetEditorFontSize), &mut cx);
        assert_eq!(font_size(&cx), EditorSettings::DEFAULT_FONT_SIZE);
    }

    fn request_write_confirmation(
        app: &Entity<BlancoApp>,
        sql: &str,
        cx: &mut VisualTestContext,
    ) -> channel::Receiver<WriteAnswer> {
        let (reply, receiver) = channel::bounded(1);
        let confirmation = WriteConfirmation {
            connection_name: "test".into(),
            database_name: "main".into(),
            environment: None,
            language: "sql",
            sql: sql.to_string(),
            rememberable_kinds: vec!["DELETE".to_string()],
        };
        app.update_in(cx, |app, window, cx| {
            app.handle_mcp_request(
                McpRequest::ConfirmWrite {
                    confirmation,
                    reply,
                },
                window,
                cx,
            );
        });
        cx.run_until_parked();
        receiver
    }

    fn dismiss_dialog(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.close_dialog(cx));
        cx.run_until_parked();
    }

    fn has_dialog(cx: &mut VisualTestContext) -> bool {
        cx.update(|window, cx| window.has_active_dialog(cx))
    }

    /// A write confirmation that arrives while Blanco is in the background
    /// posts a system notification, and clicking it brings the window forward.
    #[gpui::test]
    async fn test_mcp_write_confirmation_notifies_when_in_background(cx: &mut TestAppContext) {
        let harness = FullAppHarness::new(cx);
        cx.update(|cx| cx.set_app_identity(crate::windows::APP_ID, "Blanco"));
        let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
        let app = harness.app;
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.close_all_dialogs(cx);
            window.activate_window();
        });
        cx.run_until_parked();

        let focused = request_write_confirmation(&app, "DELETE FROM a", &mut cx);
        assert!(
            cx.shown_system_notifications().is_empty(),
            "the dialog is already in front of the user"
        );
        dismiss_dialog(&mut cx);
        assert_eq!(focused.try_recv(), Ok(WriteAnswer::Refuse));

        cx.deactivate_window();
        let _background = request_write_confirmation(&app, "DELETE FROM b", &mut cx);
        let shown = cx.shown_system_notifications();
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].tag, MCP_CONFIRMATION_NOTIFICATION_TAG);
        assert_eq!(shown[0].body, "test / main");
        assert!(shown[0].actions.is_empty());
        assert!(!cx.update(|window, _| window.is_window_active()));

        cx.simulate_system_notification_response(gpui::SystemNotificationResponse {
            tag: MCP_CONFIRMATION_NOTIFICATION_TAG.into(),
            action_id: None,
        });
        cx.run_until_parked();
        assert!(cx.update(|window, _| window.is_window_active()));
        assert!(
            has_dialog(&mut cx),
            "the write is still answered in the dialog"
        );
    }

    fn click(selector: &'static str, cx: &mut VisualTestContext) {
        let button = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("the dialog shows {selector}"))
            .center();
        cx.simulate_click(button, gpui::Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_every_mcp_write_button_answers_and_closes_the_dialog(cx: &mut TestAppContext) {
        let harness = FullAppHarness::new(cx);
        let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
        let app = harness.app;
        cx.run_until_parked();
        cx.update(|window, cx| window.close_all_dialogs(cx));

        for (button, expected) in [
            ("mcp-write-run", WriteAnswer::Run),
            ("mcp-write-remember", WriteAnswer::RunAndRemember),
        ] {
            let answer = request_write_confirmation(&app, "DELETE FROM a", &mut cx);
            click(button, &mut cx);
            assert_eq!(answer.try_recv(), Ok(expected), "{button}");
            assert!(!has_dialog(&mut cx), "{button} closes the dialog");
        }
    }

    #[gpui::test]
    async fn test_every_mcp_connection_button_answers_and_closes_the_dialog(
        cx: &mut TestAppContext,
    ) {
        let harness = FullAppHarness::new(cx);
        let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
        let app = harness.app;
        cx.run_until_parked();
        cx.update(|window, cx| window.close_all_dialogs(cx));

        for (button, expected) in [
            ("mcp-connection-deny", ConnectionAnswer::Deny),
            ("mcp-connection-once", ConnectionAnswer::Once),
            ("mcp-connection-session", ConnectionAnswer::Session),
            ("mcp-connection-always", ConnectionAnswer::Always),
        ] {
            let (reply, answer) = channel::bounded(1);
            let consent = ConnectionConsent {
                key_name: "key".into(),
                client: None,
                connection_name: "test".into(),
                environment: None,
                reached: Vec::new(),
                tool: "run_sql",
                sql: Some("SELECT 1".into()),
                language: "sql",
                offer_session: true,
                read_only: false,
            };
            app.update_in(&mut cx, |app, window, cx| {
                app.handle_mcp_request(
                    McpRequest::ConfirmConnection { consent, reply },
                    window,
                    cx,
                );
            });
            cx.run_until_parked();
            click(button, &mut cx);
            assert_eq!(answer.try_recv(), Ok(expected), "{button}");
            assert!(!has_dialog(&mut cx), "{button} closes the dialog");
        }
    }

    #[gpui::test]
    async fn test_mcp_write_can_be_declined_with_a_reason(cx: &mut TestAppContext) {
        let harness = FullAppHarness::new(cx);
        let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
        let app = harness.app;
        cx.run_until_parked();
        cx.update(|window, cx| window.close_all_dialogs(cx));

        let answer = request_write_confirmation(&app, "DELETE FROM a", &mut cx);
        let decline = cx
            .debug_bounds("mcp-write-decline-with-reason")
            .expect("the dialog offers declining with a reason")
            .center();
        cx.simulate_click(decline, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(
            has_dialog(&mut cx),
            "asking for a reason keeps the dialog open"
        );
        assert!(answer.try_recv().is_err(), "nothing is answered yet");

        cx.simulate_input("Only delete last week's rows");
        let send = cx
            .debug_bounds("mcp-write-reason-send")
            .expect("the reason can be sent")
            .center();
        cx.simulate_click(send, gpui::Modifiers::none());
        cx.run_until_parked();

        assert_eq!(
            answer.try_recv(),
            Ok(WriteAnswer::RefuseWithReason(
                "Only delete last week's rows".to_string()
            ))
        );
        assert!(!has_dialog(&mut cx));
    }

    #[gpui::test]
    async fn test_mcp_write_confirmations_are_shown_one_at_a_time(cx: &mut TestAppContext) {
        let harness = FullAppHarness::new(cx);
        let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
        let app = harness.app;
        // Startup can open a dialog of its own; start from an empty stack.
        cx.run_until_parked();
        cx.update(|window, cx| window.close_all_dialogs(cx));

        let first = request_write_confirmation(&app, "DELETE FROM a", &mut cx);
        let second = request_write_confirmation(&app, "DELETE FROM b", &mut cx);
        let abandoned = request_write_confirmation(&app, "DELETE FROM c", &mut cx);
        drop(abandoned);
        let fourth = request_write_confirmation(&app, "DELETE FROM d", &mut cx);
        assert!(has_dialog(&mut cx));

        // Stacked dialogs would close the newest first.
        dismiss_dialog(&mut cx);
        assert_eq!(first.try_recv(), Ok(WriteAnswer::Refuse));
        assert!(second.try_recv().is_err(), "second is still waiting");
        assert!(has_dialog(&mut cx), "the second request is shown next");

        dismiss_dialog(&mut cx);
        assert_eq!(second.try_recv(), Ok(WriteAnswer::Refuse));

        // The request whose caller gave up while queued is skipped.
        assert!(has_dialog(&mut cx));
        dismiss_dialog(&mut cx);
        assert_eq!(fourth.try_recv(), Ok(WriteAnswer::Refuse));
        assert!(!has_dialog(&mut cx));
    }
}
