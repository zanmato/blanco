//! The MCP server's controls: the status bar button with its popover, and
//! the status and copy buttons the popover shares with the settings page.

use blanco_ui::IconName;
use gpui::{
    AnyElement, App, ClipboardItem, IntoElement, ParentElement, SharedString, Styled, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme, Sizable, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    popover::{Popover, PopoverState},
    switch::Switch,
    v_flex,
};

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
        McpStatus::Running { port, .. } => (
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
            let settings = &AppSettings::global(cx).settings.mcp;
            let enabled = settings.enabled;
            let allow_writes = settings.allow_writes;
            v_flex()
                .p_1()
                .gap_3()
                .w(px(380.))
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
                .child(
                    Switch::new("mcp-allow-writes-switch")
                        .checked(allow_writes)
                        .label(t!("settings.mcp.allow_writes").into_owned())
                        .on_click(|checked, _window, cx| {
                            McpService::set_allow_writes_setting(cx, *checked);
                        }),
                )
                .child(status_element(cx))
        })
}

/// Status line plus the copy buttons an agent setup needs: endpoint URL, token,
/// the `claude mcp add` one-liner and the agent workspace folder.
pub(crate) fn status_element(cx: &mut App) -> AnyElement {
    let theme = cx.theme();
    let workspace = discovery::workspace_dir();
    let (status_text, status_color, endpoint) = match McpService::global(cx).status() {
        McpStatus::Running { port, token } => (
            t!(
                "settings.mcp.running_at",
                url = discovery::server_url(*port)
            )
            .into_owned(),
            theme.green,
            Some((*port, token.clone())),
        ),
        McpStatus::Stopped => (
            t!("settings.mcp.stopped").to_string(),
            theme.muted_foreground,
            None,
        ),
        McpStatus::Error(message) => (
            t!("settings.mcp.error", message = message).into_owned(),
            theme.red,
            None,
        ),
    };

    v_flex()
        .gap_2()
        .w_full()
        .child(
            v_flex()
                .gap_1()
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(t!("settings.mcp.status")),
                )
                .child(div().text_sm().text_color(status_color).child(status_text))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(t!("settings.mcp.workspace", path = workspace.display())),
                ),
        )
        .child(
            h_flex()
                .gap_2()
                .flex_wrap()
                .when_some(endpoint, |this, (port, token)| {
                    let url = discovery::server_url(port);
                    let command = discovery::claude_mcp_add_command(port, &token);
                    this.child(
                        Button::new("mcp-copy-url")
                            .small()
                            .outline()
                            .label(t!("settings.mcp.copy_url"))
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
                            }),
                    )
                    .child(
                        Button::new("mcp-copy-token")
                            .small()
                            .outline()
                            .label(t!("settings.mcp.copy_token"))
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(token.clone()));
                            }),
                    )
                    .child(
                        Button::new("mcp-copy-claude-command")
                            .small()
                            .outline()
                            .label(t!("settings.mcp.copy_claude_command"))
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(command.clone()));
                            }),
                    )
                })
                .child(
                    Button::new("mcp-regenerate-token")
                        .small()
                        .outline()
                        .label(t!("settings.mcp.regenerate_token"))
                        .on_click(|_, window, cx| confirm_regenerate_token(window, cx)),
                )
                .child(
                    Button::new("mcp-open-workspace")
                        .small()
                        .outline()
                        .label(t!("settings.mcp.open_workspace"))
                        .on_click(move |_, _, cx| {
                            if let Err(error) = std::fs::create_dir_all(&workspace) {
                                tracing::warn!("Failed to create the agent workspace: {error}");
                            }
                            cx.reveal_path(&workspace);
                        }),
                ),
        )
        .into_any_element()
}

/// Agents configured with the old token stop working, so ask first.
fn confirm_regenerate_token(window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, |dialog, _, _| {
        dialog
            .title(t!("settings.mcp.regenerate_token_title"))
            .child(SharedString::from(t!("settings.mcp.regenerate_token_body")))
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new().child(
                            Button::new("mcp-regenerate-token-cancel")
                                .label(t!("settings.mcp.regenerate_token_cancel"))
                                .outline(),
                        ),
                    )
                    .child(
                        DialogAction::new().child(
                            Button::new("mcp-regenerate-token-confirm")
                                .danger()
                                .label(t!("settings.mcp.regenerate_token"))
                                .on_click(|_, _, cx| McpService::regenerate_token(cx)),
                        ),
                    ),
            )
    });
}
