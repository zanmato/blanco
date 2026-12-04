use blanco_core::ConnectionContext;
use gpui::{
    App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, KeyBinding, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, WeakFocusHandle,
    Window, actions, anchored, deferred, div, point, prelude::FluentBuilder, px,
};
use gpui_component::{
    ActiveTheme, IndexPath, Selectable, h_flex,
    input::{Input, InputEvent, InputState},
    list::{List, ListDelegate, ListEvent, ListState},
    v_flex, window_paddings,
};

use blanco_core::EntityType;
use database::{DatabaseService, DatabaseType};

use crate::{
    app::OpenTableStructure,
    app::{
        ActivateEditorTab, ActivateNextTab, ActivatePreviousTab, BackupDatabase, CancelQuery,
        ClearCompareSelection, CloseActiveTab, CloseAllTabs, CloseOtherTabs, CloseTabsToTheLeft,
        CloseTabsToTheRight, CloseWindow, CommitChanges, ConnectToConnection, CopyAsCSV,
        CopyAsHTML, CopyAsJSON, CopyAsMarkdown, CopyAsSQL, CopyAsTSV, CreateNewQueryTab,
        CreateNewScriptTab, ExplainAnalyzeQuery, ExplainQuery, ExportAsCSV, ExportAsHTML,
        ExportAsJSON, ExportAsMarkdown, ExportAsSQL, ExportAsTSV, ExportConnections,
        ExportTableData, FormatQuery, ImportConnections, ImportTableData, LowerCaseKeywords,
        MoveTabToNewWindow, NewDashboard, NewDuckdbDatabase, NewQueryTab, NewSnippet,
        NewSqliteDatabase, NewWindow, OpenDashboard, OpenDatabaseFile, OpenNewConnectionModal,
        OpenProcessList, OpenSettings, OpenSqlFile, OpenTerminal, RefreshConnections,
        ReopenClosedTab, RestoreDatabase, RollbackChanges, RunQuery, RunSqlFile, SaveTab,
        SaveTabAs, SwitchTheme, ToggleFilterBar, ToggleFocusEditorResults, ToggleLineComment,
        ToggleRenderWhitespace, ToggleResults, ToggleRowDetail, ToggleSidebar, ToggleWordWrap,
        UpperCaseKeywords,
    },
    connections::ConnectionsPanel,
    editor::EditorPanel,
    keybindings::action_label,
    object_index::ObjectIndex,
    result_ext::ResultExt as _,
};
use app_database::EnvironmentType;

const COMMAND_PALETTE_CONTEXT: &str = "CommandPalette";

/// What a query starting with it searches: commands, where without it the
/// palette searches tables and views.
const COMMAND_PREFIX: char = '>';

/// What the palette opens to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteMode {
    /// Tables and views across connections, from the search index.
    Objects,
    /// Commands, with the query starting with [`COMMAND_PREFIX`].
    Commands,
}

actions!(
    command_palette,
    [
        CancelCommandPalette,
        SelectNextCommand,
        SelectPrevCommand,
        ConfirmCommand,
        NavigateForward,
        NavigateBack
    ]
);

#[derive(Clone, Debug)]
pub struct CommandItem {
    pub label: String,
    pub group: String,
    pub kind: ItemKind,
}

impl CommandItem {
    /// Whether selecting this item drills into another level rather than
    /// running a leaf action and closing the palette.
    fn is_navigable(&self) -> bool {
        matches!(
            self.kind,
            ItemKind::Connection(_) | ItemKind::Database(_) | ItemKind::Object(_)
        )
    }
}

/// What activating a `CommandItem` does.
#[derive(Clone, Debug)]
pub enum ItemKind {
    /// Leaf: run the action and close the palette (existing behavior).
    Command(CommandType),
    /// Navigable: connect, then drill into databases (schema-aware backends) or
    /// straight to the leaf action (schemaless backends).
    Connection(ConnectionRef),
    /// Navigable: push a level holding this database's leaf actions.
    Database(DatabaseRef),
    /// A table or view from the search index: activating opens a query on
    /// it, and navigating offers its actions.
    Object(ObjectRef),
}

/// A table or view the search index knows, on a saved connection.
#[derive(Clone, Debug)]
pub struct ObjectRef {
    pub connection_id: i64,
    pub connection_name: String,
    pub db_type: DatabaseType,
    pub environment_type: EnvironmentType,
    pub database_name: String,
    pub schema_name: Option<String>,
    pub name: String,
    pub kind: EntityType,
}

impl ObjectRef {
    fn context(&self) -> ConnectionContext {
        ConnectionContext {
            connection_id: self.connection_id,
            connection_name: self.connection_name.clone(),
            db_type: self.db_type,
            database_name: self.database_name.clone(),
            schema_name: self.schema_name.clone(),
            environment_type: Some(self.environment_type),
        }
    }

    /// Where the object lives, as the sidebar nests it.
    fn location(&self) -> String {
        match &self.schema_name {
            Some(schema) => format!("{} › {schema}", self.database_name),
            None => self.database_name.clone(),
        }
    }

    fn icon(
        &self,
    ) -> (
        blanco_ui::IconName,
        fn(&gpui_component::Theme) -> gpui::Hsla,
    ) {
        match self.kind {
            EntityType::Table => (blanco_ui::IconName::Sheet, |theme| theme.green),
            EntityType::View => (blanco_ui::IconName::Eye, |theme| theme.cyan),
            EntityType::MaterializedView => {
                (blanco_ui::IconName::LayoutDashboard, |theme| theme.magenta)
            }
        }
    }
}

/// A connection the palette can connect to and descend into.
#[derive(Clone, Debug)]
pub struct ConnectionRef {
    pub connection_id: i64,
    pub connection_name: String,
    pub db_type: DatabaseType,
    pub environment_type: EnvironmentType,
    /// `ConnectionData.database_name.clone().unwrap_or_default()`; the database
    /// to scope schemaless backends to.
    pub default_database: String,
    /// `ConnectionData::pinned_database`: the only database to offer, when the
    /// connection is restricted to the one it was configured with.
    pub pinned_database: Option<String>,
}

/// A database within a connection that the palette can scope an action to.
#[derive(Clone, Debug)]
pub struct DatabaseRef {
    pub connection_id: i64,
    pub connection_name: String,
    pub db_type: DatabaseType,
    pub environment_type: EnvironmentType,
    pub database_name: String,
}

#[derive(Clone, Debug)]
pub enum CommandType {
    RunQuery,
    ExplainQuery,
    ExplainAnalyzeQuery,
    FormatQuery,
    ToggleLineComment,
    UpperCaseKeywords,
    LowerCaseKeywords,
    ToggleFilterBar,
    SaveTab,
    SaveTabAs,
    OpenThemesFolder,
    NewSnippet,
    OpenSettings,
    OpenTerminal,
    OpenNewConnectionModal,
    ImportConnections,
    ExportConnections,
    OpenDatabaseFile,
    NewSqliteDatabase,
    NewDuckdbDatabase,
    ToggleSidebar,
    CommitChanges,
    RollbackChanges,
    ClearCompareSelection,
    ToggleRowDetail,
    ToggleFocusEditorResults,
    CopyAsCSV,
    CopyAsTSV,
    CopyAsJSON,
    CopyAsSQL,
    CopyAsMarkdown,
    CopyAsHTML,
    ExportAsCSV,
    ExportAsTSV,
    ExportAsJSON,
    ExportAsSQL,
    ExportAsMarkdown,
    ExportAsHTML,
    ToggleRenderWhitespace,
    ToggleWordWrap,
    CloseActiveTab,
    CloseOtherTabs,
    CloseTabsToTheLeft,
    CloseTabsToTheRight,
    CloseAllTabs,
    NewQueryTab,
    NewWindow,
    CloseWindow,
    MoveTabToNewWindow,
    ActivateNextTab,
    ActivatePreviousTab,
    ToggleResults,
    CancelQuery,
    ImportTableData,
    ExportTableData,
    RefreshConnections,
    ReopenClosedTab,
    ActivateEditorTab(usize),
    SwitchTheme(String),
    NewQueryForDatabase(DatabaseRef),
    NewScriptForDatabase(DatabaseRef),
    OpenSqlFile(DatabaseRef),
    RunSqlFile(DatabaseRef),
    BackupDatabase(DatabaseRef),
    RestoreDatabase(DatabaseRef),
    OpenProcessList(DatabaseRef),
    NewDashboard,
    OpenDashboard(i64),
    QueryObject(ObjectRef),
    OpenObjectStructure(ObjectRef),
    CopyObjectName(ObjectRef),
}

/// One pushed level of the navigation stack. `crumb` labels the breadcrumb
/// chip; `items` are the level's commands; `placeholder` hints the search box.
struct NavLevel {
    crumb: SharedString,
    items: Vec<CommandItem>,
    placeholder: SharedString,
    /// The query of the level below, given back when this one is left.
    parent_query: String,
}

pub struct CommandPalette {
    focus_handle: FocusHandle,
    query_input: Entity<InputState>,
    list_state: Entity<ListState<CommandPaletteDelegate>>,
    visible: bool,
    previous_focus: Option<WeakFocusHandle>,
    _list_subscription: Subscription,
    _query_subscription: Subscription,
}

impl EventEmitter<()> for CommandPalette {}

impl Focusable for CommandPalette {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl CommandPalette {
    pub fn new(
        sidebar: WeakEntity<ConnectionsPanel>,
        editor_panel: WeakEntity<EditorPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let query_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("palette.placeholder")));

        let delegate = CommandPaletteDelegate::new(sidebar, editor_panel, cx);
        let list_state = cx.new(|cx| ListState::new(delegate, window, cx).searchable(false));

        let list_subscription = cx.subscribe_in(
            &list_state,
            window,
            move |palette, _, event, window, cx| match event {
                ListEvent::Confirm(_) => {
                    palette.activate_selected(window, cx);
                }
                ListEvent::Cancel => {
                    palette.hide(window, cx);
                }
                _ => {}
            },
        );

        let query_clone = query_input.clone();
        let list_clone = list_state.clone();
        let query_subscription = cx.subscribe_in(
            &query_input,
            window,
            move |_this, _input, event, window, cx| {
                if let InputEvent::Change = event {
                    let query = query_clone.read(cx).value().to_string();
                    list_clone.update(cx, |state, cx| {
                        state.delegate_mut().set_query(&query, cx);
                        let ix = if state.delegate().items_count(0, cx) > 0 {
                            Some(IndexPath::new(0))
                        } else {
                            None
                        };
                        state.set_selected_index(ix, window, cx);
                    });
                }
            },
        );

        Self {
            focus_handle: cx.focus_handle(),
            query_input,
            list_state,
            visible: false,
            previous_focus: None,
            _list_subscription: list_subscription,
            _query_subscription: query_subscription,
        }
    }

    pub fn init(cx: &mut App) {
        cx.bind_keys([
            KeyBinding::new(
                "escape",
                CancelCommandPalette,
                Some(COMMAND_PALETTE_CONTEXT),
            ),
            KeyBinding::new("down", SelectNextCommand, Some(COMMAND_PALETTE_CONTEXT)),
            KeyBinding::new("up", SelectPrevCommand, Some(COMMAND_PALETTE_CONTEXT)),
            KeyBinding::new("enter", ConfirmCommand, Some(COMMAND_PALETTE_CONTEXT)),
            // The focused search input handles these for cursor movement and
            // editing; the patched gpui-component input propagates them only at
            // the relevant boundary (cursor at end for right, at start for
            // left, empty for backspace), so they reach us only to navigate.
            KeyBinding::new("right", NavigateForward, Some(COMMAND_PALETTE_CONTEXT)),
            KeyBinding::new("left", NavigateBack, Some(COMMAND_PALETTE_CONTEXT)),
            KeyBinding::new("backspace", NavigateBack, Some(COMMAND_PALETTE_CONTEXT)),
        ]);
    }

    fn move_selection(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        self.list_state.update(cx, |state, cx| {
            let count = state.delegate().items_count(0, cx);
            if count == 0 {
                return;
            }
            let current = state
                .selected_index()
                .map(|ix| ix.row as isize)
                .unwrap_or(-1);
            let next = if current < 0 && delta < 0 {
                (count as isize) - 1
            } else {
                (current + delta).rem_euclid(count as isize)
            };
            let new_ix = IndexPath::new(next as usize);
            state.set_selected_index(Some(new_ix), window, cx);
            state.scroll_to_item(new_ix, gpui::ScrollStrategy::Center, window, cx);
        });
    }

    /// Activate the currently selected item: run a leaf and close, or drill
    /// into a navigable connection/database.
    fn activate_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Ignore activation while an async connect is in flight.
        if self.list_state.read(cx).delegate().loading {
            return;
        }
        let Some(command) = self.list_state.read(cx).delegate().selected_command() else {
            return;
        };
        self.activate_item(command, window, cx);
    }

    /// Activate a specific item, independent of list selection.
    fn activate_item(&mut self, command: CommandItem, window: &mut Window, cx: &mut Context<Self>) {
        match command.kind {
            ItemKind::Command(cmd) => {
                self.hide(window, cx);
                execute_command(&cmd, window, cx);
            }
            ItemKind::Connection(connection) => {
                self.begin_connect_and_descend(connection, window, cx);
            }
            ItemKind::Database(database) => {
                let crumb: SharedString = database.database_name.clone().into();
                let leaves = database_action_leaves(&database);
                self.push_level(
                    crumb,
                    leaves,
                    t!("palette.search_actions").into(),
                    window,
                    cx,
                );
            }
            ItemKind::Object(object) => {
                self.hide(window, cx);
                execute_command(&CommandType::QueryObject(object), window, cx);
            }
        }
    }

    #[cfg(test)]
    pub fn activate_item_for_test(
        &mut self,
        command: CommandItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.activate_item(command, window, cx);
    }

    #[cfg(test)]
    pub fn breadcrumbs_for_test(&self, cx: &App) -> Vec<String> {
        self.list_state
            .read(cx)
            .delegate()
            .breadcrumbs()
            .into_iter()
            .map(|c| c.to_string())
            .collect()
    }

    /// `Right` at the end of the filter: descend only into navigable items. A
    /// leaf is left for the input to no-op on.
    fn navigate_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(command) = self.list_state.read(cx).delegate().selected_command() else {
            return;
        };
        match command.kind {
            ItemKind::Object(object) => {
                let crumb: SharedString = object.name.clone().into();
                let leaves = object_action_leaves(&object);
                self.push_level(
                    crumb,
                    leaves,
                    t!("palette.search_actions").into(),
                    window,
                    cx,
                );
            }
            _ if command.is_navigable() => self.activate_selected(window, cx),
            _ => {}
        }
    }

    /// `Left` at the start / `Backspace` on an empty filter: go back one level.
    fn navigate_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.list_state.read(cx).delegate().loading {
            return;
        }
        if self.list_state.read(cx).delegate().stack.is_empty() {
            return;
        }
        self.list_state.update(cx, |state, cx| {
            state.delegate_mut().pop_level(cx);
            cx.notify();
        });
        self.after_level_change(window, cx);
    }

    /// Jump back to breadcrumb depth `depth` (0 == root).
    fn navigate_to_depth(&mut self, depth: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.list_state.read(cx).delegate().loading {
            return;
        }
        self.list_state.update(cx, |state, cx| {
            state.delegate_mut().pop_to(depth, cx);
            cx.notify();
        });
        self.after_level_change(window, cx);
    }

    /// Push a new level and reset the filter/selection to its top.
    fn push_level(
        &mut self,
        crumb: SharedString,
        items: Vec<CommandItem>,
        placeholder: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.list_state.update(cx, |state, cx| {
            state
                .delegate_mut()
                .push_level(crumb, items, placeholder, cx);
            cx.notify();
        });
        self.after_level_change(window, cx);
    }

    /// Shared bookkeeping after the navigation stack changes: clear the input,
    /// update its placeholder, reset selection to the first row and refocus.
    fn after_level_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (placeholder, query) = {
            let delegate = self.list_state.read(cx).delegate();
            (delegate.placeholder(), delegate.query.clone())
        };
        self.query_input.update(cx, |input, cx| {
            input.set_value(query.clone(), window, cx);
            input.set_placeholder(placeholder, window, cx);
        });
        self.list_state.update(cx, |state, cx| {
            state.delegate_mut().set_query(&query, cx);
            let ix = if state.delegate().items_count(0, cx) > 0 {
                Some(IndexPath::new(0))
            } else {
                None
            };
            state.set_selected_index(ix, window, cx);
            if ix.is_some() {
                state.scroll_to_item(IndexPath::new(0), gpui::ScrollStrategy::Top, window, cx);
            }
        });
        self.query_input.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Connect to `connection` (reusing the sidebar's cached connection), show a
    /// loading state, then drill into its databases or straight to the leaf
    /// action for schemaless backends.
    fn begin_connect_and_descend(
        &mut self,
        connection: ConnectionRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.list_state.update(cx, |state, cx| {
            state.delegate_mut().set_loading(true);
            cx.notify();
        });
        cx.notify();

        // Reflect the connection in the sidebar tree. `get_or_create_connection`
        // is cached, so this does not connect twice.
        window.dispatch_action(
            Box::new(ConnectToConnection {
                connection_id: connection.connection_id,
            }),
            cx,
        );

        let db_service = DatabaseService::global(cx).clone();
        cx.spawn_in(window, async move |this, cx| {
            // `Some(databases)` for schema-aware backends, `None` for schemaless
            // ones (which skip the database level).
            let result: anyhow::Result<Option<Vec<blanco_core::ListedDatabase>>> = async {
                let conn = db_service
                    .get_or_create_connection(connection.connection_id, None)
                    .await?;
                conn.ping().await?;
                if conn.supports_schemas() {
                    match connection.pinned_database.clone() {
                        Some(name) => Ok(Some(vec![blanco_core::ListedDatabase {
                            name,
                            is_template: false,
                        }])),
                        None => Ok(Some(conn.list_databases().await?)),
                    }
                } else {
                    Ok(None)
                }
            }
            .await;

            this.update_in(cx, |this, window, cx| match result {
                Ok(databases) => {
                    let crumb: SharedString = connection.connection_name.clone().into();
                    this.list_state.update(cx, |state, cx| {
                        state.delegate_mut().set_loading(false);
                        cx.notify();
                    });
                    match databases {
                        Some(databases) => {
                            let items = databases
                                .into_iter()
                                .map(|database| database_item(&connection, database))
                                .collect();
                            this.push_level(
                                crumb,
                                items,
                                t!("palette.search_databases").into(),
                                window,
                                cx,
                            );
                        }
                        None => {
                            // Schemaless backend: skip the database level entirely.
                            let database = DatabaseRef {
                                connection_id: connection.connection_id,
                                connection_name: connection.connection_name.clone(),
                                db_type: connection.db_type,
                                environment_type: connection.environment_type,
                                database_name: connection.default_database.clone(),
                            };
                            let leaves = database_action_leaves(&database);
                            this.push_level(
                                crumb,
                                leaves,
                                t!("palette.search_actions").into(),
                                window,
                                cx,
                            );
                        }
                    }
                }
                Err(e) => {
                    this.list_state.update(cx, |state, cx| {
                        let delegate = state.delegate_mut();
                        delegate.set_loading(false);
                        delegate.set_error(Some(format!("{e:#}")));
                        cx.notify();
                    });
                    this.query_input.focus_handle(cx).focus(window, cx);
                    cx.notify();
                }
            })
            .log_err();
        })
        .detach();
    }

    pub fn show(&mut self, mode: PaletteMode, window: &mut Window, cx: &mut Context<Self>) {
        if !self.visible {
            self.previous_focus = window.focused(cx).map(|h| h.downgrade());
        }
        self.visible = true;
        let query = match mode {
            PaletteMode::Objects => String::new(),
            PaletteMode::Commands => COMMAND_PREFIX.to_string(),
        };
        self.query_input.update(cx, |input, cx| {
            input.set_value(query.clone(), window, cx);
            input.set_placeholder(t!("palette.placeholder"), window, cx);
        });
        self.list_state.update(cx, |state, cx| {
            state.delegate_mut().refresh_commands(cx);
            state.delegate_mut().set_query(&query, cx);
            let ix = if state.delegate().items_count(0, cx) > 0 {
                Some(IndexPath::new(0))
            } else {
                None
            };
            state.set_selected_index(ix, window, cx);
            // The list retains its scroll offset between opens, so explicitly
            // scroll back to the top to keep the freshly selected first item
            // visible instead of leaving it off-screen above a stale offset.
            if ix.is_some() {
                state.scroll_to_item(IndexPath::new(0), gpui::ScrollStrategy::Top, window, cx);
            }
        });
        self.query_input.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub fn hide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.visible = false;
        if let Some(handle) = self.previous_focus.take().and_then(|h| h.upgrade()) {
            window.focus(&handle, cx);
        } else {
            window.blur(cx);
        }
        cx.notify();
    }

    /// Close the palette when it is open in `mode`, otherwise open it in
    /// `mode`, which also switches an open palette to the other mode.
    pub fn toggle(&mut self, mode: PaletteMode, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible && self.list_state.read(cx).delegate().mode() == Some(mode) {
            self.hide(window, cx);
        } else {
            self.show(mode, window, cx);
        }
    }

    #[cfg(test)]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    #[cfg(test)]
    pub fn filtered_labels(&self, cx: &App) -> Vec<String> {
        self.list_state
            .read(cx)
            .delegate()
            .filtered
            .iter()
            .map(|&ix| {
                let delegate = self.list_state.read(cx).delegate();
                delegate.current_items()[ix].label.clone()
            })
            .collect()
    }

    #[cfg(test)]
    pub fn filtered_objects(&self, cx: &App) -> Vec<(String, String)> {
        let delegate = self.list_state.read(cx).delegate();
        delegate
            .filtered
            .iter()
            .filter_map(|&ix| match &delegate.current_items()[ix].kind {
                ItemKind::Object(object) => {
                    Some((object.database_name.clone(), object.name.clone()))
                }
                _ => None,
            })
            .collect()
    }

    #[cfg(test)]
    pub fn set_query_for_test(&self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        // `InputState::set_value` suppresses `InputEvent::Change`, so drive the
        // list delegate the same way the input subscription does instead of
        // relying on the editor to emit a change event.
        self.query_input.update(cx, |input, cx| {
            input.set_value(query, window, cx);
        });
        self.list_state.update(cx, |state, cx| {
            state.delegate_mut().set_query(query, cx);
            let ix = if state.delegate().items_count(0, cx) > 0 {
                Some(IndexPath::new(0))
            } else {
                None
            };
            state.set_selected_index(ix, window, cx);
        });
    }
}

impl Render for CommandPalette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let base = div()
            .key_context(COMMAND_PALETTE_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &CancelCommandPalette, window, cx| {
                this.hide(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectNextCommand, window, cx| {
                this.move_selection(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPrevCommand, window, cx| {
                this.move_selection(-1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ConfirmCommand, window, cx| {
                this.activate_selected(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NavigateForward, window, cx| {
                this.navigate_forward(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NavigateBack, window, cx| {
                this.navigate_back(window, cx);
            }));

        if !self.visible {
            return base.into_any_element();
        }

        let input_entity = self.query_input.clone();

        let paddings = window_paddings(window);
        let viewport = window.viewport_size();
        let view_size = gpui::size(
            viewport.width - paddings.left - paddings.right,
            viewport.height - paddings.top - paddings.bottom,
        );

        let overlay = div()
            .id("palette-overlay")
            .absolute()
            .inset_0()
            .bg(gpui::black().opacity(0.5))
            .on_click(cx.listener(|this, _, window, cx| {
                this.hide(window, cx);
            }));

        let (breadcrumbs, loading, error) = {
            let delegate = self.list_state.read(cx).delegate();
            (
                delegate.breadcrumbs(),
                delegate.loading,
                delegate.error.clone(),
            )
        };

        let muted = cx.theme().muted_foreground;
        let accent = cx.theme().accent_foreground;

        // The breadcrumb row only shows once we have descended at least one
        // level (i.e. there is more than just the root crumb).
        let breadcrumb_row = (breadcrumbs.len() > 1).then(|| {
            let last = breadcrumbs.len() - 1;
            let mut row = h_flex()
                .px_2()
                .py_1()
                .gap_1()
                .text_sm()
                .border_b_1()
                .border_color(cx.theme().border);
            for (i, crumb) in breadcrumbs.into_iter().enumerate() {
                if i > 0 {
                    row = row.child(div().text_color(muted).child("/"));
                }
                let is_last = i == last;
                let chip = div()
                    .id(("crumb", i))
                    .when(!is_last, |el| {
                        el.cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.navigate_to_depth(i, window, cx);
                            }))
                    })
                    .text_color(if is_last { accent } else { muted })
                    .child(crumb);
                row = row.child(chip);
            }
            row
        });

        let list_area = div().px_1().py_1().h(px(360.));
        let list_area = if loading {
            list_area.child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size_full()
                    .text_sm()
                    .text_color(muted)
                    .child(SharedString::from(t!("palette.connecting"))),
            )
        } else if let Some(error) = error {
            list_area.child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size_full()
                    .px_2()
                    .text_sm()
                    .text_color(cx.theme().danger)
                    .child(error),
            )
        } else if let Some(hint) = self.list_state.read(cx).delegate().empty_hint(cx) {
            list_area.child(
                v_flex().size_full().justify_center().px_6().child(
                    div()
                        .w_full()
                        .text_sm()
                        .text_center()
                        .text_color(muted)
                        .child(hint),
                ),
            )
        } else {
            list_area.child(List::new(&self.list_state))
        };

        let palette_content = div()
            .id("palette-content")
            .absolute()
            .top(px(4.))
            .left(px(0.))
            .right(px(0.))
            .mx_auto()
            .w(px(520.))
            .bg(cx.theme().background)
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius_lg)
            .shadow_lg()
            .occlude()
            .on_click(|_, _, _| {})
            .child(
                v_flex()
                    .when_some(breadcrumb_row, |this, row| this.child(row))
                    .child(
                        div()
                            .py_2()
                            .border_b_1()
                            .border_color(cx.theme().border)
                            .child(Input::new(&input_entity).appearance(false)),
                    )
                    .child(list_area),
            );

        base.child(
            deferred(
                anchored()
                    .position(point(paddings.left, paddings.top))
                    .snap_to_window()
                    .child(
                        div()
                            .occlude()
                            .w(view_size.width)
                            .h(view_size.height)
                            .child(overlay)
                            .child(palette_content),
                    ),
            )
            .with_priority(2),
        )
        .into_any_element()
    }
}

fn keybinding_for_command(cmd: &CommandType, window: &Window) -> Option<gpui_component::kbd::Kbd> {
    use gpui_component::kbd::Kbd;
    let action: Box<dyn gpui::Action> = match cmd {
        CommandType::FormatQuery => Box::new(FormatQuery),
        CommandType::ToggleLineComment => Box::new(ToggleLineComment),
        CommandType::UpperCaseKeywords => Box::new(UpperCaseKeywords),
        CommandType::LowerCaseKeywords => Box::new(LowerCaseKeywords),
        CommandType::ToggleFilterBar => Box::new(ToggleFilterBar),
        CommandType::SaveTab => Box::new(SaveTab),
        CommandType::SaveTabAs => Box::new(SaveTabAs),
        CommandType::OpenSettings => Box::new(OpenSettings),
        CommandType::OpenTerminal => Box::new(OpenTerminal),
        CommandType::CommitChanges => Box::new(CommitChanges),
        CommandType::RollbackChanges => Box::new(RollbackChanges),
        CommandType::ToggleSidebar => Box::new(ToggleSidebar),
        CommandType::CloseActiveTab => Box::new(CloseActiveTab),
        CommandType::CloseOtherTabs => Box::new(CloseOtherTabs),
        CommandType::CloseTabsToTheLeft => Box::new(CloseTabsToTheLeft),
        CommandType::CloseTabsToTheRight => Box::new(CloseTabsToTheRight),
        CommandType::CloseAllTabs => Box::new(CloseAllTabs),
        CommandType::NewQueryTab => Box::new(NewQueryTab),
        CommandType::NewWindow => Box::new(NewWindow),
        CommandType::CloseWindow => Box::new(CloseWindow),
        CommandType::ActivateNextTab => Box::new(ActivateNextTab),
        CommandType::ActivatePreviousTab => Box::new(ActivatePreviousTab),
        CommandType::ToggleResults => Box::new(ToggleResults),
        CommandType::CancelQuery => Box::new(CancelQuery),
        CommandType::ImportTableData => Box::new(ImportTableData),
        CommandType::ExportTableData => Box::new(ExportTableData),
        CommandType::RefreshConnections => Box::new(RefreshConnections),
        CommandType::ToggleRowDetail => Box::new(ToggleRowDetail),
        CommandType::ToggleFocusEditorResults => Box::new(ToggleFocusEditorResults),
        _ => return None,
    };
    Kbd::binding_for_action(action.as_ref(), None, window)
}

fn execute_command(cmd: &CommandType, window: &mut Window, cx: &mut App) {
    match cmd {
        CommandType::QueryObject(object) => window.dispatch_action(
            Box::new(CreateNewQueryTab {
                context: object.context(),
                table_name: Some(object.name.clone()),
                inspect_key: false,
            }),
            cx,
        ),
        CommandType::OpenObjectStructure(object) => window.dispatch_action(
            Box::new(OpenTableStructure {
                context: object.context(),
                table_name: object.name.clone(),
            }),
            cx,
        ),
        CommandType::CopyObjectName(object) => {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(object.name.clone()));
        }
        CommandType::RunQuery => window.dispatch_action(Box::new(RunQuery), cx),
        CommandType::ExplainQuery => window.dispatch_action(Box::new(ExplainQuery), cx),
        CommandType::ExplainAnalyzeQuery => {
            window.dispatch_action(Box::new(ExplainAnalyzeQuery), cx)
        }
        CommandType::FormatQuery => window.dispatch_action(Box::new(FormatQuery), cx),
        CommandType::ToggleLineComment => window.dispatch_action(Box::new(ToggleLineComment), cx),
        CommandType::UpperCaseKeywords => window.dispatch_action(Box::new(UpperCaseKeywords), cx),
        CommandType::LowerCaseKeywords => window.dispatch_action(Box::new(LowerCaseKeywords), cx),
        CommandType::ToggleFilterBar => window.dispatch_action(Box::new(ToggleFilterBar), cx),
        CommandType::SaveTab => window.dispatch_action(Box::new(SaveTab), cx),
        CommandType::SaveTabAs => window.dispatch_action(Box::new(SaveTabAs), cx),
        CommandType::OpenThemesFolder => {
            window.dispatch_action(Box::new(crate::app::OpenThemesFolder), cx)
        }
        CommandType::NewSnippet => window.dispatch_action(Box::new(NewSnippet), cx),
        CommandType::OpenSettings => window.dispatch_action(Box::new(OpenSettings), cx),
        CommandType::OpenTerminal => window.dispatch_action(Box::new(OpenTerminal), cx),
        CommandType::OpenNewConnectionModal => {
            window.dispatch_action(Box::new(OpenNewConnectionModal), cx)
        }
        CommandType::ImportConnections => window.dispatch_action(Box::new(ImportConnections), cx),
        CommandType::ExportConnections => window.dispatch_action(Box::new(ExportConnections), cx),
        CommandType::OpenDatabaseFile => window.dispatch_action(Box::new(OpenDatabaseFile), cx),
        CommandType::NewSqliteDatabase => window.dispatch_action(Box::new(NewSqliteDatabase), cx),
        CommandType::NewDuckdbDatabase => window.dispatch_action(Box::new(NewDuckdbDatabase), cx),
        CommandType::ToggleSidebar => window.dispatch_action(Box::new(ToggleSidebar), cx),
        CommandType::CommitChanges => window.dispatch_action(Box::new(CommitChanges), cx),
        CommandType::RollbackChanges => window.dispatch_action(Box::new(RollbackChanges), cx),
        CommandType::ClearCompareSelection => {
            window.dispatch_action(Box::new(ClearCompareSelection), cx)
        }
        CommandType::ToggleRowDetail => window.dispatch_action(Box::new(ToggleRowDetail), cx),
        CommandType::ToggleFocusEditorResults => {
            window.dispatch_action(Box::new(ToggleFocusEditorResults), cx)
        }
        CommandType::CopyAsCSV => window.dispatch_action(Box::new(CopyAsCSV), cx),
        CommandType::CopyAsTSV => window.dispatch_action(Box::new(CopyAsTSV), cx),
        CommandType::CopyAsJSON => window.dispatch_action(Box::new(CopyAsJSON), cx),
        CommandType::CopyAsSQL => window.dispatch_action(Box::new(CopyAsSQL), cx),
        CommandType::CopyAsMarkdown => window.dispatch_action(Box::new(CopyAsMarkdown), cx),
        CommandType::CopyAsHTML => window.dispatch_action(Box::new(CopyAsHTML), cx),
        CommandType::ExportAsCSV => window.dispatch_action(Box::new(ExportAsCSV), cx),
        CommandType::ExportAsTSV => window.dispatch_action(Box::new(ExportAsTSV), cx),
        CommandType::ExportAsJSON => window.dispatch_action(Box::new(ExportAsJSON), cx),
        CommandType::ExportAsSQL => window.dispatch_action(Box::new(ExportAsSQL), cx),
        CommandType::ExportAsMarkdown => window.dispatch_action(Box::new(ExportAsMarkdown), cx),
        CommandType::ExportAsHTML => window.dispatch_action(Box::new(ExportAsHTML), cx),
        CommandType::ToggleRenderWhitespace => {
            window.dispatch_action(Box::new(ToggleRenderWhitespace), cx)
        }
        CommandType::ToggleWordWrap => window.dispatch_action(Box::new(ToggleWordWrap), cx),
        CommandType::CloseActiveTab => window.dispatch_action(Box::new(CloseActiveTab), cx),
        CommandType::CloseOtherTabs => window.dispatch_action(Box::new(CloseOtherTabs), cx),
        CommandType::CloseTabsToTheLeft => window.dispatch_action(Box::new(CloseTabsToTheLeft), cx),
        CommandType::CloseTabsToTheRight => {
            window.dispatch_action(Box::new(CloseTabsToTheRight), cx)
        }
        CommandType::CloseAllTabs => window.dispatch_action(Box::new(CloseAllTabs), cx),
        CommandType::NewQueryTab => window.dispatch_action(Box::new(NewQueryTab), cx),
        CommandType::NewWindow => window.dispatch_action(Box::new(NewWindow), cx),
        CommandType::CloseWindow => window.dispatch_action(Box::new(CloseWindow), cx),
        CommandType::MoveTabToNewWindow => window.dispatch_action(Box::new(MoveTabToNewWindow), cx),
        CommandType::ActivateNextTab => window.dispatch_action(Box::new(ActivateNextTab), cx),
        CommandType::ActivatePreviousTab => {
            window.dispatch_action(Box::new(ActivatePreviousTab), cx)
        }
        CommandType::ToggleResults => window.dispatch_action(Box::new(ToggleResults), cx),
        CommandType::CancelQuery => window.dispatch_action(Box::new(CancelQuery), cx),
        CommandType::ImportTableData => window.dispatch_action(Box::new(ImportTableData), cx),
        CommandType::ExportTableData => window.dispatch_action(Box::new(ExportTableData), cx),
        CommandType::RefreshConnections => window.dispatch_action(Box::new(RefreshConnections), cx),
        CommandType::ReopenClosedTab => window.dispatch_action(Box::new(ReopenClosedTab), cx),
        CommandType::ActivateEditorTab(index) => {
            window.dispatch_action(Box::new(ActivateEditorTab { index: *index }), cx)
        }
        CommandType::SwitchTheme(name) => {
            window.dispatch_action(Box::new(SwitchTheme { name: name.clone() }), cx)
        }
        CommandType::NewQueryForDatabase(database) => window.dispatch_action(
            Box::new(CreateNewQueryTab {
                table_name: None,

                inspect_key: false,

                context: ConnectionContext {
                    connection_id: database.connection_id,
                    connection_name: database.connection_name.clone(),
                    db_type: database.db_type,
                    database_name: database.database_name.clone(),
                    schema_name: None,
                    environment_type: Some(database.environment_type),
                },
            }),
            cx,
        ),
        CommandType::OpenSqlFile(database) => window.dispatch_action(
            Box::new(OpenSqlFile {
                context: database.context(),
            }),
            cx,
        ),
        CommandType::RunSqlFile(database) => window.dispatch_action(
            Box::new(RunSqlFile {
                context: database.context(),
            }),
            cx,
        ),
        CommandType::BackupDatabase(database) => window.dispatch_action(
            Box::new(BackupDatabase {
                context: database.context(),
            }),
            cx,
        ),
        CommandType::NewDashboard => window.dispatch_action(Box::new(NewDashboard), cx),
        CommandType::OpenDashboard(dashboard_id) => window.dispatch_action(
            Box::new(OpenDashboard {
                dashboard_id: *dashboard_id,
            }),
            cx,
        ),
        CommandType::OpenProcessList(database) => window.dispatch_action(
            Box::new(OpenProcessList {
                context: database.context(),
            }),
            cx,
        ),
        CommandType::RestoreDatabase(database) => window.dispatch_action(
            Box::new(RestoreDatabase {
                context: database.context(),
            }),
            cx,
        ),
        CommandType::NewScriptForDatabase(database) => window.dispatch_action(
            Box::new(CreateNewScriptTab {
                context: ConnectionContext {
                    connection_id: database.connection_id,
                    connection_name: database.connection_name.clone(),
                    db_type: database.db_type,
                    database_name: database.database_name.clone(),
                    schema_name: None,
                    environment_type: Some(database.environment_type),
                },
            }),
            cx,
        ),
    }
}

pub struct CommandPaletteDelegate {
    sidebar: WeakEntity<ConnectionsPanel>,
    editor_panel: WeakEntity<EditorPanel>,
    /// The root level: base commands plus per-connection navigable items.
    root_commands: Vec<CommandItem>,
    /// The saved connections whose tables the root level searches.
    connections: std::collections::HashMap<i64, ConnectionRef>,
    /// The tables and views the root level's query matches, best first.
    objects: Vec<CommandItem>,
    /// Pushed navigation levels; empty == at the root.
    stack: Vec<NavLevel>,
    /// The labels of the current level's items in lower case, made when the
    /// level changes so that typing doesn't redo it for every item.
    labels: Vec<String>,
    /// The matching items of the current level, as indices, best first.
    filtered: Vec<usize>,
    selected_index: Option<IndexPath>,
    query: String,
    loading: bool,
    error: Option<String>,
}

impl CommandPaletteDelegate {
    fn new(
        sidebar: WeakEntity<ConnectionsPanel>,
        editor_panel: WeakEntity<EditorPanel>,
        cx: &App,
    ) -> Self {
        let mut delegate = Self {
            sidebar,
            editor_panel,
            root_commands: Vec::new(),
            connections: std::collections::HashMap::new(),
            objects: Vec::new(),
            stack: Vec::new(),
            labels: Vec::new(),
            filtered: Vec::new(),
            selected_index: None,
            query: String::new(),
            loading: false,
            error: None,
        };
        delegate.refresh_commands(cx);
        delegate
    }

    /// What the root level searches, `None` within a pushed level.
    fn mode(&self) -> Option<PaletteMode> {
        if !self.stack.is_empty() {
            None
        } else if self.query.starts_with(COMMAND_PREFIX) {
            Some(PaletteMode::Commands)
        } else {
            Some(PaletteMode::Objects)
        }
    }

    /// The items for the current level (root or the top of the stack).
    fn current_items(&self) -> &[CommandItem] {
        match self.mode() {
            Some(PaletteMode::Objects) => &self.objects,
            _ => self.level_items(),
        }
    }

    /// The commands of the current level, which the label index covers.
    fn level_items(&self) -> &[CommandItem] {
        self.stack
            .last()
            .map(|level| level.items.as_slice())
            .unwrap_or(&self.root_commands)
    }

    fn refresh_commands(&mut self, cx: &App) {
        self.root_commands = build_commands(&self.sidebar, &self.editor_panel, cx);
        self.connections = self
            .root_commands
            .iter()
            .filter_map(|item| match &item.kind {
                ItemKind::Connection(connection) => {
                    Some((connection.connection_id, connection.clone()))
                }
                _ => None,
            })
            .collect();
        self.stack.clear();
        self.loading = false;
        self.error = None;
        self.query.clear();
        self.index_labels();
        self.apply_filter(cx);
    }

    /// What the list shows instead of rows when the table search has none.
    fn empty_hint(&self, cx: &App) -> Option<SharedString> {
        if self.mode() != Some(PaletteMode::Objects) || !self.objects.is_empty() {
            return None;
        }
        let nothing_indexed = cx.try_global::<ObjectIndex>().is_none_or(|index| {
            index.is_empty(|connection_id| self.connections.contains_key(&connection_id))
        });
        Some(if nothing_indexed {
            t!("palette.objects.nothing_indexed").into()
        } else if self.query.trim().is_empty() {
            t!("palette.objects.start").into()
        } else {
            t!("palette.objects.no_match").into()
        })
    }

    fn push_level(
        &mut self,
        crumb: SharedString,
        items: Vec<CommandItem>,
        placeholder: SharedString,
        cx: &App,
    ) {
        self.stack.push(NavLevel {
            crumb,
            items,
            placeholder,
            parent_query: std::mem::take(&mut self.query),
        });
        self.error = None;
        self.index_labels();
        self.apply_filter(cx);
    }

    fn pop_level(&mut self, cx: &App) {
        let depth = self.stack.len().saturating_sub(1);
        self.pop_to(depth, cx);
    }

    /// Truncate the stack to `depth` levels (0 == root), giving back the
    /// query the level at `depth` was searched with.
    fn pop_to(&mut self, depth: usize, cx: &App) {
        if let Some(level) = self.stack.get_mut(depth) {
            self.query = std::mem::take(&mut level.parent_query);
        }
        self.stack.truncate(depth);
        self.error = None;
        self.index_labels();
        self.apply_filter(cx);
    }

    fn set_loading(&mut self, loading: bool) {
        self.loading = loading;
        if loading {
            self.error = None;
        }
    }

    fn set_error(&mut self, error: Option<String>) {
        self.error = error;
    }

    /// Breadcrumb labels including the root, from root to the current level.
    fn breadcrumbs(&self) -> Vec<SharedString> {
        let mut crumbs = Vec::with_capacity(self.stack.len() + 1);
        let from_tables = self
            .stack
            .first()
            .is_some_and(|level| !level.parent_query.starts_with(COMMAND_PREFIX));
        crumbs.push(if from_tables {
            t!("palette.root_crumb_tables").into()
        } else {
            t!("palette.root_crumb").into()
        });
        crumbs.extend(self.stack.iter().map(|level| level.crumb.clone()));
        crumbs
    }

    /// The search placeholder for the current level.
    fn placeholder(&self) -> SharedString {
        self.stack
            .last()
            .map(|level| level.placeholder.clone())
            .unwrap_or_else(|| t!("palette.placeholder").into())
    }

    fn set_query(&mut self, query: &str, cx: &mut Context<ListState<Self>>) {
        self.query = query.to_string();
        // Typing dismisses a stale connection error so the list reappears.
        self.error = None;
        self.apply_filter(cx);
        self.selected_index = if self.filtered.is_empty() {
            None
        } else {
            Some(IndexPath::new(0))
        };
        cx.notify();
    }

    /// Lower case the labels of the current level's items.
    fn index_labels(&mut self) {
        self.labels = self
            .level_items()
            .iter()
            .map(|item| item.label.to_lowercase())
            .collect();
    }

    fn apply_filter(&mut self, cx: &App) {
        if self.mode() == Some(PaletteMode::Objects) {
            self.objects = self.search_objects(cx);
            self.filtered = (0..self.objects.len()).collect();
            return;
        }
        let query = match self.mode() {
            Some(PaletteMode::Commands) => self.query[COMMAND_PREFIX.len_utf8()..].trim_start(),
            _ => self.query.as_str(),
        };
        if query.is_empty() {
            self.filtered = (0..self.labels.len()).collect();
            return;
        }

        let query: Vec<char> = query.to_lowercase().chars().collect();
        let mut scored: Vec<(usize, i64)> = self
            .labels
            .iter()
            .enumerate()
            .filter_map(|(ix, label)| Some((ix, fuzzy_score(label, &query)?)))
            .collect();
        // Stable, so equal scores keep the order the items were added in.
        scored.sort_by_key(|&(_, score)| std::cmp::Reverse(score));
        self.filtered = scored.into_iter().map(|(ix, _)| ix).collect();
    }

    fn search_objects(&self, cx: &App) -> Vec<CommandItem> {
        if self.query.trim().is_empty() {
            return Vec::new();
        }
        let Some(index) = cx.try_global::<ObjectIndex>() else {
            return Vec::new();
        };
        index
            .search(&self.query, |connection_id| {
                self.connections.contains_key(&connection_id)
            })
            .into_iter()
            .filter_map(|object| {
                let connection = self.connections.get(&object.connection_id)?;
                Some(CommandItem {
                    label: object.name.clone(),
                    group: String::new(),
                    kind: ItemKind::Object(ObjectRef {
                        connection_id: object.connection_id,
                        connection_name: connection.connection_name.clone(),
                        db_type: connection.db_type,
                        environment_type: connection.environment_type,
                        database_name: object.database_name,
                        schema_name: object.schema_name,
                        name: object.name,
                        kind: object.kind,
                    }),
                })
            })
            .collect()
    }

    /// The item shown at `row`.
    fn item_at(&self, row: usize) -> Option<&CommandItem> {
        self.current_items().get(*self.filtered.get(row)?)
    }

    pub fn selected_command(&self) -> Option<CommandItem> {
        let ix = self.selected_index?;
        self.item_at(ix.row).cloned()
    }
}

/// How well `query` matches `text` as a subsequence, higher for runs of
/// consecutive characters and for matches at the start of a word. `None`
/// when it doesn't match. Both are expected in lower case.
pub(crate) fn fuzzy_score(text: &str, query: &[char]) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let mut score: i64 = 0;
    let mut query_pos = 0;
    let mut last_match: Option<usize> = None;
    let mut previous: Option<char> = None;
    for (i, ch) in text.chars().enumerate() {
        if query_pos == query.len() {
            break;
        }
        if ch == query[query_pos] {
            let mut bonus: i64 = 1;
            if last_match.is_some_and(|last| last + 1 == i) {
                bonus += 10;
            }
            if matches!(previous, None | Some(' ' | '-' | '_' | '.')) {
                bonus += 5;
            }
            score += bonus;
            last_match = Some(i);
            query_pos += 1;
        }
        previous = Some(ch);
    }
    (query_pos == query.len()).then_some(score)
}

impl DatabaseRef {
    fn context(&self) -> ConnectionContext {
        ConnectionContext {
            connection_id: self.connection_id,
            connection_name: self.connection_name.clone(),
            db_type: self.db_type,
            database_name: self.database_name.clone(),
            schema_name: None,
            environment_type: Some(self.environment_type),
        }
    }
}

/// Build a leaf command item.
fn leaf(label: impl Into<String>, group: impl Into<String>, command: CommandType) -> CommandItem {
    CommandItem {
        label: label.into(),
        group: group.into(),
        kind: ItemKind::Command(command),
    }
}

/// A leaf for an action the keybindings page lists, labeled as it is there.
fn bound_leaf(action: &str, group: impl Into<String>, command: CommandType) -> CommandItem {
    debug_assert!(
        crate::keybindings::CUSTOMIZABLE_BINDINGS
            .iter()
            .any(|def| def.action == action),
        "{action} is not a customizable action"
    );
    leaf(action_label(action).to_string(), group, command)
}

/// The leaf actions shown at the bottom of a navigation drill-down.
fn database_action_leaves(database: &DatabaseRef) -> Vec<CommandItem> {
    let mut leaves = vec![new_query_leaf(database), new_script_leaf(database)];
    if database.db_type.supports_sql() {
        leaves.push(CommandItem {
            label: t!("palette.commands.open_sql_file").into(),
            group: t!("palette.groups.action").into(),
            kind: ItemKind::Command(CommandType::OpenSqlFile(database.clone())),
        });
        leaves.push(CommandItem {
            label: t!("palette.commands.run_sql_file").into(),
            group: t!("palette.groups.action").into(),
            kind: ItemKind::Command(CommandType::RunSqlFile(database.clone())),
        });
    }
    if database.db_type.dialect().client_tools().is_some() && !database.database_name.is_empty() {
        leaves.push(CommandItem {
            label: t!("palette.commands.back_up").into(),
            group: t!("palette.groups.action").into(),
            kind: ItemKind::Command(CommandType::BackupDatabase(database.clone())),
        });
        leaves.push(CommandItem {
            label: t!("palette.commands.restore").into(),
            group: t!("palette.groups.action").into(),
            kind: ItemKind::Command(CommandType::RestoreDatabase(database.clone())),
        });
    }
    if database.db_type.dialect().supports_process_list() {
        leaves.push(CommandItem {
            label: t!("palette.commands.process_list").into(),
            group: t!("palette.groups.action").into(),
            kind: ItemKind::Command(CommandType::OpenProcessList(database.clone())),
        });
    }
    leaves
}

/// What can be done with a table or view found by the search.
fn object_action_leaves(object: &ObjectRef) -> Vec<CommandItem> {
    let group: String = t!("palette.groups.action").into();
    let mut leaves = vec![CommandItem {
        label: t!("palette.objects.query").into(),
        group: group.clone(),
        kind: ItemKind::Command(CommandType::QueryObject(object.clone())),
    }];
    if object.db_type.supports_table_operations() {
        leaves.push(CommandItem {
            label: t!("palette.objects.open_structure").into(),
            group: group.clone(),
            kind: ItemKind::Command(CommandType::OpenObjectStructure(object.clone())),
        });
    }
    leaves.push(CommandItem {
        label: t!("palette.objects.copy_name").into(),
        group,
        kind: ItemKind::Command(CommandType::CopyObjectName(object.clone())),
    });
    leaves
}

fn new_query_leaf(database: &DatabaseRef) -> CommandItem {
    CommandItem {
        label: t!("palette.commands.new_query").into(),
        group: t!("palette.groups.action").into(),
        kind: ItemKind::Command(CommandType::NewQueryForDatabase(database.clone())),
    }
}

fn new_script_leaf(database: &DatabaseRef) -> CommandItem {
    CommandItem {
        label: t!("palette.commands.new_script").into(),
        group: t!("palette.groups.action").into(),
        kind: ItemKind::Command(CommandType::NewScriptForDatabase(database.clone())),
    }
}

/// A navigable database item under a connection.
fn database_item(connection: &ConnectionRef, database: blanco_core::ListedDatabase) -> CommandItem {
    let name = database.name;
    let group = if database.is_template {
        t!("palette.groups.template_database")
    } else {
        t!("palette.groups.database")
    };
    CommandItem {
        label: name.clone(),
        group: group.into(),
        kind: ItemKind::Database(DatabaseRef {
            connection_id: connection.connection_id,
            connection_name: connection.connection_name.clone(),
            db_type: connection.db_type,
            environment_type: connection.environment_type,
            database_name: name,
        }),
    }
}

fn build_commands(
    sidebar: &WeakEntity<ConnectionsPanel>,
    editor_panel: &WeakEntity<EditorPanel>,
    cx: &App,
) -> Vec<CommandItem> {
    let query = t!("palette.groups.query");
    let results = t!("palette.groups.results");
    let file = t!("palette.groups.file");
    let tab = t!("palette.groups.tab");
    let connection = t!("palette.groups.connection");
    let view = t!("palette.groups.view");
    let edit = t!("palette.groups.edit");
    let window = t!("palette.groups.window");
    let dashboard = t!("palette.groups.dashboard");
    let mut commands = vec![
        bound_leaf("RunQuery", query.clone(), CommandType::RunQuery),
        bound_leaf("ExplainQuery", query.clone(), CommandType::ExplainQuery),
        bound_leaf(
            "ExplainAnalyzeQuery",
            query.clone(),
            CommandType::ExplainAnalyzeQuery,
        ),
        bound_leaf("FormatQuery", query.clone(), CommandType::FormatQuery),
        bound_leaf(
            "ToggleFilterBar",
            results.clone(),
            CommandType::ToggleFilterBar,
        ),
        bound_leaf(
            "ToggleRowDetail",
            results.clone(),
            CommandType::ToggleRowDetail,
        ),
        bound_leaf(
            "ToggleFocusEditorResults",
            results.clone(),
            CommandType::ToggleFocusEditorResults,
        ),
        bound_leaf("SaveTab", file.clone(), CommandType::SaveTab),
        bound_leaf("SaveTabAs", file.clone(), CommandType::SaveTabAs),
        leaf(
            t!("palette.commands.open_themes_folder"),
            t!("palette.groups.appearance"),
            CommandType::OpenThemesFolder,
        ),
        leaf(
            t!("palette.commands.new_snippet"),
            tab.clone(),
            CommandType::NewSnippet,
        ),
        leaf(
            t!("palette.commands.new_connection"),
            connection.clone(),
            CommandType::OpenNewConnectionModal,
        ),
        leaf(
            t!("palette.commands.import_connections"),
            connection.clone(),
            CommandType::ImportConnections,
        ),
        leaf(
            t!("palette.commands.export_connections"),
            connection.clone(),
            CommandType::ExportConnections,
        ),
        leaf(
            t!("palette.commands.open_database_file"),
            connection.clone(),
            CommandType::OpenDatabaseFile,
        ),
        leaf(
            t!("palette.commands.new_sqlite_database"),
            connection.clone(),
            CommandType::NewSqliteDatabase,
        ),
        leaf(
            t!("palette.commands.new_duckdb_database"),
            connection.clone(),
            CommandType::NewDuckdbDatabase,
        ),
        bound_leaf("OpenSettings", view.clone(), CommandType::OpenSettings),
        bound_leaf("OpenTerminal", view.clone(), CommandType::OpenTerminal),
        bound_leaf("ToggleSidebar", view.clone(), CommandType::ToggleSidebar),
        bound_leaf("CommitChanges", edit.clone(), CommandType::CommitChanges),
        bound_leaf(
            "RollbackChanges",
            edit.clone(),
            CommandType::RollbackChanges,
        ),
        leaf(
            t!("palette.commands.clear_comparison_selection"),
            results.clone(),
            CommandType::ClearCompareSelection,
        ),
    ];
    for (format, copy) in [
        ("CSV", CommandType::CopyAsCSV),
        ("TSV", CommandType::CopyAsTSV),
        ("JSON", CommandType::CopyAsJSON),
        ("SQL", CommandType::CopyAsSQL),
        ("Markdown", CommandType::CopyAsMarkdown),
        ("HTML", CommandType::CopyAsHTML),
    ] {
        commands.push(leaf(
            t!("palette.commands.copy_as", format = format),
            results.clone(),
            copy,
        ));
    }
    for (format, export) in [
        ("CSV", CommandType::ExportAsCSV),
        ("TSV", CommandType::ExportAsTSV),
        ("JSON", CommandType::ExportAsJSON),
        ("SQL", CommandType::ExportAsSQL),
        ("Markdown", CommandType::ExportAsMarkdown),
        ("HTML", CommandType::ExportAsHTML),
    ] {
        commands.push(leaf(
            t!("palette.commands.export_as", format = format),
            results.clone(),
            export,
        ));
    }
    commands.extend([
        leaf(
            t!("palette.commands.render_whitespace"),
            view.clone(),
            CommandType::ToggleRenderWhitespace,
        ),
        leaf(
            t!("palette.commands.word_wrap"),
            view.clone(),
            CommandType::ToggleWordWrap,
        ),
        bound_leaf("CloseActiveTab", tab.clone(), CommandType::CloseActiveTab),
        bound_leaf("CloseOtherTabs", tab.clone(), CommandType::CloseOtherTabs),
        bound_leaf(
            "CloseTabsToTheLeft",
            tab.clone(),
            CommandType::CloseTabsToTheLeft,
        ),
        bound_leaf(
            "CloseTabsToTheRight",
            tab.clone(),
            CommandType::CloseTabsToTheRight,
        ),
        bound_leaf("CloseAllTabs", tab.clone(), CommandType::CloseAllTabs),
        bound_leaf("NewQueryTab", tab.clone(), CommandType::NewQueryTab),
        leaf(
            t!("palette.commands.move_tab_to_new_window"),
            tab.clone(),
            CommandType::MoveTabToNewWindow,
        ),
        bound_leaf("NewWindow", window.clone(), CommandType::NewWindow),
        bound_leaf("CloseWindow", window, CommandType::CloseWindow),
        bound_leaf("ActivateNextTab", tab.clone(), CommandType::ActivateNextTab),
        bound_leaf(
            "ActivatePreviousTab",
            tab.clone(),
            CommandType::ActivatePreviousTab,
        ),
        bound_leaf("ToggleResults", view, CommandType::ToggleResults),
        bound_leaf("CancelQuery", query.clone(), CommandType::CancelQuery),
        bound_leaf(
            "ImportTableData",
            connection.clone(),
            CommandType::ImportTableData,
        ),
        bound_leaf(
            "ExportTableData",
            connection.clone(),
            CommandType::ExportTableData,
        ),
        bound_leaf(
            "RefreshConnections",
            connection,
            CommandType::RefreshConnections,
        ),
        bound_leaf("ReopenClosedTab", tab, CommandType::ReopenClosedTab),
        leaf(
            t!("palette.commands.new_dashboard"),
            dashboard.clone(),
            CommandType::NewDashboard,
        ),
    ]);
    for item in crate::editor::dashboard::DashboardDirectory::dashboards(cx) {
        commands.push(leaf(
            t!("palette.commands.open_dashboard", name = item.name),
            dashboard.clone(),
            CommandType::OpenDashboard(item.id),
        ));
    }

    // SQL editing commands do not apply to Redis or tabs without an editor.
    if editor_panel
        .upgrade()
        .is_some_and(|panel| panel.read(cx).active_tab_edits_sql())
    {
        let after_format = commands
            .iter()
            .position(|command| matches!(command.kind, ItemKind::Command(CommandType::FormatQuery)))
            .map_or(commands.len(), |ix| ix + 1);
        commands.splice(
            after_format..after_format,
            [
                bound_leaf(
                    "UpperCaseKeywords",
                    query.clone(),
                    CommandType::UpperCaseKeywords,
                ),
                bound_leaf("LowerCaseKeywords", query, CommandType::LowerCaseKeywords),
                bound_leaf("ToggleLineComment", edit, CommandType::ToggleLineComment),
            ],
        );
    }

    add_tab_commands(&mut commands, editor_panel, cx);
    add_theme_commands(&mut commands, cx);
    add_connection_commands(&mut commands, sidebar, cx);

    commands
}

fn add_tab_commands(
    commands: &mut Vec<CommandItem>,
    editor_panel: &WeakEntity<EditorPanel>,
    cx: &App,
) {
    let Some(editor_panel) = editor_panel.upgrade() else {
        return;
    };
    for (index, title) in editor_panel.read(cx).tab_titles(cx).into_iter().enumerate() {
        commands.push(leaf(
            t!("palette.commands.go_to_tab", title = title),
            t!("palette.groups.tab"),
            CommandType::ActivateEditorTab(index),
        ));
    }
}

fn add_theme_commands(commands: &mut Vec<CommandItem>, cx: &App) {
    let mut names: Vec<String> = gpui_component::ThemeRegistry::global(cx)
        .themes()
        .keys()
        .map(|name| name.to_string())
        .collect();
    names.sort();
    let view = t!("palette.groups.view");
    for name in names {
        commands.push(leaf(
            t!("palette.commands.theme", name = name),
            view.clone(),
            CommandType::SwitchTheme(name),
        ));
    }
}

fn add_connection_commands(
    commands: &mut Vec<CommandItem>,
    sidebar: &WeakEntity<ConnectionsPanel>,
    cx: &App,
) {
    let Some(sidebar) = sidebar.upgrade() else {
        return;
    };
    for connection in &sidebar.read(cx).connections {
        let Some(connection_id) = connection.id else {
            continue;
        };
        commands.push(CommandItem {
            label: connection.name.clone(),
            group: t!("palette.groups.connection").into(),
            kind: ItemKind::Connection(ConnectionRef {
                connection_id,
                connection_name: connection.name.clone(),
                db_type: connection.db_type,
                environment_type: connection.environment_type,
                default_database: connection.database_name.clone().unwrap_or_default(),
                pinned_database: connection.pinned_database().map(str::to_string),
            }),
        });
    }
}

pub struct CommandPaletteItemElement {
    ix: IndexPath,
    command: CommandItem,
    selected: bool,
    muted_color: gpui::Hsla,
    selected_bg: gpui::Hsla,
    selected_fg: gpui::Hsla,
    keybinding: Option<gpui_component::kbd::Kbd>,
    /// The icon and its color, for a table or view.
    object_icon: Option<(blanco_ui::IconName, gpui::Hsla)>,
}

impl CommandPaletteItemElement {
    pub fn new(
        ix: IndexPath,
        command: CommandItem,
        selected: bool,
        muted_color: gpui::Hsla,
        selected_bg: gpui::Hsla,
        selected_fg: gpui::Hsla,
        keybinding: Option<gpui_component::kbd::Kbd>,
    ) -> Self {
        Self {
            ix,
            command,
            selected,
            muted_color,
            selected_bg,
            selected_fg,
            keybinding,
            object_icon: None,
        }
    }

    fn object_icon(mut self, icon: blanco_ui::IconName, color: gpui::Hsla) -> Self {
        self.object_icon = Some((icon, color));
        self
    }
}

impl Selectable for CommandPaletteItemElement {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for CommandPaletteItemElement {
    type Element = gpui::Stateful<gpui::Div>;

    fn into_element(self) -> Self::Element {
        let id = gpui::ElementId::Name(format!("cmd-{}", self.ix.row).into());
        let selected = self.selected;
        let selected_bg = self.selected_bg;
        let selected_fg = self.selected_fg;
        let group_color = if selected {
            selected_fg
        } else {
            self.muted_color
        };
        let navigable = self.command.is_navigable();
        if let ItemKind::Object(object) = &self.command.kind {
            let (icon, icon_color) = self
                .object_icon
                .unwrap_or((blanco_ui::IconName::Sheet, group_color));
            return div()
                .id(id)
                .w_full()
                .px_2()
                .py_1()
                .rounded(px(4.))
                .cursor_pointer()
                .when(selected, |el| el.bg(selected_bg).text_color(selected_fg))
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .text_sm()
                        .child(
                            gpui_component::Icon::new(icon)
                                .size_4()
                                .flex_shrink_0()
                                .text_color(icon_color),
                        )
                        .child(div().flex_shrink_0().child(object.name.clone()))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(group_color)
                                .child(object.location()),
                        )
                        // The connection is a column of its own, as in the
                        // editor's completions, so rows line up by it.
                        .child(
                            div()
                                .flex_shrink_0()
                                .max_w(px(160.))
                                .truncate()
                                .text_xs()
                                .text_color(group_color)
                                .child(object.connection_name.clone()),
                        )
                        .child(
                            div()
                                .w(px(8.))
                                .flex_shrink_0()
                                .text_color(group_color)
                                .when(selected, |this| this.child("›")),
                        ),
                );
        }
        div()
            .id(id)
            .w_full()
            .px_2()
            .py_1()
            .rounded(px(4.))
            .cursor_pointer()
            .when(selected, |el| el.bg(selected_bg).text_color(selected_fg))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_sm()
                    .child(div().text_color(group_color).child(self.command.group))
                    .child(div().text_color(group_color).child("/"))
                    .child(div().flex_1().child(self.command.label))
                    .when_some(self.keybinding, |this, kbd| this.child(kbd))
                    // A chevron marks items that drill into another level.
                    .when(navigable, |this| {
                        this.child(div().text_color(group_color).child("›"))
                    }),
            )
    }
}

impl ListDelegate for CommandPaletteDelegate {
    type Item = CommandPaletteItemElement;

    fn items_count(&self, _section: usize, _cx: &App) -> usize {
        self.filtered.len()
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<Self::Item> {
        let selected = self.selected_index == Some(ix);
        let command = self.item_at(ix.row)?.clone();
        let theme = cx.theme();
        let muted_color = theme.muted_foreground;
        let selected_bg = theme.accent;
        let selected_fg = theme.accent_foreground;
        let keybinding = match &command.kind {
            ItemKind::Command(ct) => keybinding_for_command(ct, window),
            _ => None,
        };
        let object_icon = match &command.kind {
            ItemKind::Object(object) => {
                let (icon, color) = object.icon();
                Some((icon, color(theme)))
            }
            _ => None,
        };
        let element = CommandPaletteItemElement::new(
            ix,
            command,
            selected,
            muted_color,
            selected_bg,
            selected_fg,
            keybinding,
        );
        Some(match object_icon {
            Some((icon, color)) => element.object_icon(icon, color),
            None => element,
        })
    }

    fn perform_search(
        &mut self,
        query: &str,
        _window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> gpui::Task<()> {
        self.query = query.to_string();
        self.apply_filter(cx);
        cx.notify();
        gpui::Task::ready(())
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) {
        self.selected_index = ix;
        cx.notify();
    }

    fn confirm(
        &mut self,
        _secondary: bool,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) {
    }

    fn cancel(&mut self, _window: &mut Window, _cx: &mut Context<ListState<Self>>) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(text: &str, query: &str) -> Option<i64> {
        fuzzy_score(text, &query.chars().collect::<Vec<_>>())
    }

    #[test]
    fn test_fuzzy_score_exact_match() {
        assert!(score("run query", "run query").is_some());
    }

    #[test]
    fn test_fuzzy_score_prefix() {
        assert!(score("run query", "run").is_some());
    }

    #[test]
    fn test_fuzzy_score_subsequence() {
        assert!(score("switch to dark theme", "std").is_some());
    }

    #[test]
    fn test_fuzzy_score_no_match() {
        assert!(score("run query", "xyz").is_none());
    }

    #[test]
    fn test_fuzzy_score_empty_query() {
        assert!(score("run query", "").is_some());
    }

    #[test]
    fn test_fuzzy_score_consecutive_beats_spread() {
        let consecutive = score("close tab", "clot").unwrap();
        let spread = score("clear history", "clt").unwrap();
        assert!(consecutive > spread);
    }
}

#[cfg(test)]
mod visual_tests {
    use database::DatabaseService;
    use gpui::{Focusable, TestAppContext, VisualTestContext};
    use gpui_component::Root;

    use crate::app::{BlancoApp, ToggleCommandPalette};
    use crate::app_settings::AppSettings;
    use crate::settings::Settings;
    use app_database::AppDatabase;

    fn setup_app(cx: &mut TestAppContext) -> (gpui::Entity<BlancoApp>, gpui::WindowHandle<Root>) {
        cx.executor().allow_parking();

        let mut app: Option<gpui::Entity<BlancoApp>> = None;
        let window_handle = cx.update(|cx| {
            gpui_component::init(cx);
            gpui_tokio::init(cx);
            super::CommandPalette::init(cx);

            let runtime_handle = gpui_tokio::Tokio::handle(cx);

            let app_database = runtime_handle
                .block_on(AppDatabase::new_in_memory(runtime_handle.clone()))
                .expect("failed to create in-memory database");
            // Seed one saved connection so the first-run "new connection" dialog stays
            // closed; it would otherwise open mid-test and steal focus from the palette.
            runtime_handle
                .block_on(
                    app_database.save_connection(&app_database::ConnectionData::new_sqlite(
                        "test".to_string(),
                        ":memory:".to_string(),
                    )),
                )
                .expect("failed to seed connection");
            cx.set_global(app_database);

            let db_service = DatabaseService::new(runtime_handle);
            cx.set_global(db_service);
            crate::object_index::ObjectIndex::init(cx);

            let settings = AppSettings::new(Settings::default());
            cx.set_global(settings);

            crate::app::init_menus(cx);
            crate::windows::init(cx);
            let (window_handle, blanco_app) =
                crate::windows::open_new(None, cx).expect("failed to open window");
            app = Some(blanco_app);
            window_handle
        });

        (app.expect("app should be set"), window_handle)
    }

    #[gpui::test]
    async fn test_toggle_command_palette_shows_and_filters(cx: &mut TestAppContext) {
        let (app, window_handle) = setup_app(cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        let palette = app.read_with(&cx, |app, _| app.command_palette().clone());

        assert!(
            !palette.read_with(&cx, |p, _| p.is_visible()),
            "palette should start hidden"
        );

        // The dispatched action only routes to BlancoApp's handler when its
        // tracked focus handle (or a descendant) is focused, so mirror the real
        // app by focusing it first.
        cx.update(|window, cx| {
            let handle = app.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            window.dispatch_action(Box::new(ToggleCommandPalette), cx);
        });
        cx.run_until_parked();

        assert!(
            palette.read_with(&cx, |p, _| p.is_visible()),
            "palette should be visible after toggle"
        );

        palette.update_in(&mut cx, |p, window, cx| {
            p.set_query_for_test(">format sql", window, cx);
        });
        cx.run_until_parked();

        let labels = palette.read_with(&cx, |p, cx| p.filtered_labels(cx));
        assert!(
            labels.iter().any(|l| l == "Format SQL"),
            "filtered list should contain 'Format SQL', got {labels:?}"
        );
        assert!(
            !labels.iter().any(|l| l == "Run current statement"),
            "non-matching commands should be filtered out, got {labels:?}"
        );
    }

    /// SQL editing commands are offered on SQL editor tabs only.
    #[gpui::test]
    async fn keyword_case_commands_need_an_sql_tab(cx: &mut TestAppContext) {
        for (db_type, offered) in [
            (database::DatabaseType::SQLite, true),
            (database::DatabaseType::Redis, false),
        ] {
            let harness = crate::test_harness::TestHarness::new_with_db_type(cx, db_type);
            let editor_panel = harness.editor_panel.downgrade();
            let labels: Vec<String> = cx.update(|cx| {
                super::build_commands(&gpui::WeakEntity::new_invalid(), &editor_panel, cx)
                    .into_iter()
                    .map(|command| command.label)
                    .collect()
            });
            for label in [
                "Upper case keywords",
                "Lower case keywords",
                "Toggle line comment",
            ] {
                assert_eq!(
                    labels.iter().any(|existing| existing == label),
                    offered,
                    "{db_type:?}: {label}"
                );
            }
        }
    }

    #[gpui::test]
    async fn test_execute_command_toggles_sidebar(cx: &mut TestAppContext) {
        let (app, window_handle) = setup_app(cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        let palette = app.read_with(&cx, |app, _| app.command_palette().clone());

        let collapsed_before = app.read_with(&cx, |app, _| app.sidebar_collapsed());

        // Mirror the real app where the editor holds focus when the palette is
        // opened, so hide() restores focus to a node under BlancoApp's action
        // handlers and the dispatched command is routed correctly.
        cx.update(|window, cx| {
            let handle = app.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            window.dispatch_action(Box::new(ToggleCommandPalette), cx);
        });
        cx.run_until_parked();

        palette.update_in(&mut cx, |p, window, cx| {
            p.set_query_for_test("> toggle sidebar", window, cx);
        });
        cx.run_until_parked();

        palette.update_in(&mut cx, |p, window, cx| {
            p.activate_selected(window, cx);
        });
        cx.run_until_parked();

        let collapsed_after = app.read_with(&cx, |app, _| app.sidebar_collapsed());
        assert_ne!(
            collapsed_before, collapsed_after,
            "executing Toggle Sidebar command should flip sidebar_collapsed"
        );
    }

    /// Without the command prefix the palette searches the tables and views
    /// the index holds, on every connection, and the prefix brings the
    /// commands back.
    #[gpui::test]
    async fn palette_searches_indexed_tables_without_the_prefix(cx: &mut TestAppContext) {
        use crate::app::GoToTable;
        use crate::object_index::ObjectIndex;
        use blanco_core::EntityType;

        let (app, window_handle) = setup_app(cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.run_until_parked();

        let connection_id = cx.update(|_, cx| {
            app.read(cx)
                .sidebar()
                .read(cx)
                .connections
                .iter()
                .find_map(|connection| connection.id)
                .expect("the seeded connection")
        });
        cx.update(|_, cx| {
            ObjectIndex::record_schema(
                connection_id,
                "shop".into(),
                Some("public".into()),
                vec![
                    ("product_reviews".into(), EntityType::Table),
                    ("products".into(), EntityType::Table),
                    ("orders".into(), EntityType::Table),
                ],
                cx,
            );
            ObjectIndex::record_schema(
                connection_id,
                "archive".into(),
                Some("public".into()),
                vec![("product_reviews".into(), EntityType::View)],
                cx,
            );
        });
        cx.run_until_parked();

        let palette = app.read_with(&cx, |app, _| app.command_palette().clone());
        cx.update(|window, cx| {
            let handle = app.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
            window.dispatch_action(Box::new(GoToTable), cx);
        });
        cx.run_until_parked();

        palette.update_in(&mut cx, |p, window, cx| {
            p.set_query_for_test("product_", window, cx);
        });
        let labels = palette.read_with(&cx, |p, cx| p.filtered_labels(cx));
        assert_eq!(
            labels,
            vec!["product_reviews", "product_reviews"],
            "both databases' product_reviews and nothing else, got {labels:?}"
        );

        palette.update_in(&mut cx, |p, window, cx| {
            p.set_query_for_test("archive.prod", window, cx);
        });
        let objects = palette.read_with(&cx, |p, cx| p.filtered_objects(cx));
        assert_eq!(
            objects,
            vec![("archive".to_string(), "product_reviews".to_string())],
            "a database in front narrows the search to it"
        );

        palette.update_in(&mut cx, |p, window, cx| {
            p.set_query_for_test(">product", window, cx);
        });
        let labels = palette.read_with(&cx, |p, cx| p.filtered_labels(cx));
        assert!(
            !labels.iter().any(|label| label == "product_reviews"),
            "the command prefix searches commands only, got {labels:?}"
        );
    }

    #[gpui::test]
    async fn test_database_item_pushes_new_query_leaf(cx: &mut TestAppContext) {
        use super::{CommandItem, DatabaseRef, ItemKind};
        use database::DatabaseType;

        let (app, window_handle) = setup_app(cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        let palette = app.read_with(&cx, |app, _| app.command_palette().clone());

        cx.update(|window, cx| {
            window.dispatch_action(Box::new(ToggleCommandPalette), cx);
        });
        cx.run_until_parked();

        // Activating a database item drills into a level holding its action
        // leaves, with the database name in the breadcrumb trail.
        palette.update_in(&mut cx, |p, window, cx| {
            let item = CommandItem {
                label: "mydb".into(),
                group: "Database".into(),
                kind: ItemKind::Database(DatabaseRef {
                    connection_id: 1,
                    connection_name: "Postgres Test".into(),
                    db_type: DatabaseType::PostgreSQL,
                    environment_type: Default::default(),
                    database_name: "mydb".into(),
                }),
            };
            p.activate_item_for_test(item, window, cx);
        });
        cx.run_until_parked();

        let labels = palette.read_with(&cx, |p, cx| p.filtered_labels(cx));
        assert_eq!(
            labels,
            vec![
                "New query",
                "New script",
                "Open SQL file…",
                "Run SQL file…",
                "Back up…",
                "Restore…",
                "Process list",
            ],
            "a PostgreSQL database level should hold the new tab, SQL file, backup and process list leaves, got {labels:?}"
        );

        let crumbs = palette.read_with(&cx, |p, cx| p.breadcrumbs_for_test(cx));
        assert!(
            crumbs.iter().any(|c| c == "mydb"),
            "breadcrumb trail should include the database name, got {crumbs:?}"
        );
    }
}
