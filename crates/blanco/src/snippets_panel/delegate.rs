use crate::snippets_panel::{DropPlacement, SnippetsPanel};
use gpui::{
    App, Entity, InteractiveElement, ParentElement, Styled, Window, div, prelude::FluentBuilder, px,
};
use gpui::{ClickEvent, StatefulInteractiveElement as _};
use gpui_component::{ActiveTheme, Icon, Sizable as _, h_flex, input::Input};
use gpui_component::{
    label::Label,
    list::ListItem,
    menu::{PopupMenu, PopupMenuItem},
};

use blanco_ui::draggable_tree::{
    DraggableTreeDelegate, DraggedTreeItem, InsertPosition, TreeEntry,
};

/// How far the rename field's text sits inside its box: an extra-small
/// input's padding and its border.
const RENAME_FIELD_INSET: gpui::Pixels = px(5.);

/// Metadata for snippet items in the tree
#[derive(Clone, Debug)]
pub struct SnippetItemMetadata {
    pub id: i64,
    pub name: String,
    pub is_group: bool,
    pub parent_id: Option<i64>,
    pub trigger: Option<String>,
    pub trigger_database_types: Vec<database::DatabaseType>,
}

/// Delegate for handling the snippets tree rendering and drag and drop
pub struct SnippetsTreeDelegate {
    parent: Entity<SnippetsPanel>,
}

impl SnippetsTreeDelegate {
    pub fn new(parent: &Entity<SnippetsPanel>) -> Self {
        Self {
            parent: parent.clone(),
        }
    }

    fn get_snippet_metadata(&self, item_id: &str, cx: &App) -> Option<SnippetItemMetadata> {
        if let Some(id_str) = item_id.strip_prefix("snippet:")
            && let Ok(id) = id_str.parse::<i64>()
        {
            let panel = self.parent.read(cx);
            if let Some(snippet) = panel.snippets.iter().find(|s| s.id == Some(id)) {
                return Some(SnippetItemMetadata {
                    id: snippet.id.unwrap_or(0),
                    name: snippet.name.clone(),
                    is_group: snippet.is_group,
                    parent_id: snippet.parent_id,
                    trigger: snippet.trigger.clone(),
                    trigger_database_types: snippet.trigger_database_types.clone(),
                });
            }
        }
        None
    }

    /// Whether `candidate_id` sits somewhere under `ancestor_id`.
    fn is_descendant_of(&self, candidate_id: i64, ancestor_id: i64, cx: &App) -> bool {
        let snippets = &self.parent.read(cx).snippets;
        let mut current = Some(candidate_id);

        // A malformed parent chain (a cycle already in the data) would other-
        // wise spin here, so bound the walk by the number of snippets.
        for _ in 0..snippets.len() {
            let Some(id) = current else {
                return false;
            };
            if id == ancestor_id {
                return true;
            }
            current = snippets
                .iter()
                .find(|snippet| snippet.id == Some(id))
                .and_then(|snippet| snippet.parent_id);
        }

        false
    }
}

impl DraggableTreeDelegate for SnippetsTreeDelegate {
    fn render_item(
        &self,
        _ix: usize,
        entry: &TreeEntry,
        selected: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> ListItem {
        let item = entry.item();
        let item_id = item.id.as_ref();
        let depth = entry.depth();

        let metadata = self.get_snippet_metadata(item_id, cx);
        let trigger = metadata
            .as_ref()
            .filter(|m| !m.is_group)
            .and_then(|m| Some((m.trigger.clone()?, m.trigger_database_types.clone())));
        let (icon_name, is_group, has_parent) = if let Some(m) = metadata {
            (
                if m.is_group {
                    if entry.is_expanded() {
                        gpui_component::IconName::FolderOpen
                    } else {
                        gpui_component::IconName::Folder
                    }
                } else {
                    gpui_component::IconName::File
                },
                m.is_group,
                m.parent_id.is_some(),
            )
        } else {
            (gpui_component::IconName::File, false, false)
        };

        let item_id_for_click = item.id.to_string();
        let rename_input = snippet_id(item_id).and_then(|id| self.parent.read(cx).rename_input(id));
        let icon_color = if is_group {
            cx.theme().blue
        } else {
            cx.theme().green
        };

        ListItem::new(_ix)
            .selected(selected)
            .w_full()
            .px_3()
            .pl(px(12.) * depth as f32 + px(12.)) // Indent based on depth
            .child(
                h_flex()
                    .id(("snippet-item", _ix))
                    .gap_2()
                    .items_center()
                    .relative()
                    .when(has_parent, |this| {
                        this.child(
                            div()
                                .absolute()
                                .border_l_1()
                                .border_color(cx.theme().border)
                                .w(px(10.))
                                .h(px(28.))
                                .left(px(-6.)) // Half of the indent
                                .top(px(-3.)),
                        )
                    })
                    .child(Icon::new(icon_name).text_color(icon_color))
                    .map(|this| match rename_input {
                        // The field is laid over the hidden label, so the row
                        // keeps its height and nothing in it moves. It is taller
                        // than the label and overflows it evenly, and it starts
                        // its padding and border to the left so the name stays
                        // where it was.
                        Some(input) => this.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .relative()
                                .child(
                                    div()
                                        .invisible()
                                        .child(Label::new(item.label.clone()).text_sm()),
                                )
                                .child(
                                    h_flex()
                                        .absolute()
                                        .top_0()
                                        .bottom_0()
                                        .left(-RENAME_FIELD_INSET)
                                        .right_0()
                                        .items_center()
                                        .child(Input::new(&input).xsmall()),
                                ),
                        ),
                        None => this
                            .child(Label::new(item.label.clone()).text_sm())
                            .child(div().flex_1())
                            .when_some(trigger, |this, (trigger, database_types)| {
                                this.child(trigger_badge(trigger, database_types, _ix, cx))
                            }),
                    }),
            )
            .on_click(window.listener_for(
                &self.parent,
                move |this, event: &ClickEvent, window, cx| {
                    // Clicks in the name field place the caret, and open nothing.
                    let renaming = snippet_id(&item_id_for_click)
                        .is_some_and(|id| this.rename_input(id).is_some());
                    if event.click_count() == 2 && !renaming {
                        this.handle_snippet_double_click(&item_id_for_click, window, cx);
                    }
                },
            ))
    }

    fn context_menu(
        &self,
        _ix: Option<usize>,
        entry: Option<&TreeEntry>,
        menu: PopupMenu,
        window: &mut Window,
        cx: &mut App,
    ) -> PopupMenu {
        let metadata =
            entry.and_then(|entry| self.get_snippet_metadata(entry.item().id.as_ref(), cx));
        // New items go into the group right clicked, or beside the snippet.
        let parent_id = metadata
            .as_ref()
            .and_then(|m| if m.is_group { Some(m.id) } else { m.parent_id });
        let panel = &self.parent;
        let create = |label: std::borrow::Cow<'static, str>, is_group: bool| {
            PopupMenuItem::new(label).on_click(window.listener_for(
                panel,
                move |this, _, window, cx| {
                    this.create_item(is_group, parent_id, window, cx);
                },
            ))
        };
        let context_menu = menu
            .item(create(t!("sidebar.snippets.new_snippet"), false))
            .item(create(t!("sidebar.snippets.new_group"), true));

        let Some(metadata) = metadata else {
            return context_menu;
        };
        let id = metadata.id;
        let rename = PopupMenuItem::new(t!("sidebar.snippets.rename")).on_click(
            window.listener_for(panel, move |this, _, window, cx| {
                this.rename_after_menu(id, window, cx)
            }),
        );
        let context_menu = context_menu.separator().item(rename);
        if metadata.is_group {
            return context_menu.item(
                PopupMenuItem::new(t!("sidebar.snippets.delete_group")).on_click(
                    window.listener_for(panel, move |this, _event, window, cx| {
                        this.delete_snippet(metadata.id, metadata.name.clone(), window, cx);
                    }),
                ),
            );
        }
        context_menu
            .item(
                PopupMenuItem::new(t!("sidebar.snippets.duplicate")).on_click(
                    window.listener_for(panel, move |this, _, window, cx| {
                        this.duplicate_snippet(id, window, cx)
                    }),
                ),
            )
            .item(
                PopupMenuItem::new(t!("sidebar.snippets.copy_snippet")).on_click(
                    window.listener_for(panel, move |this, _event, _window, cx| {
                        this.copy_snippet_to_clipboard(id, cx);
                    }),
                ),
            )
            .separator()
            .item(
                PopupMenuItem::new(t!("sidebar.snippets.delete")).on_click(window.listener_for(
                    panel,
                    move |this, _event, window, cx| {
                        this.delete_snippet(metadata.id, metadata.name.clone(), window, cx);
                    },
                )),
            )
    }

    fn can_drag(&self, _item_id: &str, _entry: &TreeEntry, _cx: &App) -> bool {
        true
    }

    fn create_drag_data(
        &self,
        _item_id: &str,
        entry: &TreeEntry,
        _cx: &App,
    ) -> Option<DraggedTreeItem> {
        Some(DraggedTreeItem {
            item_id: entry.item().id.clone(),
            label: entry.item().label.clone(),
            collection_path: "snippets".into(),
            icon: None,
        })
    }

    fn can_drop_on(
        &self,
        dragged_item: &DraggedTreeItem,
        target_entry: &TreeEntry,
        position: InsertPosition,
        cx: &App,
    ) -> bool {
        let Some(dragged_id) = snippet_id(dragged_item.item_id.as_ref()) else {
            return false;
        };
        let Some(target) = self.get_snippet_metadata(target_entry.item().id.as_ref(), cx) else {
            return false;
        };

        if target.id == dragged_id {
            return false;
        }
        // Moving a group next to or into one of its own descendants would
        // detach that subtree from the root.
        if self.is_descendant_of(target.id, dragged_id, cx) {
            return false;
        }

        match position {
            InsertPosition::Inside => target.is_group,
            InsertPosition::Before | InsertPosition::After => true,
        }
    }

    fn can_drop_on_root(&self, _dragged_item: &DraggedTreeItem) -> bool {
        true
    }

    fn on_drop(
        &mut self,
        dragged_item: &DraggedTreeItem,
        target_entry_id: Option<&str>,
        position: InsertPosition,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(dragged_id) = snippet_id(dragged_item.item_id.as_ref()) else {
            return;
        };

        let placement = match target_entry_id.and_then(snippet_id) {
            None => DropPlacement::Root,
            Some(target_id) => match position {
                InsertPosition::Inside => DropPlacement::IntoGroup(target_id),
                InsertPosition::Before => DropPlacement::Beside {
                    sibling_id: target_id,
                    after: false,
                },
                InsertPosition::After => DropPlacement::Beside {
                    sibling_id: target_id,
                    after: true,
                },
            },
        };

        self.parent.update(cx, |this, cx| {
            this.handle_drop(dragged_id, placement, window, cx);
        });
    }
}

/// Parse the `snippet:<id>` item id used for tree items.
fn snippet_id(item_id: &str) -> Option<i64> {
    item_id.strip_prefix("snippet:")?.parse().ok()
}

/// What marks a snippet that a word inserts: the trigger icon and word, and
/// the icons of the database types it is limited to. Hovering says how to use
/// it.
fn trigger_badge(
    trigger: String,
    database_types: Vec<database::DatabaseType>,
    row: usize,
    cx: &App,
) -> impl gpui::IntoElement {
    let theme = cx.theme();
    let tooltip: gpui::SharedString = if database_types.is_empty() {
        t!("sidebar.snippets.trigger_tooltip", trigger = trigger).into()
    } else {
        let types = database_types
            .iter()
            .map(|database_type| database_type.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        t!(
            "sidebar.snippets.trigger_tooltip_limited",
            trigger = trigger,
            types = types
        )
        .into()
    };
    h_flex()
        .id(("snippet-trigger", row))
        .flex_shrink_0()
        .gap_1()
        .items_center()
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(
            Icon::new(blanco_ui::IconName::Zap)
                .xsmall()
                .text_color(theme.warning),
        )
        .child(
            div()
                .font_family(theme.mono_font_family.clone())
                .child(gpui::SharedString::from(trigger)),
        )
        .children(database_types.into_iter().map(|database_type| {
            Icon::new(crate::connections::connection_type_icon(database_type)).xsmall()
        }))
        .tooltip(move |window, cx| {
            gpui_component::tooltip::Tooltip::new(tooltip.clone()).build(window, cx)
        })
}
