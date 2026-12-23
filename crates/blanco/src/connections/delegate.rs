use blanco_core::ConnectionContext;
use gpui::{
    App, Entity, InteractiveElement, ParentElement, SharedString, StatefulInteractiveElement as _,
    Styled, Window, div, prelude::FluentBuilder, px, rems,
};
use gpui_component::{
    ActiveTheme as _, Icon, h_flex,
    list::ListItem,
    menu::{PopupMenu, PopupMenuItem},
    spinner::Spinner,
    tooltip::Tooltip,
    v_flex,
};

use crate::app::CreateNewQueryTab;
use crate::app::OpenTableStructure;
use crate::app::{BackupDatabase, OpenSqlFile, RestoreDatabase, RunSqlFile};
use crate::app::{NewTable, OpenConnectionTerminal, OpenProcessList, OpenSchemaGraph};
use crate::connections::{
    ChildTables, ConnectionsPanel, CreateNewQueryTabParams, TreeItemIcon, TreeItemKind,
    TreeItemMetadata,
};
use crate::object_index::{IndexTarget, ObjectIndex};

use blanco_ui::{
    IconName, SizeIndicator,
    tree::{TreeDelegate, TreeEntry},
};

/// Delegate for handling the connections tree rendering and data loading
pub struct ConnectionsTreeDelegate {
    parent: Entity<ConnectionsPanel>,
}

impl ConnectionsTreeDelegate {
    /// "New Script" menu entry for a tree node. Available on every backend:
    /// scripts drive the connection through the `db` object, which is
    /// driver-agnostic.
    fn new_script_item(&self, metadata: &TreeItemMetadata, window: &mut Window) -> PopupMenuItem {
        let action = metadata.create_new_script_tab_action();
        PopupMenuItem::new(t!("sidebar.menu.new_script")).on_click(window.listener_for(
            &self.parent,
            move |_this, _event, window, cx| {
                window.dispatch_action(Box::new(action.clone()), cx);
            },
        ))
    }

    /// "New Table…", which designs a table in the node's database and schema.
    /// `None` where the backend has no tables to create.
    fn new_table_item(
        &self,
        metadata: &TreeItemMetadata,
        window: &mut Window,
    ) -> Option<PopupMenuItem> {
        if !metadata.db_type.dialect().supports_column_ddl() {
            return None;
        }
        let context = metadata.create_new_script_tab_action().context;
        Some(
            PopupMenuItem::new(t!("sidebar.menu.new_table")).on_click(window.listener_for(
                &self.parent,
                move |_this, _event, window, cx| {
                    window.dispatch_action(
                        Box::new(NewTable {
                            context: context.clone(),
                        }),
                        cx,
                    );
                },
            )),
        )
    }

    /// "Open SQL File…" and "Run SQL File…" on a database of a SQL backend.
    /// They are offered per database so the file never lands on whichever
    /// connection happens to be active.
    fn sql_file_items(
        &self,
        menu: PopupMenu,
        context: ConnectionContext,
        window: &mut Window,
    ) -> PopupMenu {
        if !context.db_type.supports_sql() {
            return menu;
        }
        let run_context = context.clone();
        menu.item(
            PopupMenuItem::new(t!("sidebar.menu.open_sql_file")).on_click(window.listener_for(
                &self.parent,
                move |_this, _event, window, cx| {
                    window.dispatch_action(
                        Box::new(OpenSqlFile {
                            context: context.clone(),
                        }),
                        cx,
                    );
                },
            )),
        )
        .item(
            PopupMenuItem::new(t!("sidebar.menu.run_sql_file")).on_click(window.listener_for(
                &self.parent,
                move |_this, _event, window, cx| {
                    window.dispatch_action(
                        Box::new(RunSqlFile {
                            context: run_context.clone(),
                        }),
                        cx,
                    );
                },
            )),
        )
    }

    /// "Back Up…" and "Restore…" for a database whose backend has native
    /// client tools.
    fn backup_items(
        &self,
        menu: PopupMenu,
        context: ConnectionContext,
        window: &mut Window,
    ) -> PopupMenu {
        if context.db_type.dialect().client_tools().is_none() || context.database_name.is_empty() {
            return menu;
        }
        let restore_context = context.clone();
        menu.separator()
            .item(
                PopupMenuItem::new(t!("sidebar.menu.back_up")).on_click(window.listener_for(
                    &self.parent,
                    move |_this, _event, window, cx| {
                        window.dispatch_action(
                            Box::new(BackupDatabase {
                                context: context.clone(),
                            }),
                            cx,
                        );
                    },
                )),
            )
            .item(
                PopupMenuItem::new(t!("sidebar.menu.restore")).on_click(window.listener_for(
                    &self.parent,
                    move |_this, _event, window, cx| {
                        window.dispatch_action(
                            Box::new(RestoreDatabase {
                                context: restore_context.clone(),
                            }),
                            cx,
                        );
                    },
                )),
            )
    }

    pub fn new(parent: &Entity<ConnectionsPanel>) -> Self {
        Self {
            parent: parent.clone(),
        }
    }
}

/// Format a byte count as a short human-readable string using IEC base-1024
/// units (KB / MB / GB / TB). Matches the unit naming most DB tools display.
fn format_size_short(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB", "PB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        return format!("{}{}", bytes, UNITS[0]);
    }
    let decimals = if value >= 100.0 {
        0
    } else if value >= 10.0 {
        1
    } else {
        2
    };
    let mut formatted = format!("{:.*}", decimals, value);
    if formatted.contains('.') {
        while formatted.ends_with('0') {
            formatted.pop();
        }
        if formatted.ends_with('.') {
            formatted.pop();
        }
    }
    format!("{}{}", formatted, UNITS[unit])
}

/// Format a byte count with thousands separators for the dot tooltip.
fn format_bytes_exact(bytes: u64) -> String {
    let s = bytes.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

/// Tooltip for the count shown next to a table with nested tables, e.g.
/// "12 partitions" or "1 child table".
fn child_table_description(child_tables: ChildTables) -> String {
    let count = child_tables.count;
    match (child_tables.are_partitions, count) {
        (true, 1) => t!("sidebar.tree.partitions_one", count = count),
        (true, _) => t!("sidebar.tree.partitions_other", count = count),
        (false, 1) => t!("sidebar.tree.child_tables_one", count = count),
        (false, _) => t!("sidebar.tree.child_tables_other", count = count),
    }
    .into_owned()
}

/// Total width of the bordered size indicator rectangle, including border.
const SIZE_BAR_WIDTH_PX: f32 = 48.0;
const SIZE_BAR_HEIGHT_PX: f32 = 16.0;

impl TreeDelegate for ConnectionsTreeDelegate {
    type Metadata = TreeItemMetadata;

    fn render_item(
        &self,
        ix: usize,
        entry: &TreeEntry<TreeItemMetadata>,
        selected: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> ListItem {
        let item = entry.item();
        let depth = entry.depth();

        let metadata = &item.metadata;
        let mut tree_item_icon = metadata.icon.clone();

        // Add environment label for connections
        let environment_label = if metadata.kind == TreeItemKind::Connection {
            // Get panel data for environment labels
            let panel = self.parent.read(cx);
            if let Some(connection) = panel
                .connections
                .iter()
                .find(|c| c.id == Some(metadata.connection_id))
            {
                let env_type = connection.environment_type;
                Some(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .justify_center()
                        .text_size(rems(0.55))
                        .font_family(cx.theme().mono_font_family.clone())
                        .w_9()
                        .py_0p5()
                        .rounded_md()
                        .border_1()
                        .border_color(crate::connections::environment_color(env_type, cx))
                        .text_color(crate::connections::environment_color(env_type, cx))
                        .child(env_type.display_name()),
                )
            } else {
                None
            }
        } else {
            None
        };

        // Update schema icons based on expansion state
        if metadata.kind == TreeItemKind::Schema && entry.is_expanded() {
            tree_item_icon = TreeItemIcon {
                icon: IconName::FolderOpen,
                color: tree_item_icon.color,
            };
        }

        let item_id: gpui::SharedString = item.id.clone();
        let tooltip_label = if matches!(metadata.icon.icon, IconName::TableZap) {
            format!("{} · {}", item.label, t!("sidebar.tree.hypertable")).into()
        } else {
            item.label.clone()
        };
        let tooltip_comment: Option<SharedString> = metadata.comment.clone().map(Into::into);

        let size_indicator = metadata.relative_size.map(|relative| {
            let size_text = metadata
                .size_bytes
                .map(format_size_short)
                .unwrap_or_default();
            let tooltip_text: SharedString = metadata
                .size_bytes
                .map(|b| t!("sidebar.tree.size_bytes", size = format_bytes_exact(b)).into_owned())
                .unwrap_or_else(|| t!("sidebar.tree.unknown_size").into_owned())
                .into();
            let theme = cx.theme();
            let bar = SizeIndicator::new(("tree-item-size", ix), size_text, relative)
                .size(px(SIZE_BAR_WIDTH_PX), px(SIZE_BAR_HEIGHT_PX))
                .fill_color(theme.blue.opacity(0.35))
                .border_color(theme.border)
                .text_color(theme.muted_foreground)
                .fill_text_color(theme.foreground)
                .font(theme.mono_font_family.clone(), px(10.))
                .corner_radius(px(3.));
            h_flex()
                .id(("tree-item-size-wrap", ix))
                .items_center()
                .flex_shrink_0()
                .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
                .child(bar)
        });

        let child_table_count = metadata.child_tables.map(|child_tables| {
            let tooltip_text: SharedString = child_table_description(child_tables).into();
            div()
                .id(("tree-item-child-count", ix))
                .flex_shrink_0()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
                .child(child_tables.count.to_string())
        });

        ListItem::new(ix)
            .selected(selected)
            .w_full()
            .px_3()
            .pl(px(12.) * depth as f32 + px(12.)) // Indent based on depth
            .child(
                h_flex()
                    .id(("tree-item", ix))
                    .gap_2()
                    .items_center()
                    .tooltip(move |window, cx| match tooltip_comment.clone() {
                        Some(comment) => Tooltip::element({
                            let label = tooltip_label.clone();
                            move |_, cx| {
                                v_flex().gap_1().max_w(px(360.)).child(label.clone()).child(
                                    div()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(comment.clone()),
                                )
                            }
                        })
                        .build(window, cx),
                        None => Tooltip::new(tooltip_label.clone()).build(window, cx),
                    })
                    .child(Icon::new(tree_item_icon.icon).text_color(tree_item_icon.color.hsla(cx)))
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            // Never wraps: text less than a pixel too wide is
                            // not truncated, and would wrap its last
                            // character onto a second line instead.
                            .truncate()
                            .child(item.label.clone()),
                    )
                    .when_some(child_table_count, |this, count| this.child(count))
                    .when_some(environment_label, |this, label| this.child(label))
                    .when_some(size_indicator, |this, indicator| this.child(indicator))
                    .when(
                        (entry.is_folder() || metadata.kind == TreeItemKind::Connection)
                            && !metadata.loading,
                        |this| {
                            this.child(if entry.is_expanded() {
                                IconName::ChevronDown.view(cx)
                            } else {
                                IconName::ChevronRight.view(cx)
                            })
                        },
                    )
                    .when(
                        (entry.is_folder()
                            || metadata.kind == TreeItemKind::Connection
                            || metadata.kind == TreeItemKind::Database
                            || metadata.kind == TreeItemKind::Schema)
                            && metadata.loading,
                        |this| {
                            this.child(
                                Spinner::new()
                                    .icon(IconName::LoaderCircle)
                                    .color(cx.theme().muted_foreground),
                            )
                        },
                    ),
            )
            .when(!metadata.loading, |this| {
                // Only allow clicks when not loading
                this.on_click(
                    window.listener_for(&self.parent, move |this, _event, window, cx| {
                        this.handle_tree_item_click(&item_id, window, cx);
                    }),
                )
            })
    }

    fn context_menu(
        &self,
        _ix: usize,
        entry: &TreeEntry<TreeItemMetadata>,
        menu: PopupMenu,
        window: &mut Window,
        cx: &mut App,
    ) -> PopupMenu {
        let metadata = &entry.item().metadata;

        match metadata.kind {
            // A temporary connection has no saved row to edit, copy or
            // remove: it is saved or closed instead.
            TreeItemKind::Connection if metadata.connection_id < 0 => {
                let connection_id = metadata.connection_id;
                menu.item(PopupMenuItem::new(t!("sidebar.menu.refresh")).on_click(
                    window.listener_for(&self.parent, move |this, _event, _window, cx| {
                        this.refresh_connection(connection_id, cx);
                    }),
                ))
                .item(
                    PopupMenuItem::new(t!("sidebar.menu.save_connection")).on_click(
                        window.listener_for(&self.parent, move |this, _event, _window, cx| {
                            this.save_temporary_connection(connection_id, cx);
                        }),
                    ),
                )
                .separator()
                .item(
                    PopupMenuItem::new(t!("sidebar.menu.close")).on_click(window.listener_for(
                        &self.parent,
                        move |this, _event, _window, cx| {
                            this.close_temporary_connection(connection_id, cx);
                        },
                    )),
                )
            }
            TreeItemKind::Connection => {
                let connection_id = metadata.connection_id;
                let connection_name = metadata.connection_name.clone();
                // A connection whose backend lists no databases above the
                // schema level stands for its configured database.
                let configured_database = (!metadata.db_type.dialect().lists_server_databases())
                    .then(|| {
                        self.parent
                            .read(cx)
                            .connections
                            .iter()
                            .find(|connection| connection.id == Some(connection_id))
                            .and_then(|connection| connection.database_name.clone())
                    })
                    .flatten();
                // Key/value stores list a filtered page of keys.
                let key_listing = metadata.db_type.inspects_objects().then(|| {
                    let panel = self.parent.read(cx);
                    (
                        panel.key_filter(connection_id).pattern,
                        panel.keys_truncated(connection_id),
                    )
                });
                let backup_context = configured_database.map(|database_name| ConnectionContext {
                    connection_id,
                    connection_name: connection_name.clone(),
                    db_type: metadata.db_type,
                    database_name,
                    schema_name: None,
                    environment_type: metadata.environment_type,
                });
                let indexable = metadata.db_type.supports_sql() && connection_id >= 0;
                let menu = menu
                    .item(PopupMenuItem::new(t!("sidebar.menu.refresh")).on_click(
                        window.listener_for(&self.parent, move |this, _event, _window, cx| {
                            this.refresh_connection(connection_id, cx);
                        }),
                    ))
                    .when(indexable, |menu| {
                        menu.item(
                            PopupMenuItem::new(t!("sidebar.menu.refresh_search_index"))
                                .disabled(ObjectIndex::is_indexing(connection_id, cx))
                                .on_click(window.listener_for(
                                    &self.parent,
                                    move |this, _event, _window, cx| {
                                        if let Some(target) = this
                                            .connections
                                            .iter()
                                            .find(|connection| connection.id == Some(connection_id))
                                            .and_then(IndexTarget::from_connection)
                                        {
                                            ObjectIndex::index_connection(target, cx);
                                        }
                                    },
                                )),
                        )
                    })
                    .when_some(key_listing, |menu, (pattern, truncated)| {
                        let filter_label = if pattern == "*" {
                            t!("sidebar.menu.filter_keys").into_owned()
                        } else {
                            t!("sidebar.menu.filter_keys_pattern", pattern = pattern).into_owned()
                        };
                        menu.item(
                            PopupMenuItem::new(filter_label).on_click(window.listener_for(
                                &self.parent,
                                move |this, _event, window, cx| {
                                    this.open_key_filter_dialog(connection_id, window, cx);
                                },
                            )),
                        )
                        .when(pattern != "*", |menu| {
                            menu.item(
                                PopupMenuItem::new(t!("sidebar.menu.show_all_keys")).on_click(
                                    window.listener_for(
                                        &self.parent,
                                        move |this, _event, _, cx| {
                                            this.set_key_pattern(connection_id, String::new(), cx);
                                        },
                                    ),
                                ),
                            )
                        })
                        .when(truncated, |menu| {
                            menu.item(
                                PopupMenuItem::new(t!("sidebar.menu.load_more_keys")).on_click(
                                    window.listener_for(
                                        &self.parent,
                                        move |this, _event, _, cx| {
                                            this.load_more_keys(connection_id, cx);
                                        },
                                    ),
                                ),
                            )
                        })
                    })
                    .item(PopupMenuItem::new(t!("sidebar.menu.edit")).on_click(
                        window.listener_for(&self.parent, move |this, _event, _window, cx| {
                            this.edit_connection(connection_id, cx);
                        }),
                    ))
                    .item(PopupMenuItem::new(t!("sidebar.menu.duplicate")).on_click(
                        window.listener_for(&self.parent, move |this, _event, _window, cx| {
                            this.duplicate_connection(connection_id, cx);
                        }),
                    ))
                    .item(PopupMenuItem::new(t!("sidebar.menu.export")).on_click(
                        window.listener_for(&self.parent, move |this, _event, window, cx| {
                            this.export_connections(Some(connection_id), window, cx);
                        }),
                    ))
                    .item(PopupMenuItem::new(t!("sidebar.menu.disconnect")).on_click(
                        window.listener_for(&self.parent, move |this, _event, _window, cx| {
                            this.disconnect_connection(connection_id, cx);
                        }),
                    ))
                    .separator()
                    .item({
                        let action = OpenConnectionTerminal {
                            connection_id,
                            connection_name: connection_name.clone(),
                        };
                        PopupMenuItem::new(t!(
                            "sidebar.menu.open_terminal",
                            connection = connection_name
                        ))
                        .on_click(window.listener_for(
                            &self.parent,
                            move |_this, _event, window, cx| {
                                window.dispatch_action(Box::new(action.clone()), cx);
                            },
                        ))
                    });
                // A connection with no database level holds its tables.
                let menu = match (!metadata.db_type.dialect().lists_server_databases())
                    .then(|| self.new_table_item(metadata, window))
                    .flatten()
                {
                    Some(item) => menu.separator().item(item),
                    None => menu,
                };
                // The server-wide process list runs on the connection's
                // configured database.
                let menu = if metadata.db_type.dialect().supports_process_list() {
                    let context = ConnectionContext {
                        connection_id,
                        connection_name: connection_name.clone(),
                        db_type: metadata.db_type,
                        database_name: self
                            .parent
                            .read(cx)
                            .connections
                            .iter()
                            .find(|connection| connection.id == Some(connection_id))
                            .and_then(|connection| connection.database_name.clone())
                            .unwrap_or_default(),
                        schema_name: None,
                        environment_type: metadata.environment_type,
                    };
                    menu.separator().item(
                        PopupMenuItem::new(t!("sidebar.menu.process_list")).on_click(
                            window.listener_for(&self.parent, move |_this, _event, window, cx| {
                                window.dispatch_action(
                                    Box::new(OpenProcessList {
                                        context: context.clone(),
                                    }),
                                    cx,
                                );
                            }),
                        ),
                    )
                } else {
                    menu
                };
                let menu = match backup_context {
                    Some(context) => {
                        let menu = self.sql_file_items(menu.separator(), context.clone(), window);
                        self.backup_items(menu, context, window)
                    }
                    None => menu,
                };
                menu.separator()
                    .item(PopupMenuItem::new(t!("sidebar.menu.remove")).on_click(
                        window.listener_for(&self.parent, move |this, _event, window, cx| {
                            this.confirm_remove_connection(
                                connection_id,
                                connection_name.clone(),
                                window,
                                cx,
                            );
                        }),
                    ))
            }
            TreeItemKind::Database => {
                let connection_id = metadata.connection_id;
                let database_name = metadata.database_name.clone().unwrap_or_default();
                let connection_name = metadata.connection_name.clone();
                let db_type = metadata.db_type;
                let environment_type = metadata.environment_type;

                let mut menu = if let Some(action) = metadata.create_new_query_tab_action() {
                    menu.item(PopupMenuItem::new(t!("sidebar.menu.new_query")).on_click(
                        window.listener_for(&self.parent, move |_this, _event, window, cx| {
                            window.dispatch_action(Box::new(action.clone()), cx);
                        }),
                    ))
                } else {
                    menu
                };

                menu = menu.item(self.new_script_item(metadata, window));
                menu = self.sql_file_items(
                    menu,
                    ConnectionContext {
                        connection_id,
                        connection_name: connection_name.clone(),
                        db_type,
                        database_name: database_name.clone(),
                        schema_name: None,
                        environment_type,
                    },
                    window,
                );

                let connection_name_for_graph = connection_name.clone();
                let database_name_for_graph = database_name.clone();
                if let Some(item) = self.new_table_item(metadata, window) {
                    menu = menu.item(item);
                }
                menu = menu.item(
                    PopupMenuItem::new(t!("sidebar.menu.view_schema_graph")).on_click(
                        window.listener_for(&self.parent, move |_this, _event, window, cx| {
                            window.dispatch_action(
                                Box::new(OpenSchemaGraph {
                                    context: ConnectionContext {
                                        connection_id,
                                        connection_name: connection_name_for_graph.clone(),
                                        db_type,
                                        database_name: database_name_for_graph.clone(),
                                        schema_name: None,
                                        environment_type,
                                    },
                                }),
                                cx,
                            );
                        }),
                    ),
                );
                menu = self.backup_items(
                    menu,
                    ConnectionContext {
                        connection_id,
                        connection_name,
                        db_type,
                        database_name: database_name.clone(),
                        schema_name: None,
                        environment_type,
                    },
                    window,
                );
                menu.separator()
                    .item(PopupMenuItem::new(t!("sidebar.menu.disconnect")).on_click(
                        window.listener_for(&self.parent, move |this, _event, _window, cx| {
                            this.disconnect_database(connection_id, database_name.clone(), cx);
                        }),
                    ))
            }
            TreeItemKind::Procedure
            | TreeItemKind::Function
            | TreeItemKind::Trigger
            | TreeItemKind::Enum
            | TreeItemKind::CompositeType
            | TreeItemKind::Domain
            | TreeItemKind::Sequence => {
                // Routines, triggers, types and sequences have no contextual
                // operations yet; double-click handling (DDL tab) is wired
                // separately in the panel.
                menu
            }
            TreeItemKind::Category => {
                // Grouping folders have no object operations, but on key/value
                // backends a key namespace folder is a natural place to start a
                // new connection-scoped command tab.
                if metadata.db_type.inspects_objects() {
                    let action = CreateNewQueryTab {
                        table_name: None,

                        inspect_key: false,

                        context: ConnectionContext {
                            connection_id: metadata.connection_id,
                            connection_name: metadata.connection_name.clone(),
                            db_type: metadata.db_type,
                            database_name: metadata.database_name.clone().unwrap_or_default(),
                            schema_name: metadata.schema_name.clone(),
                            environment_type: metadata.environment_type,
                        },
                    };
                    menu.item(PopupMenuItem::new(t!("sidebar.menu.new_query")).on_click(
                        window.listener_for(&self.parent, move |_this, _event, window, cx| {
                            window.dispatch_action(Box::new(action.clone()), cx);
                        }),
                    ))
                    .item(self.new_script_item(metadata, window))
                } else if metadata.category == Some(super::data_loading::DatabaseItemType::Table) {
                    match self.new_table_item(metadata, window) {
                        Some(item) => menu.item(item),
                        None => menu,
                    }
                } else {
                    menu
                }
            }
            TreeItemKind::Schema
            | TreeItemKind::Table
            | TreeItemKind::View
            | TreeItemKind::MaterializedView => {
                if let Some(action) = metadata.create_new_query_tab_action() {
                    let context = action.context.clone();
                    let table_name = metadata.table_name.clone();
                    let db_type = context.db_type;

                    let context_for_export = context.clone();
                    let context_for_structure = context.clone();
                    let table_name_for_structure = table_name.clone().unwrap_or_default();
                    let context_for_import = context.clone();
                    let table_name_for_import = table_name.clone();

                    // Export/Import/Structure are relational-table operations
                    // (they read or write rows and assume a column layout). Key/
                    // value stores like Redis surface keys as `Table` items but
                    // can't be exported or have a column structure; gate on the
                    // backend capability rather than the concrete driver so
                    // future drivers slot in automatically.
                    let supports_table_ops = db_type.supports_table_operations();

                    // Key/value backends inspect a key directly. They keep the
                    // plain "New Query" item (opens an empty command tab) and
                    // gain a separate "Inspect Key" that drills into the key.
                    let inspect_action = db_type.inspects_objects().then(|| CreateNewQueryTab {
                        inspect_key: true,
                        ..action.clone()
                    });

                    // On key/value backends "New Query" is connection/db-scoped,
                    // not tied to the clicked key, so it drops the key name; the
                    // key lives on "Inspect Key" instead. SQL keeps the table so
                    // it can scaffold a SELECT.
                    let new_query_action = if db_type.inspects_objects() {
                        CreateNewQueryTab {
                            table_name: None,
                            ..action
                        }
                    } else {
                        action
                    };

                    let mut menu = menu
                        .item(PopupMenuItem::new(t!("sidebar.menu.new_query")).on_click(
                            window.listener_for(&self.parent, move |_this, _event, window, cx| {
                                window.dispatch_action(Box::new(new_query_action.clone()), cx);
                            }),
                        ))
                        .item(self.new_script_item(metadata, window));

                    if let Some(inspect_action) = inspect_action {
                        menu =
                            menu.item(PopupMenuItem::new(t!("sidebar.menu.inspect_key")).on_click(
                                window.listener_for(
                                    &self.parent,
                                    move |_this, _event, window, cx| {
                                        window
                                            .dispatch_action(Box::new(inspect_action.clone()), cx);
                                    },
                                ),
                            ));
                    }

                    if supports_table_ops {
                        menu =
                            menu.item(PopupMenuItem::new(t!("sidebar.menu.export_data")).on_click(
                                window.listener_for(
                                    &self.parent,
                                    move |this, _event, window, cx| {
                                        this.export_table_data(
                                            context_for_export.clone(),
                                            table_name.clone(),
                                            window,
                                            cx,
                                        );
                                    },
                                ),
                            ));
                    }

                    if supports_table_ops && matches!(metadata.kind, TreeItemKind::Table) {
                        menu =
                            menu.item(PopupMenuItem::new(t!("sidebar.menu.import_data")).on_click(
                                window.listener_for(
                                    &self.parent,
                                    move |this, _event, window, cx| {
                                        this.import_table_data(
                                            context_for_import.clone(),
                                            table_name_for_import.clone(),
                                            window,
                                            cx,
                                        );
                                    },
                                ),
                            ));
                    }

                    if supports_table_ops
                        && matches!(
                            metadata.kind,
                            TreeItemKind::Table
                                | TreeItemKind::View
                                | TreeItemKind::MaterializedView
                        )
                    {
                        menu = menu.separator().item(
                            PopupMenuItem::new(t!("sidebar.menu.open_structure")).on_click(
                                window.listener_for(
                                    &self.parent,
                                    move |_this, _event, window, cx| {
                                        window.dispatch_action(
                                            Box::new(OpenTableStructure {
                                                table_name: table_name_for_structure.clone(),
                                                context: context_for_structure.clone(),
                                            }),
                                            cx,
                                        );
                                    },
                                ),
                            ),
                        );
                    }

                    if supports_table_ops
                        && matches!(
                            metadata.kind,
                            TreeItemKind::Table
                                | TreeItemKind::View
                                | TreeItemKind::MaterializedView
                        )
                    {
                        use blanco_core::ddl::TableOperation;
                        let operations: Vec<(std::borrow::Cow<str>, TableOperation)> =
                            match metadata.kind {
                                TreeItemKind::Table => vec![
                                    (
                                        t!("sidebar.menu.rename"),
                                        TableOperation::Rename {
                                            new_name: String::new(),
                                        },
                                    ),
                                    (t!("sidebar.menu.truncate"), TableOperation::Truncate),
                                    (t!("sidebar.menu.drop"), TableOperation::Drop),
                                ],
                                _ => vec![(t!("sidebar.menu.drop"), TableOperation::Drop)],
                            };
                        menu = menu.separator();
                        for (label, operation) in operations {
                            let metadata = metadata.clone();
                            menu =
                                menu.item(PopupMenuItem::new(label).on_click(window.listener_for(
                                    &self.parent,
                                    move |this, _event, window, cx| {
                                        this.confirm_table_operation(
                                            metadata.clone(),
                                            operation.clone(),
                                            window,
                                            cx,
                                        );
                                    },
                                )));
                        }
                    }

                    if matches!(metadata.kind, TreeItemKind::Schema) {
                        let context_for_graph = context;
                        menu = menu.separator();
                        if let Some(item) = self.new_table_item(metadata, window) {
                            menu = menu.item(item);
                        }
                        menu = menu.item(
                            PopupMenuItem::new(t!("sidebar.menu.view_schema_graph")).on_click(
                                window.listener_for(
                                    &self.parent,
                                    move |_this, _event, window, cx| {
                                        window.dispatch_action(
                                            Box::new(OpenSchemaGraph {
                                                context: context_for_graph.clone(),
                                            }),
                                            cx,
                                        );
                                    },
                                ),
                            ),
                        );
                    }

                    menu
                } else {
                    menu
                }
            }
        }
    }
}
