//! Tree construction logic for the connections sidebar.
//!
//! Splits the deeply-nested connection -> database -> schema -> table
//! rendering out of `connections.rs` (which previously held a 250-line method
//! among everything else). All state still lives on `ConnectionsPanel`; this
//! file just hosts an additional inherent impl block.

use std::collections::{HashMap, HashSet};

use blanco_core::{ObjectKind, TableParent};
use blanco_ui::IconName;
use blanco_ui::tree::TreeItem;

use app_database::ConnectionData;

use super::data_loading::{DatabaseItemType, DatabaseTable};
use super::{
    ChildTables, ConnectionsPanel, TreeIconColor, TreeItemIcon, TreeItemKind, TreeItemMetadata,
};

impl ConnectionsPanel {
    /// Build a TreeItem for a connection including its children if loaded.
    pub(super) fn build_connection_tree_item_with_expand(
        &self,
        connection: &ConnectionData,
        should_expand: bool,
    ) -> TreeItem<TreeItemMetadata> {
        let connection_id = connection.id.unwrap_or(0);

        let db_type = connection.db_type;
        let metadata = self.database_metadata.get(&connection_id);
        let size_bytes = metadata.and_then(|metadata| metadata.size_bytes);

        let connection_metadata = TreeItemMetadata {
            connection_id,
            connection_name: connection.display_name(),
            kind: TreeItemKind::Connection,
            db_type,
            database_name: None,
            schema_name: None,
            table_name: None,
            icon: self.get_connection_icon(connection_id, db_type),
            environment_type: Some(connection.environment_type),
            loading: self.shows_item_loading(&format!("connection:{connection_id}")),
            size_bytes,
            relative_size: size_bytes.and_then(|size| self.relative_connection_size(size)),
            comment: None,
            child_tables: None,
            category: None,
        };

        let label = if connection.is_temporary() {
            t!(
                "sidebar.tree.unsaved_connection",
                name = connection.display_name()
            )
            .into_owned()
        } else {
            connection.display_name()
        };
        let base_item = TreeItem::new(
            format!("connection:{}", connection_id),
            label,
            connection_metadata,
        )
        .expanded(should_expand);

        let Some(metadata) = metadata else {
            return base_item;
        };

        if metadata.supports_schemas {
            // PostgreSQL: connection -> databases -> schemas -> tables
            let (templates, regular): (Vec<_>, Vec<_>) = metadata
                .databases
                .iter()
                .map(|database| {
                    let database_key = format!("database:{}:{}", connection_id, database.name);

                    let database_metadata = TreeItemMetadata {
                        connection_id,
                        connection_name: connection.display_name(),
                        kind: TreeItemKind::Database,
                        db_type,
                        database_name: Some(database.name.clone()),
                        schema_name: None,
                        table_name: None,
                        // Each database has its own connection in the pool, so
                        // the color tracks that database specifically. Coloring
                        // by the parent connection's state (as this once did)
                        // lit up every database as soon as any one of them was
                        // opened.
                        icon: TreeItemIcon {
                            icon: IconName::Database,
                            color: if self.is_database_connected(connection_id, &database.name) {
                                TreeIconColor::Primary
                            } else {
                                TreeIconColor::Foreground
                            },
                        },
                        environment_type: Some(connection.environment_type),
                        loading: self.shows_item_loading(&database_key),
                        size_bytes: database.size_bytes,
                        relative_size: database.relative_size,
                        comment: None,
                        child_tables: None,
                        category: None,
                    };

                    let schema_items: Vec<TreeItem<TreeItemMetadata>> = database
                        .schemas
                        .iter()
                        .map(|schema| {
                            let schema_key = format!(
                                "schema:{}:{}:{}",
                                connection_id, database.name, schema.name
                            );

                            let schema_metadata = TreeItemMetadata {
                                connection_id,
                                connection_name: connection.display_name(),
                                kind: TreeItemKind::Schema,
                                db_type,
                                database_name: Some(database.name.clone()),
                                schema_name: Some(schema.name.clone()),
                                table_name: None,
                                icon: TreeItemIcon {
                                    icon: IconName::Folder,
                                    color: TreeIconColor::Yellow,
                                },
                                environment_type: Some(connection.environment_type),
                                loading: self.shows_item_loading(&schema_key),
                                size_bytes: None,
                                relative_size: None,
                                comment: None,
                                child_tables: None,
                                category: None,
                            };

                            let category_items: Vec<TreeItem<TreeItemMetadata>> = if schema
                                .is_expanded
                            {
                                let children = schema
                                    .tables
                                    .iter()
                                    .map(|table| {
                                        let table_key = format!(
                                            "table:{}:{}:{}:{}",
                                            connection_id, database.name, schema.name, table.name
                                        );
                                        build_object_item(
                                            connection,
                                            connection_id,
                                            db_type,
                                            Some(database.name.clone()),
                                            Some(schema.name.clone()),
                                            table_key,
                                            table,
                                        )
                                    })
                                    .collect();
                                let children = nest_child_tables(
                                    children,
                                    &table_parents(&schema.tables),
                                    &self.expanded_tables,
                                );
                                self.group_into_categories(
                                    connection,
                                    connection_id,
                                    db_type,
                                    Some(database.name.clone()),
                                    Some(schema.name.clone()),
                                    &format!(
                                        "category:{}:{}:{}",
                                        connection_id, database.name, schema.name
                                    ),
                                    children,
                                )
                            } else {
                                Vec::new()
                            };

                            TreeItem::new(schema_key, schema.name.clone(), schema_metadata)
                                .expanded(schema.is_expanded && !schema.tables.is_empty())
                                .children(category_items)
                        })
                        .collect();

                    let item =
                        TreeItem::new(database_key, database.name.clone(), database_metadata)
                            .expanded(database.is_expanded && !database.schemas.is_empty())
                            .children(schema_items);
                    (database.is_template, item)
                })
                .partition(|(is_template, _)| *is_template);
            let mut database_items: Vec<TreeItem<TreeItemMetadata>> =
                regular.into_iter().map(|(_, item)| item).collect();
            if !templates.is_empty() {
                database_items.push(self.templates_folder(
                    connection,
                    connection_id,
                    templates.into_iter().map(|(_, item)| item).collect(),
                ));
            }
            base_item.children(database_items)
        } else {
            // MySQL/SQLite: connection -> category folders -> objects (no
            // schema level). Objects across all schemas are merged, then split
            // into per-type category folders.
            let children = metadata
                .schemas
                .iter()
                .flat_map(|schema| {
                    let items = schema
                        .tables
                        .iter()
                        .map(|table| {
                            let table_key =
                                format!("table:{}:{}:{}", connection_id, schema.name, table.name);
                            build_object_item(
                                connection,
                                connection_id,
                                db_type,
                                Some(schema.name.clone()),
                                None,
                                table_key,
                                table,
                            )
                        })
                        .collect();
                    nest_child_tables(items, &table_parents(&schema.tables), &self.expanded_tables)
                })
                .collect();
            let category_items = self.group_into_categories(
                connection,
                connection_id,
                db_type,
                None,
                None,
                &format!("category:{}", connection_id),
                children,
            );
            base_item.children(category_items)
        }
    }

    /// A connection node's size relative to the largest of the loaded
    /// connections that show one, which are those without database nodes.
    fn relative_connection_size(&self, size: u64) -> Option<f32> {
        let largest = self
            .database_metadata
            .values()
            .filter_map(|metadata| metadata.size_bytes)
            .max()
            .filter(|largest| *largest > 0)?;
        Some((size as f64 / largest as f64) as f32)
    }

    /// Group leaf object items into per-type category folders (Tables, Views,
    /// ...). Each leaf is paired with its `DatabaseItemType` so it can be sorted
    /// into the matching folder. Empty categories are omitted.
    /// The folder the template databases of a PostgreSQL connection sit in,
    /// closed until opened like every folder but Tables.
    fn templates_folder(
        &self,
        connection: &ConnectionData,
        connection_id: i64,
        templates: Vec<TreeItem<TreeItemMetadata>>,
    ) -> TreeItem<TreeItemMetadata> {
        let folder_id = templates_folder_id(connection_id);
        let is_expanded = self.expanded_categories.contains(&folder_id);
        let metadata = TreeItemMetadata {
            connection_id,
            connection_name: connection.display_name(),
            kind: TreeItemKind::Category,
            db_type: connection.db_type,
            database_name: None,
            schema_name: None,
            table_name: None,
            icon: TreeItemIcon {
                icon: IconName::Folder,
                color: TreeIconColor::Yellow,
            },
            environment_type: Some(connection.environment_type),
            loading: false,
            size_bytes: None,
            relative_size: None,
            comment: None,
            child_tables: None,
            category: None,
        };
        TreeItem::new(
            folder_id,
            t!("sidebar.tree.template_databases").into_owned(),
            metadata,
        )
        .expanded(is_expanded)
        .children(templates)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn group_into_categories(
        &self,
        connection: &ConnectionData,
        connection_id: i64,
        db_type: database::DatabaseType,
        database_name: Option<String>,
        schema_name: Option<String>,
        category_key_prefix: &str,
        children: Vec<(DatabaseItemType, TreeItem<TreeItemMetadata>)>,
    ) -> Vec<TreeItem<TreeItemMetadata>> {
        CATEGORY_ORDER
            .iter()
            .copied()
            .filter_map(|(item_type, slug)| {
                let category_children: Vec<TreeItem<TreeItemMetadata>> = children
                    .iter()
                    .filter(|(kind, _)| *kind == item_type)
                    .map(|(_, item)| item.clone())
                    .collect();
                if category_children.is_empty() {
                    return None;
                }

                let label = category_label(item_type, db_type);

                let category_key = format!("{category_key_prefix}:{slug}");
                // Tables are expanded by default; everything else is collapsed.
                // `expanded_categories` records categories the user has toggled
                // away from that default, so membership XORs the default.
                let default_expanded = item_type == DatabaseItemType::Table;
                let is_expanded =
                    default_expanded ^ self.expanded_categories.contains(&category_key);

                // Match the folder's icon and color to the objects it holds so
                // the grouping reads as "more of these".
                let (icon, color, _) = icon_for_item_type(item_type);
                let category_metadata = TreeItemMetadata {
                    connection_id,
                    connection_name: connection.display_name(),
                    kind: TreeItemKind::Category,
                    db_type,
                    database_name: database_name.clone(),
                    schema_name: schema_name.clone(),
                    table_name: None,
                    icon: TreeItemIcon { icon, color },
                    environment_type: Some(connection.environment_type),
                    loading: false,
                    size_bytes: None,
                    relative_size: None,
                    comment: None,
                    child_tables: None,
                    category: Some(item_type),
                };

                // Backends that namespace object names with a separator (e.g.
                // Redis `user:1:name`) fold the flat leaf list into nested
                // folders. SQL backends return `None` and keep a flat list.
                let category_children = match db_type.key_namespace_separator() {
                    Some(separator) => fold_keys_into_namespaces(
                        separator,
                        &category_key,
                        &self.expanded_categories,
                        &category_metadata,
                        TreeItemIcon {
                            icon: IconName::Folder,
                            color: TreeIconColor::Yellow,
                        },
                        category_children,
                    ),
                    None => category_children,
                };

                Some(
                    TreeItem::new(category_key, label, category_metadata)
                        .expanded(is_expanded)
                        .children(category_children),
                )
            })
            .collect()
    }
}

/// Object types grouped into category folders, in display order. The third
/// field is a stable slug used to build the category tree item id.
/// The id segment of the category folder holding objects of `item_type`.
pub(super) fn category_slug(item_type: DatabaseItemType) -> &'static str {
    CATEGORY_ORDER
        .iter()
        .find(|(kind, _)| *kind == item_type)
        .map(|(_, slug)| *slug)
        .unwrap_or("tables")
}

const CATEGORY_ORDER: &[(DatabaseItemType, &str)] = &[
    (DatabaseItemType::Table, "tables"),
    (DatabaseItemType::View, "views"),
    (DatabaseItemType::MaterializedView, "matviews"),
    (DatabaseItemType::Function, "functions"),
    (DatabaseItemType::Procedure, "procedures"),
    (DatabaseItemType::Trigger, "triggers"),
    (DatabaseItemType::Enum, "enums"),
    (DatabaseItemType::CompositeType, "composite_types"),
    (DatabaseItemType::Domain, "domains"),
    (DatabaseItemType::Sequence, "sequences"),
];

/// The name shown on the folder holding objects of `item_type`. The folder of
/// tables lists keys on key/value backends.
fn category_label(
    item_type: DatabaseItemType,
    db_type: database::DatabaseType,
) -> gpui::SharedString {
    match item_type {
        DatabaseItemType::Table if !db_type.supports_sql() => t!("sidebar.category.keys"),
        DatabaseItemType::Table => t!("sidebar.category.tables"),
        DatabaseItemType::View => t!("sidebar.category.views"),
        DatabaseItemType::MaterializedView => t!("sidebar.category.materialized_views"),
        DatabaseItemType::Function => t!("sidebar.category.functions"),
        DatabaseItemType::Procedure => t!("sidebar.category.procedures"),
        DatabaseItemType::Trigger => t!("sidebar.category.triggers"),
        DatabaseItemType::Enum => t!("sidebar.category.enums"),
        DatabaseItemType::CompositeType => t!("sidebar.category.composite_types"),
        DatabaseItemType::Domain => t!("sidebar.category.domains"),
        DatabaseItemType::Sequence => t!("sidebar.category.sequences"),
    }
    .into()
}

/// Build a leaf tree item for a single database object, paired with its type so
/// it can later be grouped into the matching category folder.
#[allow(clippy::too_many_arguments)]
fn build_object_item(
    connection: &ConnectionData,
    connection_id: i64,
    db_type: database::DatabaseType,
    database_name: Option<String>,
    schema_name: Option<String>,
    item_key: String,
    table: &DatabaseTable,
) -> (DatabaseItemType, TreeItem<TreeItemMetadata>) {
    let (icon, color, kind) = icon_for_table(table);

    let metadata = TreeItemMetadata {
        connection_id,
        connection_name: connection.display_name(),
        kind,
        db_type,
        database_name,
        schema_name,
        table_name: Some(table.name.clone()),
        icon: TreeItemIcon { icon, color },
        environment_type: Some(connection.environment_type),
        loading: false,
        size_bytes: table.size_bytes,
        relative_size: table.relative_size,
        comment: table.comment.clone(),
        child_tables: None,
        category: None,
    };

    (
        table.item_type,
        TreeItem::new(item_key, table.name.clone(), metadata),
    )
}

/// The parent of each table in one schema's listing, keyed by table name.
fn table_parents(tables: &[DatabaseTable]) -> HashMap<String, TableParent> {
    tables
        .iter()
        .filter(|table| table.item_type == DatabaseItemType::Table)
        .filter_map(|table| Some((table.name.clone(), table.parent.clone()?)))
        .collect()
}

/// Nest partitions and inheritance children under their parent table, so a
/// partitioned table with hundreds of partitions is one collapsed node.
/// Nesting repeats for sub-partitioned partitions. `items` is one schema's
/// objects and `parents` maps a table name to its parent. A table whose
/// parent is not among the items stays at the top level. A parent starts
/// collapsed unless its id is in `expanded_tables`.
fn nest_child_tables(
    items: Vec<(DatabaseItemType, TreeItem<TreeItemMetadata>)>,
    parents: &HashMap<String, TableParent>,
    expanded_tables: &HashSet<String>,
) -> Vec<(DatabaseItemType, TreeItem<TreeItemMetadata>)> {
    let table_names: HashSet<String> = items
        .iter()
        .filter(|(item_type, _)| *item_type == DatabaseItemType::Table)
        .filter_map(|(_, item)| item.metadata.table_name.clone())
        .collect();
    let nested_parent = |name: &str| -> Option<String> {
        let parent = parents.get(name)?;
        if !table_names.contains(&parent.name) {
            return None;
        }
        // A table must not end up below itself, or it would vanish from the
        // tree along with its ancestors.
        let mut ancestor = parent.name.as_str();
        for _ in 0..parents.len() {
            if ancestor == name {
                return None;
            }
            match parents.get(ancestor) {
                Some(next) => ancestor = next.name.as_str(),
                None => break,
            }
        }
        Some(parent.name.clone())
    };

    let mut top_level = Vec::new();
    let mut children_by_parent: HashMap<String, Vec<TreeItem<TreeItemMetadata>>> = HashMap::new();
    for (item_type, item) in items {
        let parent = match (item_type, item.metadata.table_name.as_deref()) {
            (DatabaseItemType::Table, Some(name)) => nested_parent(name),
            _ => None,
        };
        match parent {
            Some(parent) => children_by_parent.entry(parent).or_default().push(item),
            None => top_level.push((item_type, item)),
        }
    }

    top_level
        .into_iter()
        .map(|(item_type, item)| {
            let item = if item_type == DatabaseItemType::Table {
                attach_child_tables(item, &mut children_by_parent, parents, expanded_tables)
            } else {
                item
            };
            (item_type, item)
        })
        .collect()
}

fn attach_child_tables(
    mut item: TreeItem<TreeItemMetadata>,
    children_by_parent: &mut HashMap<String, Vec<TreeItem<TreeItemMetadata>>>,
    parents: &HashMap<String, TableParent>,
    expanded_tables: &HashSet<String>,
) -> TreeItem<TreeItemMetadata> {
    let Some(children) = item
        .metadata
        .table_name
        .as_ref()
        .and_then(|name| children_by_parent.remove(name))
    else {
        return item;
    };
    let are_partitions = children.iter().any(|child| {
        child
            .metadata
            .table_name
            .as_ref()
            .and_then(|name| parents.get(name))
            .is_some_and(|parent| parent.is_partition)
    });
    let children: Vec<TreeItem<TreeItemMetadata>> = children
        .into_iter()
        .map(|child| attach_child_tables(child, children_by_parent, parents, expanded_tables))
        .collect();
    item.metadata.child_tables = Some(ChildTables {
        count: children.len(),
        are_partitions,
    });
    let is_expanded = expanded_tables.contains(item.id.as_ref());
    item.expanded(is_expanded).children(children)
}

/// Fold a flat list of namespaced leaf items into a nested folder tree by
/// splitting each item's label on `separator`. Leaves keep their original
/// `metadata` (so a click still resolves the full key) and are relabeled to
/// their trailing segment. Intermediate folders clone `base_metadata` (with
/// `folder_icon` swapped in) and derive a stable id from the cumulative path
/// under `id_prefix`, so their expansion survives tree rebuilds via
/// `expanded_categories`.
fn fold_keys_into_namespaces(
    separator: char,
    id_prefix: &str,
    expanded_categories: &std::collections::HashSet<String>,
    base_metadata: &TreeItemMetadata,
    folder_icon: TreeItemIcon,
    leaves: Vec<TreeItem<TreeItemMetadata>>,
) -> Vec<TreeItem<TreeItemMetadata>> {
    let entries = leaves
        .into_iter()
        .map(|leaf| {
            let segments = namespace_segments(&leaf.label, separator);
            (segments, leaf)
        })
        .collect();
    fold_namespace_level(
        id_prefix,
        expanded_categories,
        base_metadata,
        &folder_icon,
        entries,
    )
}

/// The namespace levels of a key: its text split on `separator`, except
/// inside a Redis Cluster hash tag (`user:{tenant:42}:profile`), whose
/// braces pick the key's slot and keep what they hold together.
fn namespace_segments(key: &str, separator: char) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut in_tag = false;
    for character in key.chars() {
        match character {
            '{' if !in_tag => in_tag = true,
            '}' if in_tag => in_tag = false,
            character if character == separator && !in_tag => {
                segments.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(character);
    }
    segments.push(current);
    segments
}

/// One level of the namespace fold: group entries by their leading segment,
/// recursing into deeper segments. A segment can be both a leaf (`foo`) and a
/// folder (`foo:bar`); when both occur the direct leaf is listed first inside
/// the folder. Folders sort before plain leaves, each group alphabetically.
fn fold_namespace_level(
    id_prefix: &str,
    expanded_categories: &std::collections::HashSet<String>,
    base_metadata: &TreeItemMetadata,
    folder_icon: &TreeItemIcon,
    entries: Vec<(Vec<String>, TreeItem<TreeItemMetadata>)>,
) -> Vec<TreeItem<TreeItemMetadata>> {
    // BTreeMap keeps segments in stable alphabetical order. Each group holds an
    // optional direct leaf and the deeper entries below that segment.
    type Group = (
        Option<TreeItem<TreeItemMetadata>>,
        Vec<(Vec<String>, TreeItem<TreeItemMetadata>)>,
    );
    let mut groups: std::collections::BTreeMap<String, Group> = std::collections::BTreeMap::new();

    for (mut segments, leaf) in entries {
        if segments.is_empty() {
            continue;
        }
        let head = segments.remove(0);
        let group = groups.entry(head).or_default();
        if segments.is_empty() {
            group.0 = Some(leaf);
        } else {
            group.1.push((segments, leaf));
        }
    }

    let mut folders = Vec::new();
    let mut plain_leaves = Vec::new();
    for (segment, (direct_leaf, deeper)) in groups {
        if deeper.is_empty() {
            if let Some(mut leaf) = direct_leaf {
                leaf.label = segment.into();
                plain_leaves.push(leaf);
            }
            continue;
        }

        let folder_id = format!("{id_prefix}|{segment}");
        let mut children = fold_namespace_level(
            &folder_id,
            expanded_categories,
            base_metadata,
            folder_icon,
            deeper,
        );
        // A key that is both a value and a prefix (`foo` and `foo:bar`) keeps
        // its own leaf at the top of the folder it heads.
        if let Some(mut leaf) = direct_leaf {
            leaf.label = segment.clone().into();
            children.insert(0, leaf);
        }

        // Namespace folders default to collapsed and are recorded in
        // `expanded_categories` only once opened. This matches the default
        // assumed by `record_expansion` (only `:tables` ids default
        // open), so a folder's state round-trips across tree rebuilds.
        let is_expanded = expanded_categories.contains(&folder_id);
        let mut folder_metadata = base_metadata.clone();
        folder_metadata.icon = folder_icon.clone();
        folders.push(
            TreeItem::new(folder_id, segment, folder_metadata)
                .expanded(is_expanded)
                .children(children),
        );
    }

    folders.extend(plain_leaves);
    folders
}

fn icon_for_table(table: &DatabaseTable) -> (IconName, TreeIconColor, TreeItemKind) {
    let (icon, color, kind) = icon_for_item_type(table.item_type);
    let icon = if table.item_type == DatabaseItemType::Table && table.is_hypertable {
        IconName::TableZap
    } else {
        icon
    };
    (icon, color, kind)
}

/// Pick the icon, color, and metadata kind to render for a given object kind.
fn icon_for_item_type(item_type: DatabaseItemType) -> (IconName, TreeIconColor, TreeItemKind) {
    match item_type {
        DatabaseItemType::Table => (IconName::Sheet, TreeIconColor::Green, TreeItemKind::Table),
        DatabaseItemType::View => (IconName::Eye, TreeIconColor::Cyan, TreeItemKind::View),
        DatabaseItemType::MaterializedView => (
            IconName::LayoutDashboard,
            TreeIconColor::Magenta,
            TreeItemKind::MaterializedView,
        ),
        DatabaseItemType::Procedure => (
            IconName::SquareTerminal,
            TreeIconColor::Magenta,
            TreeItemKind::Procedure,
        ),
        DatabaseItemType::Function => (
            IconName::Braces,
            TreeIconColor::Cyan,
            TreeItemKind::Function,
        ),
        DatabaseItemType::Trigger => (IconName::Zap, TreeIconColor::Red, TreeItemKind::Trigger),
        DatabaseItemType::Enum => schema_object(ObjectKind::Enum, TreeItemKind::Enum),
        DatabaseItemType::CompositeType => {
            schema_object(ObjectKind::CompositeType, TreeItemKind::CompositeType)
        }
        DatabaseItemType::Domain => schema_object(ObjectKind::Domain, TreeItemKind::Domain),
        DatabaseItemType::Sequence => schema_object(ObjectKind::Sequence, TreeItemKind::Sequence),
    }
}

fn schema_object(
    kind: ObjectKind,
    tree_kind: TreeItemKind,
) -> (IconName, TreeIconColor, TreeItemKind) {
    let (icon, color) =
        super::schema_object_icon(kind).unwrap_or((IconName::File, TreeIconColor::Foreground));
    (icon, color, tree_kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hypertables_keep_table_behavior_with_a_distinct_icon() {
        let mut table = DatabaseTable {
            name: "metrics".to_string(),
            _schema: Some("public".to_string()),
            item_type: DatabaseItemType::Table,
            size_bytes: None,
            relative_size: None,
            comment: None,
            parent: None,
            is_hypertable: false,
        };
        let (icon, _, kind) = icon_for_table(&table);
        assert!(matches!(icon, IconName::Sheet));
        assert_eq!(kind, TreeItemKind::Table);

        table.is_hypertable = true;
        let (icon, color, kind) = icon_for_table(&table);
        assert!(matches!(icon, IconName::TableZap));
        assert!(matches!(color, TreeIconColor::Green));
        assert_eq!(kind, TreeItemKind::Table);

        table.item_type = DatabaseItemType::View;
        assert!(matches!(icon_for_table(&table).0, IconName::Eye));
    }

    fn object(
        item_type: DatabaseItemType,
        name: &str,
    ) -> (DatabaseItemType, TreeItem<TreeItemMetadata>) {
        let metadata = TreeItemMetadata {
            connection_id: 1,
            connection_name: "local".to_string(),
            kind: TreeItemKind::Table,
            db_type: database::DatabaseType::PostgreSQL,
            database_name: Some("blanco".to_string()),
            schema_name: Some("public".to_string()),
            table_name: Some(name.to_string()),
            icon: TreeItemIcon {
                icon: IconName::Sheet,
                color: TreeIconColor::Green,
            },
            environment_type: None,
            loading: false,
            size_bytes: None,
            relative_size: None,
            comment: None,
            child_tables: None,
            category: None,
        };
        (
            item_type,
            TreeItem::new(format!("table:{name}"), name.to_string(), metadata),
        )
    }

    fn table(name: &str) -> (DatabaseItemType, TreeItem<TreeItemMetadata>) {
        object(DatabaseItemType::Table, name)
    }

    fn parents(entries: &[(&str, &str, bool)]) -> HashMap<String, TableParent> {
        entries
            .iter()
            .map(|(child, parent, is_partition)| {
                (
                    child.to_string(),
                    TableParent {
                        name: parent.to_string(),
                        is_partition: *is_partition,
                    },
                )
            })
            .collect()
    }

    fn measurements_schema() -> (
        Vec<(DatabaseItemType, TreeItem<TreeItemMetadata>)>,
        HashMap<String, TableParent>,
    ) {
        let items = vec![
            table("capitals"),
            table("cities"),
            table("measurements"),
            table("measurements_2025"),
            table("measurements_2026"),
            table("measurements_2026_eu"),
            table("measurements_2026_us"),
            object(DatabaseItemType::Function, "measurements_2026_us"),
            table("standalone"),
        ];
        let parents = parents(&[
            ("capitals", "cities", false),
            ("measurements_2025", "measurements", true),
            ("measurements_2026", "measurements", true),
            ("measurements_2026_eu", "measurements_2026", true),
            ("measurements_2026_us", "measurements_2026", true),
        ]);
        (items, parents)
    }

    fn ids(items: &[TreeItem<TreeItemMetadata>]) -> Vec<&str> {
        items.iter().map(|item| item.id.as_ref()).collect()
    }

    #[test]
    fn partitions_nest_collapsed_under_their_parent_with_a_count() {
        let (items, parents) = measurements_schema();
        let nested = nest_child_tables(items, &parents, &HashSet::new());

        let top_level: Vec<&str> = nested.iter().map(|(_, item)| item.id.as_ref()).collect();
        assert_eq!(
            top_level,
            [
                "table:cities",
                "table:measurements",
                "table:measurements_2026_us",
                "table:standalone",
            ],
            "children leave the top level; a function sharing a partition's name stays"
        );
        assert_eq!(nested[2].0, DatabaseItemType::Function);

        let measurements = &nested[1].1;
        assert!(!measurements.is_expanded());
        assert_eq!(
            measurements.metadata.child_tables,
            Some(ChildTables {
                count: 2,
                are_partitions: true,
            })
        );
        assert_eq!(
            ids(&measurements.children),
            ["table:measurements_2025", "table:measurements_2026"]
        );

        let sub_partitioned = &measurements.children[1];
        assert!(!sub_partitioned.is_expanded());
        assert_eq!(
            sub_partitioned
                .metadata
                .child_tables
                .map(|child_tables| child_tables.count),
            Some(2)
        );
        assert_eq!(
            ids(&sub_partitioned.children),
            ["table:measurements_2026_eu", "table:measurements_2026_us"]
        );
        assert_eq!(measurements.children[0].metadata.child_tables, None);

        let cities = &nested[0].1;
        assert_eq!(
            cities.metadata.child_tables,
            Some(ChildTables {
                count: 1,
                are_partitions: false,
            })
        );
        assert_eq!(ids(&cities.children), ["table:capitals"]);
    }

    #[test]
    fn expanded_parent_tables_stay_open() {
        let (items, parents) = measurements_schema();
        let expanded = HashSet::from(["table:measurements".to_string()]);
        let nested = nest_child_tables(items, &parents, &expanded);
        let measurements = &nested[1].1;
        assert!(measurements.is_expanded());
        assert!(!measurements.children[1].is_expanded());
    }

    #[test]
    fn a_table_whose_parent_is_not_listed_stays_at_the_top_level() {
        let items = vec![table("measurements_2024"), table("standalone")];
        let parents = parents(&[
            ("measurements_2024", "measurements", true),
            ("standalone", "standalone", false),
        ]);
        let nested = nest_child_tables(items, &parents, &HashSet::new());
        let top_level: Vec<&str> = nested.iter().map(|(_, item)| item.id.as_ref()).collect();
        assert_eq!(top_level, ["table:measurements_2024", "table:standalone"]);
        assert!(nested.iter().all(|(_, item)| item.children.is_empty()));
    }

    #[test]
    fn filter_finds_a_partition_and_reveals_it_under_its_parents() {
        let (items, parents) = measurements_schema();
        let nested = nest_child_tables(items, &parents, &HashSet::new());
        let (_, schema_metadata) = table("public");
        let schema = TreeItem::new("schema:public", "public", schema_metadata.metadata)
            .children(nested.into_iter().map(|(_, item)| item));

        let filtered = crate::connections::filter_tree_items(
            &[schema],
            &crate::name_filter::NameFilter::parse("2026_eu"),
        );
        let measurements = &filtered[0].children[0];
        assert_eq!(measurements.id.as_ref(), "table:measurements");
        assert!(measurements.is_expanded());
        assert_eq!(
            measurements
                .metadata
                .child_tables
                .map(|child_tables| child_tables.count),
            Some(2),
            "the parent keeps counting every partition while filtered"
        );
        let sub_partitioned = &measurements.children[0];
        assert!(sub_partitioned.is_expanded());
        assert_eq!(
            ids(&sub_partitioned.children),
            ["table:measurements_2026_eu"]
        );
    }

    #[test]
    fn key_namespaces_keep_hash_tags_whole() {
        assert_eq!(
            namespace_segments("user:{tenant:42}:profile", ':'),
            ["user", "{tenant:42}", "profile"]
        );
        assert_eq!(namespace_segments("a:b:", ':'), ["a", "b", ""]);
        // An unclosed brace is no tag, but text without separators after it.
        assert_eq!(namespace_segments("odd:{open:x", ':'), ["odd", "{open:x"]);
    }
}

/// The id of a connection's Templates folder, which `expanded_categories`
/// holds while it is open.
pub(super) fn templates_folder_id(connection_id: i64) -> String {
    format!("category:{connection_id}:templates")
}
