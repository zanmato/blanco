//! The terminals under a window's editor, in tabs of their own. Each shell
//! starts in the agent workspace folder with the MCP server's details, an
//! access key of its own and its terminal's id in the environment, by which
//! the server knows what a coding agent launched there (claude, opencode,
//! codex, ...) may reach and whose window it looks at. A terminal can be
//! opened for one connection, which is then all its agents reach.

use std::collections::HashMap;
use std::sync::Arc;

use blanco_terminal::element::TerminalStyle;
use blanco_terminal::palette::TerminalPalette;
use blanco_terminal::view::{TerminalView, TerminalViewEvent};
use blanco_terminal::{Terminal, TerminalSpawn};
use blanco_ui::{IconName, Tab, TabBar};
use gpui::{
    App, AppContext as _, Context, Entity, Focusable as _, IntoElement, ParentElement, Render,
    SharedString, Styled, Subscription, Window, div, px,
};
use gpui_component::{
    ActiveTheme as _, Sizable as _, Theme, WindowExt as _,
    button::{Button, ButtonVariants as _},
    notification::NotificationType,
    v_flex,
};
use uuid::Uuid;

use crate::app_settings::AppSettings;
use crate::editor::EditorPanel;
use crate::mcp::access::AccessRegistry;
use crate::mcp::{McpService, McpStatus, discovery};

struct PanelTerminal {
    id: Uuid,
    /// Numbers the terminal in its title until its program sets one.
    number: usize,
    /// The one connection its agents reach, when it was opened for one.
    connection: Option<(i64, String)>,
    view: Entity<TerminalView>,
    /// Ends the terminal's key when the terminal goes, however it goes.
    access: Option<Arc<AccessRegistry>>,
    _subscription: Subscription,
}

impl Drop for PanelTerminal {
    fn drop(&mut self) {
        if let Some(access) = &self.access {
            access.forget_terminal(self.id);
        }
    }
}

pub(crate) struct TerminalPanel {
    editor_panel: Entity<EditorPanel>,
    terminals: Vec<PanelTerminal>,
    active: usize,
    open: bool,
}

impl TerminalPanel {
    pub(crate) fn new(editor_panel: Entity<EditorPanel>) -> Self {
        Self {
            editor_panel,
            terminals: Vec::new(),
            active: 0,
            open: false,
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn has_terminal(&self, id: Uuid) -> bool {
        self.terminals.iter().any(|terminal| terminal.id == id)
    }

    /// Show or hide the terminals. Shells keep running while hidden, and
    /// showing the panel without any starts one.
    pub(crate) fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open {
            self.hide(window, cx);
        } else if self.terminals.is_empty() {
            self.open_terminal(window, cx);
        } else {
            self.open = true;
            self.focus_active(window, cx);
            cx.notify();
        }
    }

    fn hide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focused = self.active_is_focused(window, cx);
        self.open = false;
        if focused {
            self.focus_editor(window, cx);
        }
        cx.notify();
    }

    /// Start a shell. The MCP server is started
    /// first so the agents launched from the shell find it.
    pub(crate) fn open_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_terminal_for(None, window, cx);
    }

    /// Start a shell whose agents reach only `connection` when given.
    pub(crate) fn open_terminal_for(
        &mut self,
        connection: Option<(i64, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !McpService::global(cx).is_running() {
            McpService::start(cx);
        }
        let id = Uuid::new_v4();
        let connection_id = connection.as_ref().map(|(id, _)| *id);
        let terminal = match spawn_terminal(id, connection_id, window, cx) {
            Ok(terminal) => terminal,
            Err(error) => {
                tracing::error!("Failed to start a terminal: {error:#}");
                window.push_notification(
                    (
                        NotificationType::Error,
                        t!("editor.terminal_start_failed", error = format!("{error:#}"))
                            .into_owned(),
                    ),
                    cx,
                );
                return;
            }
        };
        let view = cx.new(|cx| TerminalView::new(terminal, style_from_theme, window, cx));
        let subscription =
            cx.subscribe_in(&view, window, |this, view, event, window, cx| match event {
                TerminalViewEvent::Exited => {
                    if let Some(index) = this
                        .terminals
                        .iter()
                        .position(|terminal| terminal.view == *view)
                    {
                        this.close(index, window, cx);
                    }
                }
                TerminalViewEvent::TitleChanged(_) => cx.notify(),
            });
        let number = (1..)
            .find(|number| {
                self.terminals
                    .iter()
                    .all(|terminal| terminal.number != *number)
            })
            .unwrap_or(1);
        self.terminals.push(PanelTerminal {
            id,
            number,
            connection,
            view,
            access: cx
                .try_global::<McpService>()
                .map(|service| service.access().clone()),
            _subscription: subscription,
        });
        self.active = self.terminals.len() - 1;
        self.open = true;
        self.focus_active(window, cx);
        cx.notify();
    }

    /// Close a terminal, ending its shell. The panel goes with the last one.
    fn close(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.terminals.len() {
            return;
        }
        let focused = self.active_is_focused(window, cx);
        self.terminals.remove(index);
        if index < self.active {
            self.active -= 1;
        }
        self.active = self.active.min(self.terminals.len().saturating_sub(1));
        if self.terminals.is_empty() {
            self.open = false;
            if focused {
                self.focus_editor(window, cx);
            }
        } else if focused {
            self.focus_active(window, cx);
        }
        cx.notify();
    }

    fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index < self.terminals.len() {
            self.active = index;
            self.focus_active(window, cx);
            cx.notify();
        }
    }

    pub(crate) fn active_view(&self) -> Option<&Entity<TerminalView>> {
        self.terminals
            .get(self.active)
            .map(|terminal| &terminal.view)
    }

    fn active_is_focused(&self, window: &Window, cx: &App) -> bool {
        self.active_view()
            .is_some_and(|view| view.focus_handle(cx).is_focused(window))
    }

    fn focus_active(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(view) = self.active_view() {
            let focus_handle = view.focus_handle(cx);
            window.focus(&focus_handle, cx);
        }
    }

    fn focus_editor(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor_panel
            .update(cx, |panel, cx| panel.focus_active_tab(window, cx));
    }

    #[cfg(test)]
    pub(crate) fn terminal_ids(&self) -> Vec<Uuid> {
        self.terminals.iter().map(|terminal| terminal.id).collect()
    }

    #[cfg(test)]
    pub(crate) fn close_for_test(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close(index, window, cx);
    }

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        TabBar::new("terminal-tabs")
            .segmented()
            .w_full()
            .selected_index(self.active)
            .last_empty_space(
                Button::new("new-terminal")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Plus)
                    .tooltip(SharedString::from(t!("editor.terminal.new")))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_terminal(window, cx);
                    })),
            )
            .suffix(div())
            .on_click({
                let activate = cx.listener(|this, index: &usize, window, cx| {
                    this.activate(*index, window, cx);
                });
                move |index, _, window, cx| activate(index, window, cx)
            })
            .children(self.terminals.iter().enumerate().map(|(index, terminal)| {
                let title = terminal
                    .view
                    .read(cx)
                    .terminal()
                    .read(cx)
                    .title()
                    .filter(|title| !title.trim().is_empty())
                    .map(|title| shorten(title, 32))
                    .unwrap_or_else(|| match &terminal.connection {
                        Some((_, name)) => shorten(name, 32),
                        None => t!("editor.terminal.title", number = terminal.number).into_owned(),
                    });
                Tab::new().label(title).suffix(
                    div()
                        .pr_1()
                        .child(
                            Button::new(("close-terminal", index))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .tooltip(SharedString::from(t!("editor.terminal.close")))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.close(index, window, cx);
                                })),
                        )
                        .into_any_element(),
                )
            }))
    }
}

impl Render for TerminalPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .min_w_0()
            .child(
                div()
                    .flex_none()
                    .min_w_0()
                    .p(crate::app::PANEL_GAP)
                    .child(self.render_tabs(cx)),
            )
            .children(self.scope_bar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px_1()
                    .pb_1()
                    .children(self.active_view().cloned()),
            )
    }
}

impl TerminalPanel {
    /// What the agents of a terminal opened for one connection reach.
    fn scope_bar(&self, cx: &App) -> Option<impl IntoElement + use<>> {
        let (_, name) = self.terminals.get(self.active)?.connection.as_ref()?;
        let writes = McpService::global(cx)
            .access()
            .terminal_key()
            .map(|key| key.writes)
            .unwrap_or(app_database::AccessKeyWrites::Ask);
        let text = match writes {
            app_database::AccessKeyWrites::ReadOnly => {
                t!("editor.terminal.scope_read_only", connection = name)
            }
            _ => t!("editor.terminal.scope", connection = name),
        };
        Some(
            div()
                .flex_none()
                .mx_1()
                .mb_1()
                .px_2()
                .py_1()
                .rounded(cx.theme().radius)
                .bg(cx.theme().secondary)
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(SharedString::from(text)),
        )
    }
}

fn shorten(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let start: String = text.chars().take(limit.saturating_sub(1)).collect();
    format!("{start}…")
}

/// Start the user's shell in the agent workspace, with a key of its own that
/// the workspace MCP configs send with every request. They send
/// `BLANCO_TERMINAL_ID` too, though the key already tells the server which
/// terminal an agent runs in.
fn spawn_terminal(
    id: Uuid,
    connection: Option<i64>,
    window: &mut Window,
    cx: &mut App,
) -> anyhow::Result<Entity<Terminal>> {
    let workspace = discovery::workspace_dir();
    if let Err(error) = std::fs::create_dir_all(&workspace) {
        tracing::warn!("Failed to create the agent workspace: {error}");
    }
    let mut env = HashMap::new();
    env.insert(
        "BLANCO_MCP_WORKSPACE".to_string(),
        workspace.to_string_lossy().to_string(),
    );
    env.insert("BLANCO_TERMINAL_ID".to_string(), id.to_string());
    if let McpStatus::Running { port } = McpService::global(cx).status() {
        env.insert("BLANCO_MCP_URL".to_string(), discovery::server_url(*port));
    }
    if let Some(key) = McpService::terminal_key(id, connection, cx) {
        env.insert(discovery::KEY_VARIABLE.to_string(), key);
    }

    let spawn = TerminalSpawn {
        program: None,
        args: Vec::new(),
        working_directory: Some(workspace),
        env,
        ..TerminalSpawn::default()
    };
    let window_id = window.window_handle().window_id().as_u64();
    Terminal::spawn(spawn, window_id, cx)
}

/// The terminal colors for the current theme: the theme's accent colors for
/// the ANSI slots and its text colors for the greys, so the pane looks like
/// the rest of the app in both light and dark themes.
fn palette_from_theme(theme: &Theme) -> TerminalPalette {
    // The panel sits under the editor, so it takes the editor's surface rather
    // than the window background, which themes like Catppuccin make darker.
    let background = theme
        .highlight_theme
        .style
        .editor_background
        .unwrap_or(theme.background);
    let dark = theme.mode.is_dark();
    let (black, white, bright_white) = if dark {
        (theme.muted, theme.secondary_foreground, theme.foreground)
    } else {
        (theme.foreground, theme.muted, background)
    };
    TerminalPalette {
        ansi: [
            black,
            theme.red,
            theme.green,
            theme.yellow,
            theme.blue,
            theme.magenta,
            theme.cyan,
            white,
            theme.muted_foreground,
            theme.red_light,
            theme.green_light,
            theme.yellow_light,
            theme.blue_light,
            theme.magenta_light,
            theme.cyan_light,
            bright_white,
        ],
        foreground: theme.foreground,
        background,
        cursor: theme.caret,
        selection: theme.selection,
    }
}

/// The terminals' style, read every frame so theme and font size changes apply
/// live.
fn style_from_theme(cx: &App) -> TerminalStyle {
    let theme = cx.theme();
    let font_size = AppSettings::global(cx)
        .settings
        .appearance
        .terminal_font_size;
    TerminalStyle {
        font_family: theme.mono_font_family.clone(),
        font_size: px(font_size),
        line_height_scale: 1.4,
        palette: palette_from_theme(theme),
    }
}
