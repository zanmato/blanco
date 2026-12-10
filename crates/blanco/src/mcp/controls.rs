//! The MCP server's controls: the status bar button with its popover, the
//! access keys and sessions on the settings page, and the dialogs that edit a
//! key and show a new one.

use app_database::{
    AccessKeyTabs, AccessKeyWrites, AppDatabase, ConnectionData, EnvironmentType, McpAccessKey,
};
use blanco_ui::IconName;
use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, InteractiveElement as _,
    IntoElement, ParentElement, Render, SharedString, StatefulInteractiveElement as _, Styled,
    Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme, Sizable, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputState},
    popover::{Popover, PopoverState},
    radio::{Radio, RadioGroup},
    switch::Switch,
    v_flex,
};

use super::access::AgentSession;
use super::{McpService, McpStatus, discovery};
use crate::app_settings::AppSettings;

/// The status bar button. A dot on the icon tells a running server (green)
/// from a failed one (red), and a server that is off shows none.
pub(crate) fn footer_button(
    open_settings: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let (dot_color, tooltip) = match McpService::global(cx).status() {
        McpStatus::Running { port } => (
            Some(theme.green),
            t!(
                "settings.mcp.footer_running",
                url = discovery::server_url(*port)
            ),
        ),
        McpStatus::Stopped => (None, t!("settings.mcp.footer_stopped")),
        McpStatus::Error(_) => (Some(theme.red), t!("settings.mcp.footer_error")),
    };

    let trigger = crate::status_bar::status_bar_button("mcp-status", IconName::Mcp)
        .tooltip(tooltip)
        .when(dot_color.is_none(), |button| {
            button.text_color(theme.muted_foreground)
        })
        .when_some(dot_color, |button, color| {
            button.relative().child(
                div()
                    .absolute()
                    .top(px(2.))
                    .right(px(2.))
                    .size(px(6.))
                    .rounded_full()
                    .bg(color),
            )
        });

    let open_settings = std::rc::Rc::new(open_settings);
    Popover::new("mcp-status-popover")
        .anchor(gpui::Anchor::BottomRight)
        .trigger(trigger)
        .content(move |_state, _window, cx| {
            let open_settings = open_settings.clone();
            let manage = open_settings.clone();
            let enabled = AppSettings::global(cx).settings.mcp.enabled;
            let access = McpService::global(cx).access().clone();
            let sessions = access.sessions();
            let keys = access.keys();
            let other_keys = keys
                .iter()
                .filter(|key| !key.built_in && !key.is_revoked())
                .count();
            v_flex()
                .p_1()
                .gap_3()
                .w(px(360.))
                .child(
                    h_flex()
                        .justify_between()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(t!("settings.mcp.page")),
                        )
                        .child(
                            Button::new("mcp-more-settings")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Settings)
                                .tooltip(t!("settings.mcp.more_settings"))
                                .on_click(cx.listener(
                                    move |state: &mut PopoverState, _, window, cx| {
                                        state.dismiss(window, cx);
                                        open_settings(window, cx);
                                    },
                                )),
                        ),
                )
                .child(
                    Switch::new("mcp-enabled-switch")
                        .checked(enabled)
                        .label(t!("settings.mcp.enable").into_owned())
                        .on_click(|checked, _window, cx| {
                            McpService::set_enabled(cx, *checked);
                        }),
                )
                .child(status_line(cx))
                .child(section_title(t!("settings.mcp.connected_now").into_owned()))
                .child(if sessions.is_empty() {
                    muted(t!("settings.mcp.no_sessions").into_owned(), cx).into_any_element()
                } else {
                    v_flex()
                        .gap_1()
                        .children(
                            sessions
                                .iter()
                                .map(|session| session_summary(session, &keys, cx)),
                        )
                        .into_any_element()
                })
                .child(section_title(t!("settings.mcp.access_keys").into_owned()))
                .child(div().text_sm().child(if other_keys == 1 {
                    t!("settings.mcp.keys_summary_one")
                } else {
                    t!("settings.mcp.keys_summary_other", count = other_keys)
                }))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("mcp-popover-new-key")
                                .small()
                                .primary()
                                .label(t!("settings.mcp.new_key"))
                                .on_click(cx.listener(
                                    |state: &mut PopoverState, _, window, cx| {
                                        state.dismiss(window, cx);
                                        open_key_editor(None, window, cx);
                                    },
                                )),
                        )
                        .child(
                            Button::new("mcp-popover-manage-keys")
                                .small()
                                .outline()
                                .label(t!("settings.mcp.manage_keys"))
                                .on_click(cx.listener(
                                    move |state: &mut PopoverState, _, window, cx| {
                                        state.dismiss(window, cx);
                                        manage(window, cx);
                                    },
                                )),
                        ),
                )
        })
}

/// The settings page's part: status, access keys and sessions.
pub(crate) fn status_element(cx: &mut App) -> AnyElement {
    let theme = cx.theme().clone();
    let workspace = discovery::workspace_dir();
    let access = McpService::global(cx).access().clone();
    let keys = access.keys();
    let sessions = access.sessions();
    let url = match McpService::global(cx).status() {
        McpStatus::Running { port } => Some(discovery::server_url(*port)),
        _ => None,
    };

    v_flex()
        .gap_4()
        .w_full()
        .child(
            v_flex()
                .gap_1()
                .child(section_title(t!("settings.mcp.status").into_owned()))
                .child(status_line(cx))
                .child(muted(
                    t!("settings.mcp.workspace", path = workspace.display()).into_owned(),
                    cx,
                ))
                .child(
                    h_flex()
                        .gap_2()
                        .pt_1()
                        .when_some(url, |this, url| {
                            this.child(
                                Button::new("mcp-copy-url")
                                    .small()
                                    .outline()
                                    .label(t!("settings.mcp.copy_url"))
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            url.clone(),
                                        ));
                                    }),
                            )
                        })
                        .child(
                            Button::new("mcp-open-workspace")
                                .small()
                                .outline()
                                .label(t!("settings.mcp.open_workspace"))
                                .on_click(move |_, _, cx| {
                                    if let Err(error) = std::fs::create_dir_all(&workspace) {
                                        tracing::warn!(
                                            "Failed to create the agent workspace: {error}"
                                        );
                                    }
                                    cx.reveal_path(&workspace);
                                }),
                        ),
                ),
        )
        .child(
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .justify_between()
                        .items_end()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(section_title(t!("settings.mcp.access_keys").into_owned()))
                                .child(muted(
                                    t!("settings.mcp.access_keys_description").into_owned(),
                                    cx,
                                )),
                        )
                        .child(
                            Button::new("mcp-new-key")
                                .small()
                                .primary()
                                .label(t!("settings.mcp.new_key"))
                                .on_click(|_, window, cx| open_key_editor(None, window, cx)),
                        ),
                )
                .child(
                    v_flex()
                        .border_1()
                        .border_color(theme.border)
                        .rounded(theme.radius)
                        .children(
                            keys.iter()
                                .enumerate()
                                .map(|(index, key)| key_row(index, key, cx)),
                        ),
                ),
        )
        .child(
            v_flex()
                .gap_2()
                .child(section_title(t!("settings.mcp.sessions").into_owned()))
                .child(muted(
                    t!("settings.mcp.sessions_description").into_owned(),
                    cx,
                ))
                .child(if sessions.is_empty() {
                    muted(t!("settings.mcp.no_sessions").into_owned(), cx).into_any_element()
                } else {
                    v_flex()
                        .border_1()
                        .border_color(theme.border)
                        .rounded(theme.radius)
                        .children(
                            sessions
                                .iter()
                                .enumerate()
                                .map(|(index, session)| session_row(index, session, &keys, cx)),
                        )
                        .into_any_element()
                }),
        )
        .into_any_element()
}

fn section_title(text: String) -> impl IntoElement {
    div()
        .text_sm()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(text)
}

fn muted(text: String, cx: &App) -> gpui::Div {
    div()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(text)
}

fn status_line(cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (text, color) = match McpService::global(cx).status() {
        McpStatus::Running { port } => (
            t!(
                "settings.mcp.running_at",
                url = discovery::server_url(*port)
            )
            .into_owned(),
            theme.green,
        ),
        McpStatus::Stopped => (
            t!("settings.mcp.stopped").into_owned(),
            theme.muted_foreground,
        ),
        McpStatus::Error(message) => (
            t!("settings.mcp.error", message = message).into_owned(),
            theme.red,
        ),
    };
    div().text_sm().text_color(color).child(text)
}

/// The name a key is shown by: the terminal key's own, translated.
fn key_name(key: &McpAccessKey) -> String {
    if key.built_in {
        t!("settings.mcp.terminal_key").into_owned()
    } else {
        key.name.clone()
    }
}

fn writes_label(writes: AccessKeyWrites) -> String {
    match writes {
        AccessKeyWrites::ReadOnly => t!("settings.mcp.writes_read_only"),
        AccessKeyWrites::Ask => t!("settings.mcp.writes_ask"),
        AccessKeyWrites::Allowed => t!("settings.mcp.writes_allowed"),
    }
    .into_owned()
}

fn tabs_label(tabs: AccessKeyTabs) -> String {
    match tabs {
        AccessKeyTabs::All => t!("settings.mcp.tabs_all"),
        AccessKeyTabs::OwnConnections => t!("settings.mcp.tabs_own"),
        AccessKeyTabs::None => t!("settings.mcp.tabs_none"),
    }
    .into_owned()
}

fn connections_label(key: &McpAccessKey) -> String {
    if key.all_connections {
        t!("settings.mcp.all_connections").into_owned()
    } else if key.connection_ids.len() == 1 {
        t!("settings.mcp.connections_one").into_owned()
    } else {
        t!(
            "settings.mcp.connections_other",
            count = key.connection_ids.len()
        )
        .into_owned()
    }
}

fn format_time(timestamp: i64) -> String {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|time| {
            time.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

fn key_row(index: usize, key: &McpAccessKey, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let revoked = key.is_revoked();
    let subtitle = if key.built_in {
        t!("settings.mcp.terminal_key_description").into_owned()
    } else {
        format!("blk_…{}", key.token_hint.clone().unwrap_or_default())
    };
    let last_used = key
        .last_used_at
        .map(format_time)
        .unwrap_or_else(|| t!("settings.mcp.never_used").into_owned());
    let id = key.id;
    let edited = key.clone();
    h_flex()
        .gap_3()
        .px_3()
        .py_2()
        .when(index > 0, |row| row.border_t_1().border_color(theme.border))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .when(revoked, |name| name.text_color(theme.muted_foreground))
                                .child(key_name(key)),
                        )
                        .when(key.built_in, |this| {
                            this.child(badge(
                                t!("settings.mcp.built_in").into_owned(),
                                theme.primary,
                                cx,
                            ))
                        })
                        .when(revoked, |this| {
                            this.child(badge(
                                t!("settings.mcp.revoked").into_owned(),
                                theme.red,
                                cx,
                            ))
                        }),
                )
                .child(muted(subtitle, cx)),
        )
        .child(
            v_flex()
                .w(px(220.))
                .text_xs()
                .child(connections_label(key))
                .child(div().text_color(theme.muted_foreground).child(format!(
                    "{} · {}",
                    writes_label(key.writes),
                    tabs_label(key.tabs)
                )))
                .child(
                    div()
                        .text_color(theme.muted_foreground)
                        .child(t!("settings.mcp.last_used", time = last_used)),
                ),
        )
        .child(
            h_flex()
                .w(px(150.))
                .justify_end()
                .gap_1()
                .when(!revoked, |this| {
                    this.child(
                        Button::new(("mcp-edit-key", index))
                            .small()
                            .outline()
                            .label(t!("settings.mcp.edit"))
                            .on_click(move |_, window, cx| {
                                open_key_editor(Some(edited.clone()), window, cx)
                            }),
                    )
                })
                .when(!revoked && !key.built_in, |this| {
                    this.child(
                        Button::new(("mcp-revoke-key", index))
                            .small()
                            .ghost()
                            .label(t!("settings.mcp.revoke"))
                            .on_click(move |_, window, cx| confirm_revoke(id, window, cx)),
                    )
                })
                .when(revoked, |this| {
                    this.child(
                        Button::new(("mcp-delete-key", index))
                            .small()
                            .ghost()
                            .label(t!("settings.mcp.delete"))
                            .on_click(move |_, window, cx| {
                                report_failure(McpService::delete_key(id, cx), window, cx)
                            }),
                    )
                }),
        )
        .into_any_element()
}

fn badge(text: String, color: gpui::Hsla, cx: &App) -> impl IntoElement {
    div()
        .px_2()
        .rounded_full()
        .text_xs()
        .bg(cx.theme().secondary)
        .text_color(color)
        .child(text)
}

/// Who a session is: the terminal or the key, and the agent.
fn session_label(session: &AgentSession, keys: &[McpAccessKey]) -> String {
    let key = keys
        .iter()
        .find(|key| key.id == session.key_id)
        .map(key_name)
        .unwrap_or_default();
    if session.client.is_empty() {
        key
    } else {
        t!(
            "settings.mcp.session_label",
            client = session.client,
            key = key
        )
        .into_owned()
    }
}

fn session_summary(session: &AgentSession, keys: &[McpAccessKey], cx: &App) -> impl IntoElement {
    let extra = session.connections.len();
    h_flex()
        .gap_2()
        .child(div().size(px(8.)).rounded_full().bg(cx.theme().green))
        .child(
            v_flex()
                .child(div().text_sm().child(session_label(session, keys)))
                .when(extra > 0, |this| {
                    this.child(muted(
                        t!("settings.mcp.session_extra", count = extra).into_owned(),
                        cx,
                    ))
                }),
        )
}

fn session_row(
    index: usize,
    session: &AgentSession,
    keys: &[McpAccessKey],
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let id = session.id.clone();
    h_flex()
        .gap_3()
        .px_3()
        .py_2()
        .when(index > 0, |row| row.border_t_1().border_color(theme.border))
        .child(
            v_flex()
                .flex_1()
                .child(div().text_sm().child(session_label(session, keys)))
                .child(muted(
                    t!(
                        "settings.mcp.session_started",
                        time = format_time(session.started_at)
                    )
                    .into_owned(),
                    cx,
                ))
                .when(!session.connections.is_empty(), |this| {
                    this.child(muted(
                        t!(
                            "settings.mcp.session_extra",
                            count = session.connections.len()
                        )
                        .into_owned(),
                        cx,
                    ))
                }),
        )
        .child(
            Button::new(("mcp-end-session", index))
                .small()
                .outline()
                .label(t!("settings.mcp.end_session"))
                .on_click(move |_, _, cx| McpService::end_session(&id, cx)),
        )
        .into_any_element()
}

fn report_failure(task: gpui::Task<anyhow::Result<()>>, window: &mut Window, cx: &mut App) {
    window
        .spawn(cx, async move |cx| {
            if let Err(error) = task.await {
                tracing::error!("Failed to change an MCP access key: {error:#}");
                cx.update(|window, cx| {
                    window.push_notification(
                        t!(
                            "settings.mcp.key_change_failed",
                            error = format!("{error:#}")
                        )
                        .into_owned(),
                        cx,
                    );
                })
                .ok();
            }
        })
        .detach();
}

/// Agents using the key stop working at once, so ask first.
fn confirm_revoke(id: i64, window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title(t!("settings.mcp.revoke_title"))
            .child(SharedString::from(t!("settings.mcp.revoke_body")))
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new().child(
                            Button::new("mcp-revoke-cancel")
                                .label(t!("shell.common.cancel"))
                                .outline(),
                        ),
                    )
                    .child(
                        DialogAction::new().child(
                            Button::new("mcp-revoke-confirm")
                                .danger()
                                .label(t!("settings.mcp.revoke"))
                                .on_click(move |_, window, cx| {
                                    report_failure(McpService::revoke_key(id, cx), window, cx)
                                }),
                        ),
                    ),
            )
    });
}

/// Edit a key, or make a new one when `key` is `None`. The connections are
/// read first, so the dialog opens complete.
pub(crate) fn open_key_editor(key: Option<McpAccessKey>, window: &mut Window, cx: &mut App) {
    let Some(app_database) = cx.try_global::<AppDatabase>().cloned() else {
        return;
    };
    let load =
        gpui_tokio::Tokio::spawn_result(
            cx,
            async move { Ok(app_database.load_connections().await?) },
        );
    window
        .spawn(cx, async move |cx| {
            let connections = match load.await {
                Ok(connections) => connections,
                Err(error) => {
                    tracing::error!("Failed to read the connections: {error:#}");
                    Vec::new()
                }
            };
            cx.update(|window, cx| show_key_editor(key, connections, window, cx))
                .ok();
        })
        .detach();
}

fn show_key_editor(
    key: Option<McpAccessKey>,
    connections: Vec<ConnectionData>,
    window: &mut Window,
    cx: &mut App,
) {
    let is_new = key.is_none();
    let key = key.unwrap_or_else(new_key_draft);
    let title = if is_new {
        t!("settings.mcp.new_key_title").into_owned()
    } else {
        t!("settings.mcp.edit_key_title", name = key_name(&key)).into_owned()
    };
    let editor = cx.new(|cx| KeyEditor::new(key, connections, window, cx));
    window.open_dialog(cx, move |dialog, window, _| {
        let width = px(620.).min(window.viewport_size().width - px(48.));
        let save = editor.clone();
        dialog
            .title(title.clone())
            .w(width)
            .child(editor.clone())
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new().child(
                            Button::new("mcp-key-cancel")
                                .label(t!("shell.common.cancel"))
                                .outline(),
                        ),
                    )
                    .child(
                        DialogAction::new().child(
                            Button::new("mcp-key-save")
                                .primary()
                                .label(if is_new {
                                    t!("settings.mcp.create_key")
                                } else {
                                    t!("settings.mcp.save_key")
                                })
                                .on_click(move |_, window: &mut Window, cx: &mut App| {
                                    let key = save.read(cx).edited(cx);
                                    save_key(key, window, cx);
                                }),
                        ),
                    ),
            )
    });
}

fn new_key_draft() -> McpAccessKey {
    McpAccessKey {
        id: 0,
        name: String::new(),
        built_in: false,
        token_hash: None,
        token_hint: None,
        all_connections: false,
        connection_ids: Vec::new(),
        ask_for_more: true,
        writes: AccessKeyWrites::ReadOnly,
        tabs: AccessKeyTabs::OwnConnections,
        created_at: 0,
        last_used_at: None,
        revoked_at: None,
    }
}

fn save_key(key: McpAccessKey, window: &mut Window, cx: &mut App) {
    let name = key_name(&key);
    let save = McpService::save_key(key, cx);
    window
        .spawn(cx, async move |cx| match save.await {
            Ok(Some(secret)) => {
                cx.update(|window, cx| show_new_key(name, secret, window, cx))
                    .ok();
            }
            Ok(None) => {}
            Err(error) => {
                tracing::error!("Failed to save an MCP access key: {error:#}");
                cx.update(|window, cx| {
                    window.push_notification(
                        t!(
                            "settings.mcp.key_change_failed",
                            error = format!("{error:#}")
                        )
                        .into_owned(),
                        cx,
                    );
                })
                .ok();
            }
        })
        .detach();
}

/// The form of the key dialog.
pub(crate) struct KeyEditor {
    key: McpAccessKey,
    name: Entity<InputState>,
    connections: Vec<ConnectionData>,
}

impl KeyEditor {
    fn new(
        key: McpAccessKey,
        connections: Vec<ConnectionData>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("settings.mcp.key_name_placeholder"))
                .default_value(key.name.clone())
        });
        let connections = connections
            .into_iter()
            .filter(|connection| connection.id.is_some() && !connection.is_temporary())
            .collect();
        Self {
            key,
            name,
            connections,
        }
    }

    /// The key as the form has it now.
    fn edited(&self, cx: &App) -> McpAccessKey {
        let mut key = self.key.clone();
        if !key.built_in {
            let name = self.name.read(cx).value().trim().to_string();
            key.name = if name.is_empty() {
                t!("settings.mcp.unnamed_key").into_owned()
            } else {
                name
            };
        }
        key
    }
}

impl Render for KeyEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let key = &self.key;
        let writes_index = match key.writes {
            AccessKeyWrites::ReadOnly => 0,
            AccessKeyWrites::Ask => 1,
            AccessKeyWrites::Allowed => 2,
        };
        let tabs_index = match key.tabs {
            AccessKeyTabs::All => 0,
            AccessKeyTabs::OwnConnections => 1,
            AccessKeyTabs::None => 2,
        };
        v_flex()
            .gap_4()
            .when(key.built_in, |this| {
                this.child(muted(
                    t!("settings.mcp.terminal_key_explanation").into_owned(),
                    cx,
                ))
            })
            .when(!key.built_in, |this| {
                this.child(
                    v_flex()
                        .gap_1()
                        .child(section_title(t!("settings.mcp.key_name").into_owned()))
                        .child(Input::new(&self.name)),
                )
            })
            .child(
                v_flex()
                    .gap_2()
                    .child(section_title(t!("settings.mcp.connections").into_owned()))
                    .child(
                        RadioGroup::vertical("mcp-key-reach")
                            .selected_index(Some(if key.all_connections { 0 } else { 1 }))
                            .child(Radio::new("mcp-key-all").label(
                                t!("settings.mcp.all_connections_including_new").into_owned(),
                            ))
                            .child(
                                Radio::new("mcp-key-selected")
                                    .label(t!("settings.mcp.selected_connections").into_owned()),
                            )
                            .on_click(cx.listener(|editor, index: &usize, _, cx| {
                                editor.key.all_connections = *index == 0;
                                cx.notify();
                            })),
                    )
                    .when(!key.all_connections, |this| {
                        this.child(
                            v_flex()
                                .id("mcp-key-connections")
                                .ml_6()
                                .max_h(px(220.))
                                .overflow_y_scroll()
                                .border_1()
                                .border_color(theme.border)
                                .rounded(theme.radius)
                                .when(self.connections.is_empty(), |list| {
                                    list.child(div().p_2().child(muted(
                                        t!("settings.mcp.no_connections").into_owned(),
                                        cx,
                                    )))
                                })
                                .children(self.connections.iter().enumerate().filter_map(
                                    |(index, connection)| {
                                        let id = connection.id?;
                                        Some(connection_row(
                                            index,
                                            id,
                                            connection,
                                            key.connection_ids.contains(&id),
                                            cx,
                                        ))
                                    },
                                )),
                        )
                    })
                    .when(!key.all_connections, |this| {
                        this.child(
                            Checkbox::new("mcp-key-ask-for-more")
                                .checked(key.ask_for_more)
                                .label(t!("settings.mcp.ask_for_more").into_owned())
                                .on_click(cx.listener(|editor, checked: &bool, _, cx| {
                                    editor.key.ask_for_more = *checked;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(section_title(t!("settings.mcp.writes").into_owned()))
                    .child(
                        RadioGroup::horizontal("mcp-key-writes")
                            .selected_index(Some(writes_index))
                            .child(
                                Radio::new("mcp-writes-read-only")
                                    .label(writes_label(AccessKeyWrites::ReadOnly)),
                            )
                            .child(
                                Radio::new("mcp-writes-ask")
                                    .label(writes_label(AccessKeyWrites::Ask)),
                            )
                            .child(
                                Radio::new("mcp-writes-allowed")
                                    .label(writes_label(AccessKeyWrites::Allowed)),
                            )
                            .on_click(cx.listener(|editor, index: &usize, _, cx| {
                                editor.key.writes = match index {
                                    0 => AccessKeyWrites::ReadOnly,
                                    2 => AccessKeyWrites::Allowed,
                                    _ => AccessKeyWrites::Ask,
                                };
                                cx.notify();
                            })),
                    )
                    .child(muted(
                        t!("settings.mcp.writes_description").into_owned(),
                        cx,
                    )),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(section_title(t!("settings.mcp.tabs").into_owned()))
                    .child(
                        RadioGroup::horizontal("mcp-key-tabs")
                            .selected_index(Some(tabs_index))
                            .child(Radio::new("mcp-tabs-all").label(tabs_label(AccessKeyTabs::All)))
                            .child(
                                Radio::new("mcp-tabs-own")
                                    .label(tabs_label(AccessKeyTabs::OwnConnections)),
                            )
                            .child(
                                Radio::new("mcp-tabs-none").label(tabs_label(AccessKeyTabs::None)),
                            )
                            .on_click(cx.listener(|editor, index: &usize, _, cx| {
                                editor.key.tabs = match index {
                                    0 => AccessKeyTabs::All,
                                    2 => AccessKeyTabs::None,
                                    _ => AccessKeyTabs::OwnConnections,
                                };
                                cx.notify();
                            })),
                    ),
            )
    }
}

fn connection_row(
    index: usize,
    id: i64,
    connection: &ConnectionData,
    checked: bool,
    cx: &mut Context<KeyEditor>,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let environment = environment_badge(connection.environment_type, cx);
    h_flex()
        .gap_2()
        .px_2()
        .py_1()
        .when(index > 0, |row| row.border_t_1().border_color(theme.border))
        .child(
            div().flex_1().child(
                Checkbox::new(("mcp-key-connection", index))
                    .checked(checked)
                    .label(connection.name.clone())
                    .on_click(cx.listener(move |editor, checked: &bool, _, cx| {
                        editor.key.connection_ids.retain(|existing| *existing != id);
                        if *checked {
                            editor.key.connection_ids.push(id);
                        }
                        cx.notify();
                    })),
            ),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(connection.db_type.as_str()),
        )
        .children(environment)
}

fn environment_badge(environment: EnvironmentType, cx: &App) -> Option<AnyElement> {
    let theme = cx.theme();
    let color = if environment.confirms_writes() {
        theme.red
    } else {
        theme.muted_foreground
    };
    Some(badge(environment.display_name(), color, cx).into_any_element())
}

/// The new key, shown this once, with what adds it to an agent.
fn show_new_key(name: String, secret: String, window: &mut Window, cx: &mut App) {
    let port = match McpService::global(cx).status() {
        McpStatus::Running { port } => *port,
        _ => AppSettings::global(cx).settings.mcp.port,
    };
    let url = discovery::server_url(port);
    let snippets: [(&'static str, String, String); 3] = [
        (
            "mcp-copy-claude-command",
            t!("settings.mcp.copy_claude_command").into_owned(),
            discovery::claude_mcp_add_command(port, &secret),
        ),
        (
            "mcp-copy-codex-config",
            t!("settings.mcp.copy_codex_config").into_owned(),
            format!(
                "[mcp_servers.blanco]\nurl = \"{url}\"\nhttp_headers = {{ Authorization = \"Bearer {secret}\" }}\n"
            ),
        ),
        (
            "mcp-copy-opencode-config",
            t!("settings.mcp.copy_opencode_config").into_owned(),
            serde_json::json!({
                "mcp": {
                    "blanco": {
                        "type": "remote",
                        "url": url,
                        "headers": { "Authorization": format!("Bearer {secret}") },
                    }
                }
            })
            .to_string(),
        ),
    ];
    window.open_dialog(cx, move |dialog, window, cx| {
        let width = px(600.).min(window.viewport_size().width - px(48.));
        let copy_key = secret.clone();
        dialog
            .title(t!("settings.mcp.key_created_title", name = name))
            .w(width)
            .overlay_closable(false)
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .child(SharedString::from(t!("settings.mcp.key_created_body"))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .px_2()
                                    .py_1()
                                    .rounded(cx.theme().radius)
                                    .border_1()
                                    .border_color(cx.theme().border)
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_xs()
                                    .overflow_hidden()
                                    .child(secret.clone()),
                            )
                            .child(
                                Button::new("mcp-copy-new-key")
                                    .small()
                                    .primary()
                                    .label(t!("settings.mcp.copy_key"))
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_key.clone(),
                                        ));
                                    }),
                            ),
                    )
                    .child(h_flex().gap_2().flex_wrap().children(snippets.iter().map(
                        |(id, label, text)| {
                            let text = text.clone();
                            Button::new(*id)
                                .small()
                                .outline()
                                .label(label.clone())
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                                })
                        },
                    )))
                    .child(muted(
                        t!("settings.mcp.terminals_need_no_key").into_owned(),
                        cx,
                    )),
            )
            .footer(
                DialogFooter::new().child(
                    DialogClose::new().child(
                        Button::new("mcp-key-created-done")
                            .label(t!("settings.mcp.done"))
                            .primary(),
                    ),
                ),
            )
    });
}
