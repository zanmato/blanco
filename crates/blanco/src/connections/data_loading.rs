use anyhow::Context as _;
use blanco_core::{EntityType, TableParent};
use database::DatabaseService;
use gpui::Context;

use crate::object_index::{IndexTarget, ObjectIndex};
use crate::result_ext::ResultExt;
use crate::status_bar::{ActivityReporter, ActivityResult};

use super::ConnectionsPanel;
use super::reveal::NamespaceTarget;

/// Populate `DatabaseTable::relative_size` for items in a single schema using
/// linear normalization.
pub(super) fn compute_relative_sizes(items: &mut [DatabaseTable]) {
    let max = items
        .iter()
        .filter_map(|item| item.size_bytes)
        .max()
        .unwrap_or(0);
    if max == 0 {
        return;
    }
    for item in items.iter_mut() {
        if let Some(size) = item.size_bytes {
            item.relative_size = Some((size as f64 / max as f64) as f32);
        }
    }
}

/// Represents a database schema with its tables
#[derive(Debug, Clone)]
pub struct DatabaseSchema {
    pub name: String,
    pub tables: Vec<DatabaseTable>,
    pub is_expanded: bool,
}

/// Represents a database table
#[derive(Debug, Clone)]
pub struct DatabaseTable {
    pub name: String,
    pub _schema: Option<String>,
    pub item_type: DatabaseItemType,
    /// Physical size in bytes as reported by the database. `None` for object
    /// types that don't have a meaningful size (views, functions, ...) or for
    /// backends that don't report size.
    pub size_bytes: Option<u64>,
    /// Size normalized against siblings within the same schema, on a `log2`
    /// scale in `[0.0, 1.0]`. `None` when no siblings reported a size.
    pub relative_size: Option<f32>,
    /// The comment stored on the object, shown in its tooltip.
    pub comment: Option<String>,
    /// The table this table is a partition or inheritance child of, when that
    /// table is in the same schema. The tree nests it under that table.
    pub parent: Option<TableParent>,
    pub is_hypertable: bool,
}

/// The stored comment for an item of `kind` named `name`.
fn item_comment(
    comments: &blanco_core::ObjectComments,
    kind: DatabaseItemType,
    name: &str,
) -> Option<String> {
    let map = match kind {
        DatabaseItemType::Table | DatabaseItemType::View | DatabaseItemType::MaterializedView => {
            &comments.relations
        }
        DatabaseItemType::Procedure | DatabaseItemType::Function => &comments.routines,
        DatabaseItemType::Trigger
        | DatabaseItemType::Enum
        | DatabaseItemType::CompositeType
        | DatabaseItemType::Domain
        | DatabaseItemType::Sequence => return None,
    };
    map.get(name).cloned()
}

/// Type of database item (table, view, materialized view, or stored
/// routine/trigger). Routines and triggers share the same tree level as
/// tables/views; an icon distinguishes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseItemType {
    Table,
    View,
    MaterializedView,
    Procedure,
    Function,
    Trigger,
    Enum,
    CompositeType,
    Domain,
    Sequence,
}

/// Represents a database with its schemas
#[derive(Debug, Clone)]
pub struct Database {
    pub name: String,
    pub schemas: Vec<DatabaseSchema>,
    pub is_expanded: bool,
    /// Size in bytes, fetched after the database list is shown. `None` until
    /// then, and for a database the user may not read the size of.
    pub size_bytes: Option<u64>,
    /// Size relative to the largest database on the connection.
    pub relative_size: Option<f32>,
    /// Listed in the connection's Templates folder.
    pub is_template: bool,
}

/// Metadata about a database's schemas and tables
#[derive(Debug, Clone)]
pub struct DatabaseMetadata {
    pub _connection_id: Option<i64>,
    pub databases: Vec<Database>, // For PostgreSQL: database -> schema -> table
    pub schemas: Vec<DatabaseSchema>, // For SQLite: direct schema -> table
    pub supports_schemas: bool,
    /// Size in bytes of the schemas of a backend without database nodes,
    /// shown on the connection node.
    pub size_bytes: Option<u64>,
    /// A key/value store has more keys matching the filter than are listed.
    pub keys_truncated: bool,
}

impl DatabaseMetadata {
    /// Puts sizes keyed by database name on the database nodes, or for a
    /// backend without them, the total of its schemas on the connection.
    pub(super) fn apply_database_sizes(&mut self, sizes: &std::collections::HashMap<String, u64>) {
        if self.supports_schemas {
            for database in &mut self.databases {
                database.size_bytes = sizes.get(&database.name).copied();
            }
            let largest = self
                .databases
                .iter()
                .filter_map(|database| database.size_bytes)
                .max()
                .unwrap_or(0);
            for database in &mut self.databases {
                database.relative_size = database
                    .size_bytes
                    .filter(|_| largest > 0)
                    .map(|size| (size as f64 / largest as f64) as f32);
            }
        } else {
            self.size_bytes = self
                .schemas
                .iter()
                .filter_map(|schema| sizes.get(&schema.name).copied())
                .reduce(|total, size| total + size);
        }
    }
}

/// A database whose schemas were listed when its connection was refreshed,
/// so the refresh lists them again instead of leaving it closed and empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReopenedDatabase {
    pub name: String,
    pub expanded: bool,
    /// The schemas that were open, to load and open again.
    pub open_schemas: Vec<String>,
}

impl DatabaseMetadata {
    /// The databases a refresh should list again, with the schemas that were
    /// open in them.
    pub(super) fn reopened_databases(&self) -> Vec<ReopenedDatabase> {
        self.databases
            .iter()
            .filter(|database| !database.schemas.is_empty())
            .map(|database| ReopenedDatabase {
                name: database.name.clone(),
                expanded: database.is_expanded,
                open_schemas: database
                    .schemas
                    .iter()
                    .filter(|schema| schema.is_expanded && !schema.tables.is_empty())
                    .map(|schema| schema.name.clone())
                    .collect(),
            })
            .collect()
    }
}

/// A connection's top level, and the database and schema to open in it.
/// A connection's tree, where to open it, and the schema listings it read,
/// for the search index: database, schema and objects.
type LoadedConnection = (
    DatabaseMetadata,
    Option<NamespaceTarget>,
    Vec<(String, Option<String>, Vec<(String, EntityType)>)>,
);

/// Why a connection's children are loaded, which decides what opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConnectionLoad {
    /// A query ran on the connection. The tree stays as it is.
    Background,
    /// Open the connection node only, as a refresh or a reveal does.
    Expand,
    /// The user opened the connection: open its node and, unless the
    /// connection turns it off, the database and schema a session lands in.
    Open,
}

/// Which keys of a key/value store the tree lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyFilter {
    /// Glob pattern matched on the server (SCAN's MATCH).
    pub pattern: String,
    pub limit: usize,
}

impl KeyFilter {
    /// Keys listed per page; Load More Keys adds another page.
    pub const PAGE: usize = 1000;
}

impl Default for KeyFilter {
    fn default() -> Self {
        Self {
            pattern: "*".to_string(),
            limit: Self::PAGE,
        }
    }
}

impl ConnectionsPanel {
    /// Load connection children (databases for PostgreSQL, schemas for SQLite) on demand
    pub(super) fn load_connection_children(
        &mut self,
        connection_id: i64,
        load: ConnectionLoad,
        cx: &mut Context<Self>,
    ) {
        if self.loaded_connections.contains(&connection_id) {
            return; // Already loaded
        }

        let db_service = DatabaseService::global(cx).clone();

        let connection_data = self
            .connections
            .iter()
            .find(|connection| connection.id == Some(connection_id));
        let connection_label = connection_data
            .map(|connection| connection.name.clone())
            .unwrap_or_else(|| {
                t!("sidebar.tree.connection_fallback", id = connection_id).into_owned()
            });
        let pinned_database = connection_data
            .and_then(|connection| connection.pinned_database())
            .map(str::to_string);
        let namespace_query = connection_data
            .filter(|connection| load == ConnectionLoad::Open && connection.open_default_schema)
            .and_then(|connection| connection.db_type.dialect().current_namespace_query());
        let configured_database = connection_data
            .and_then(|connection| connection.database_name.clone())
            .filter(|database| !database.is_empty());
        let activity = ActivityReporter::global(cx).begin(t!(
            "sidebar.activity.listing_schema",
            connection = connection_label
        ));
        let key_filter = self
            .key_filters
            .get(&connection_id)
            .cloned()
            .unwrap_or_default();

        cx.spawn(async move |this_handle, cx| {
            let activity = activity;

            // Build the metadata, treating a failed top-level listing (databases
            // for schema-aware backends, schemas otherwise) as a connection
            // failure. Lazy backends like PostgreSQL only open the SSH tunnel
            // eagerly, so bad credentials don't surface from
            // `get_or_create_connection`, only from the first real query here.
            let metadata_result: anyhow::Result<LoadedConnection> = async {
                let connection = db_service
                    .get_or_create_connection(connection_id, None)
                    .await?;
                tracing::debug!("Connected to database: {}", connection.get_display_name());

                // Validate the connection up front. For lazy backends like
                // PostgreSQL `get_or_create_connection` only opens the SSH tunnel,
                // so bad credentials would otherwise surface as a slow, opaque
                // pool timeout on the first listing query below.
                connection.ping().await?;

                // Check if the connection supports schemas
                let supports_schemas = connection.supports_schemas();

                if supports_schemas {
                    // For PostgreSQL: Load databases only (schemas loaded lazily)
                    let databases = match pinned_database {
                        Some(name) => vec![blanco_core::ListedDatabase {
                            name,
                            is_template: false,
                        }],
                        None => connection
                            .list_databases()
                            .await
                            .context(t!("sidebar.errors.list_databases"))?,
                    };
                    tracing::info!(
                        "Connection {} supports schemas. Loaded {} databases: {:?}",
                        connection_id,
                        databases.len(),
                        databases
                    );

                    let namespace = match namespace_query {
                        Some(query) => current_namespace(
                            connection.as_ref(),
                            connection_id,
                            configured_database.as_deref(),
                            query,
                        )
                        .await
                        .log_err()
                        .flatten(),
                        None => None,
                    };

                    let metadata = DatabaseMetadata {
                        _connection_id: Some(connection_id),
                        databases: databases
                            .into_iter()
                            .map(|database| Database {
                                name: database.name,
                                schemas: Vec::new(), // Will be loaded lazily
                                is_expanded: false,
                                size_bytes: None,
                                relative_size: None,
                                is_template: database.is_template,
                            })
                            .collect(),
                        schemas: Vec::new(), // Not used for PostgreSQL
                        supports_schemas,
                        size_bytes: None,
                        keys_truncated: false,
                    };
                    Ok((metadata, namespace, Vec::new()))
                } else {
                    // For SQLite: Load schemas and their tables (no databases level)
                    let schemas = connection
                        .get_schemas()
                        .await
                        .context(t!("sidebar.errors.list_schemas"))?;
                    tracing::info!(
                        "Connection {} loaded {} schemas: {:?}",
                        connection_id,
                        schemas.len(),
                        schemas
                    );

                    // Load tables, views, and routines for all schemas
                    // (SQLite/MySQL need this for proper tree display).
                    let mut schema_tables: Vec<(String, Vec<DatabaseTable>)> = Vec::new();
                    let mut listings = Vec::new();
                    let mut keys_truncated = false;
                    for schema_name in &schemas {
                        let mut all_items: Vec<DatabaseTable> = Vec::new();
                        let sizes = connection
                            .get_object_sizes(Some(schema_name))
                            .await
                            .unwrap_or_default();
                        let comments = connection
                            .get_object_comments(Some(schema_name))
                            .await
                            .unwrap_or_default();
                        let hypertables = connection
                            .get_hypertables(Some(schema_name))
                            .await
                            .log_err()
                            .unwrap_or_default();
                        let parents = connection
                            .get_table_parents(Some(schema_name))
                            .await
                            .log_err()
                            .unwrap_or_default();
                        let push = |items: &mut Vec<DatabaseTable>,
                                    v: Vec<String>,
                                    kind: DatabaseItemType,
                                    sizes: &std::collections::HashMap<String, u64>| {
                            for n in v {
                                let size_bytes = if matches!(
                                    kind,
                                    DatabaseItemType::Table | DatabaseItemType::MaterializedView
                                ) {
                                    sizes.get(&n).copied()
                                } else {
                                    None
                                };
                                let parent = if kind == DatabaseItemType::Table {
                                    parents.get(&n).cloned()
                                } else {
                                    None
                                };
                                items.push(DatabaseTable {
                                    comment: item_comment(&comments, kind, &n),
                                    is_hypertable: kind == DatabaseItemType::Table
                                        && hypertables.contains(&n),
                                    name: n,
                                    _schema: Some(schema_name.clone()),
                                    item_type: kind,
                                    size_bytes,
                                    relative_size: None,
                                    parent,
                                });
                            }
                        };
                        // Key/value stores list their keys filtered and paged on
                        // the server.
                        let tables = if connection.database_type().inspects_objects() {
                            connection
                                .list_keys(&key_filter.pattern, key_filter.limit)
                                .await
                                .map(|listing| {
                                    keys_truncated |= listing.truncated;
                                    listing.keys
                                })
                        } else {
                            connection.get_tables(Some(schema_name)).await
                        };
                        let views = connection.get_views(Some(schema_name)).await;
                        if let (Ok(tables), Ok(views)) = (&tables, &views)
                            && connection.database_type().supports_sql()
                        {
                            listings.push((
                                schema_name.clone(),
                                None,
                                indexed_objects(tables, views, &[]),
                            ));
                        }
                        if let Ok(v) = tables {
                            push(&mut all_items, v, DatabaseItemType::Table, &sizes);
                        }
                        if let Ok(v) = views {
                            push(&mut all_items, v, DatabaseItemType::View, &sizes);
                        }
                        if let Ok(v) = connection.list_procedures(Some(schema_name)).await {
                            push(&mut all_items, v, DatabaseItemType::Procedure, &sizes);
                        }
                        if let Ok(v) = connection.list_functions(Some(schema_name)).await {
                            push(&mut all_items, v, DatabaseItemType::Function, &sizes);
                        }
                        if let Ok(v) = connection.list_triggers(Some(schema_name)).await {
                            push(&mut all_items, v, DatabaseItemType::Trigger, &sizes);
                        }

                        // Sort all items alphabetically by name
                        all_items.sort_by(|a, b| a.name.cmp(&b.name));

                        compute_relative_sizes(&mut all_items);

                        schema_tables.push((schema_name.clone(), all_items));
                    }

                    let metadata = DatabaseMetadata {
                        _connection_id: Some(connection_id),
                        databases: Vec::new(), // Not used for SQLite
                        schemas: schema_tables
                            .into_iter()
                            .map(|(schema_name, tables)| DatabaseSchema {
                                name: schema_name,
                                tables,
                                is_expanded: false,
                            })
                            .collect(),
                        supports_schemas,
                        size_bytes: None,
                        keys_truncated,
                    };
                    Ok((metadata, None, listings))
                }
            }
            .await;

            match metadata_result {
                Ok((metadata, namespace, listings)) => {
                    // Update the panel with loaded metadata
                    this_handle
                        .update(cx, |this, cx| {
                            for (database_name, schema_name, objects) in listings {
                                ObjectIndex::record_schema(
                                    connection_id,
                                    database_name,
                                    schema_name,
                                    objects,
                                    cx,
                                );
                            }
                            if let Some(target) = this
                                .connections
                                .iter()
                                .find(|connection| connection.id == Some(connection_id))
                                .and_then(IndexTarget::from_connection)
                            {
                                ObjectIndex::index_if_due(target, cx);
                            }
                            // Clear loading state for this connection
                            let item_id = format!("connection:{}", connection_id);
                            this.set_item_loading(&item_id, false, cx);

                            let reopened = this
                                .reopen_after_refresh
                                .remove(&connection_id)
                                .unwrap_or_default()
                                .into_iter()
                                .filter(|reopened| {
                                    metadata
                                        .databases
                                        .iter()
                                        .any(|database| database.name == reopened.name)
                                })
                                .collect::<Vec<_>>();
                            this.database_metadata.insert(connection_id, metadata);
                            this.loaded_connections.insert(connection_id);
                            if load != ConnectionLoad::Background {
                                this.expanded_connections.insert(connection_id);
                            }
                            this.note_reveal_load_landed(&item_id);

                            // Build tree items with all loaded connections visible
                            this.update_tree_items(cx);
                            if let Some(namespace) = namespace {
                                this.open_namespace(namespace, cx);
                            }

                            for database in reopened {
                                this.set_item_loading(
                                    &format!("database:{connection_id}:{}", database.name),
                                    true,
                                    cx,
                                );
                                this.load_database_children(
                                    connection_id,
                                    database.name.clone(),
                                    Some(database),
                                    cx,
                                );
                            }

                            cx.notify();
                            this.load_database_sizes(connection_id, cx);
                        })
                        .log_err();
                }
                Err(e) => {
                    tracing::error!("Failed to load connection {}: {:#}", connection_id, e);

                    // Evict the half-open connection so it doesn't linger as
                    // "connected" in the sidebar and so the next attempt
                    // reconnects (and tears down its SSH tunnel if unused).
                    db_service.disconnect(connection_id, None).await.log_err();

                    // Surface the failure in the status bar rather than silently
                    // degrading to an empty tree.
                    activity.finish(ActivityResult::Err(
                        format!("{connection_label}: {e}").into(),
                    ));

                    this_handle
                        .update(cx, |this, cx| {
                            let item_id = format!("connection:{}", connection_id);
                            this.set_item_loading(&item_id, false, cx);
                            // Drop any state a racing connect may have recorded so
                            // the tree rebuild reflects the disconnected state.
                            this.forget_connection(connection_id);
                            this.note_reveal_load_landed(&item_id);
                            this.update_tree_items(cx);
                            cx.notify();
                        })
                        .log_err();
                }
            }
        })
        .detach();
    }

    /// Fetch database sizes once the tree shows the databases, since summing
    /// them can be slow on a large server. A failure leaves the sizes out.
    fn load_database_sizes(&mut self, connection_id: i64, cx: &mut Context<Self>) {
        let db_service = DatabaseService::global(cx).clone();
        cx.spawn(async move |this_handle, cx| {
            let sizes = async {
                db_service
                    .get_or_create_connection(connection_id, None)
                    .await?
                    .get_database_sizes()
                    .await
            }
            .await;
            let sizes = match sizes {
                Ok(sizes) => sizes,
                Err(error) => {
                    tracing::debug!("No database sizes for connection {connection_id}: {error:#}");
                    return;
                }
            };
            this_handle
                .update(cx, |this, cx| {
                    let Some(metadata) = this.database_metadata.get_mut(&connection_id) else {
                        return;
                    };
                    metadata.apply_database_sizes(&sizes);
                    this.update_tree_items(cx);
                    cx.notify();
                })
                .log_err();
        })
        .detach();
    }

    /// Load schemas for a specific database (PostgreSQL only)
    pub(super) fn load_database_children(
        &mut self,
        connection_id: i64,
        database_name: String,
        reopened: Option<ReopenedDatabase>,
        cx: &mut Context<Self>,
    ) {
        let db_service = DatabaseService::global(cx).clone();

        cx.spawn(async move |this_handle, cx| {
            match db_service
                .get_or_create_connection(connection_id, Some(&database_name))
                .await
            {
                Ok(connection) => {
                    tracing::debug!(
                        "Loading schemas for database: {} on connection {}",
                        database_name,
                        connection_id
                    );

                    // Load schemas for this specific database
                    let schemas = match connection.get_schemas().await {
                        Ok(schema_list) => {
                            tracing::info!(
                                "Loaded {} schemas for database {} on connection {}: {:?}",
                                schema_list.len(),
                                database_name,
                                connection_id,
                                schema_list
                            );
                            schema_list
                        }
                        Err(e) => {
                            tracing::error!(
                                "Failed to load schemas for database {} on connection {}: {}",
                                database_name,
                                connection_id,
                                e
                            );
                            Vec::new()
                        }
                    };

                    // Register each schema with an empty table list. Tables and
                    // views are loaded lazily when the user expands a schema, so
                    // we avoid introspecting every schema up front.
                    let mut schema_tables: Vec<(String, Vec<DatabaseTable>)> = Vec::new();
                    for schema_name in &schemas {
                        let all_items: Vec<DatabaseTable> = Vec::new();

                        /*
                        Don't perform any initial loading here - load on schema expand instead
                        // Load tables
                        if let Ok(table_list) = connection.get_tables(Some(schema_name)).await {
                            for table_name in table_list {
                                all_items.push(DatabaseTable {
                                    name: table_name,
                                    _schema: Some(schema_name.clone()),
                                    item_type: DatabaseItemType::Table,
                                });
                            }
                        }

                        // Load views
                        if let Ok(view_list) = connection.get_views(Some(schema_name)).await {
                            for view_name in view_list {
                                all_items.push(DatabaseTable {
                                    name: view_name,
                                    _schema: Some(schema_name.clone()),
                                    item_type: DatabaseItemType::View,
                                });
                            }
                        }

                        // Sort all items alphabetically by name
                        all_items.sort_by(|a, b| a.name.cmp(&b.name));
                        */

                        schema_tables.push((schema_name.clone(), all_items));
                    }

                    // Update the panel with loaded schemas
                    this_handle
                        .update(cx, |this, cx| {
                            // Clear loading state for this database
                            let item_id = format!("database:{}:{}", connection_id, database_name);
                            this.set_item_loading(&item_id, false, cx);
                            this.note_reveal_load_landed(&item_id);

                            if let Some(metadata) = this.database_metadata.get_mut(&connection_id) {
                                // Find the database and update its schemas
                                if let Some(database) = metadata
                                    .databases
                                    .iter_mut()
                                    .find(|db| db.name == database_name)
                                {
                                    database.schemas = schema_tables
                                        .into_iter()
                                        .map(|(schema_name, tables)| DatabaseSchema {
                                            name: schema_name,
                                            tables,
                                            is_expanded: false,
                                        })
                                        .collect();
                                    database.is_expanded =
                                        reopened.as_ref().is_none_or(|reopened| reopened.expanded);
                                }

                                if let Some(reopened) = reopened {
                                    let listed: Vec<String> = metadata
                                        .databases
                                        .iter()
                                        .find(|db| db.name == database_name)
                                        .map(|database| {
                                            database
                                                .schemas
                                                .iter()
                                                .map(|schema| schema.name.clone())
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    for schema_name in reopened
                                        .open_schemas
                                        .into_iter()
                                        .filter(|schema_name| listed.contains(schema_name))
                                    {
                                        this.load_schema_children(
                                            connection_id,
                                            database_name.clone(),
                                            schema_name,
                                            cx,
                                        );
                                    }
                                }

                                this.update_tree_items(cx);
                                cx.notify();
                            }
                        })
                        .log_err();
                }
                Err(e) => {
                    tracing::error!(
                        "Failed to get connection for database {} on connection {}: {}",
                        database_name,
                        connection_id,
                        e
                    );
                    // Clear loading state on error
                    this_handle
                        .update(cx, |this, cx| {
                            let item_id = format!("database:{}:{}", connection_id, database_name);
                            this.set_item_loading(&item_id, false, cx);
                            this.note_reveal_load_landed(&item_id);
                            this.advance_reveal(cx);
                            cx.notify();
                        })
                        .log_err();
                }
            }
        })
        .detach();
    }

    /// Load tables for a specific schema (PostgreSQL only)
    pub(super) fn load_schema_children(
        &mut self,
        connection_id: i64,
        database_name: String,
        schema_name: String,
        cx: &mut Context<Self>,
    ) {
        let db_service = DatabaseService::global(cx).clone();

        cx.spawn(async move |this_handle, cx| {
            match db_service.get_or_create_connection(connection_id, Some(&database_name)).await {
                Ok(connection) => {
                    tracing::debug!("Loading tables, views for schema: {} in database: {} on connection {}", schema_name, database_name, connection_id);

                    // Load tables, views, materialized views, and routines.
                    let tables_result = connection.get_tables(Some(&schema_name)).await;
                    let views_result = connection.get_views(Some(&schema_name)).await;
                    let matviews_result = connection.get_materialized_views(Some(&schema_name)).await;
                    let procs_result = connection.list_procedures(Some(&schema_name)).await;
                    let funcs_result = connection.list_functions(Some(&schema_name)).await;
                    let triggers_result = connection.list_triggers(Some(&schema_name)).await;
                    let types_result = connection.list_types(Some(&schema_name)).await;
                    let sequences_result = connection.list_sequences(Some(&schema_name)).await;

                    let sizes = connection
                        .get_object_sizes(Some(&schema_name))
                        .await
                        .unwrap_or_default();
                    let comments = connection
                        .get_object_comments(Some(&schema_name))
                        .await
                        .unwrap_or_default();

                    let hypertables = connection
                        .get_hypertables(Some(&schema_name))
                        .await
                        .log_err()
                        .unwrap_or_default();
                    let parents = connection
                        .get_table_parents(Some(&schema_name))
                        .await
                        .log_err()
                        .unwrap_or_default();

                    let listing = match (&tables_result, &views_result, &matviews_result) {
                        (Ok(tables), Ok(views), Ok(matviews))
                            if connection.database_type().supports_sql() =>
                        {
                            Some(indexed_objects(tables, views, matviews))
                        }
                        _ => None,
                    };

                    let mut all_items: Vec<DatabaseTable> = Vec::new();
                    let push_named = |items: &mut Vec<DatabaseTable>,
                                      names: Vec<String>,
                                      kind: DatabaseItemType,
                                      sizes: &std::collections::HashMap<String, u64>| {
                        for n in names {
                            let size_bytes = if matches!(
                                kind,
                                DatabaseItemType::Table | DatabaseItemType::MaterializedView
                            ) {
                                sizes.get(&n).copied()
                            } else {
                                None
                            };
                            let parent = if kind == DatabaseItemType::Table {
                                parents.get(&n).cloned()
                            } else {
                                None
                            };
                            items.push(DatabaseTable {
                                comment: item_comment(&comments, kind, &n),
                                    is_hypertable: kind == DatabaseItemType::Table
                                        && hypertables.contains(&n),
                                name: n,
                                _schema: Some(schema_name.clone()),
                                item_type: kind,
                                size_bytes,
                                relative_size: None,
                                parent,
                            });
                        }
                    };
                    if let Ok(v) = tables_result {
                        push_named(&mut all_items, v, DatabaseItemType::Table, &sizes);
                    }
                    if let Ok(v) = views_result {
                        push_named(&mut all_items, v, DatabaseItemType::View, &sizes);
                    }
                    if let Ok(v) = matviews_result {
                        push_named(&mut all_items, v, DatabaseItemType::MaterializedView, &sizes);
                    }
                    if let Ok(v) = procs_result {
                        push_named(&mut all_items, v, DatabaseItemType::Procedure, &sizes);
                    }
                    if let Ok(v) = funcs_result {
                        push_named(&mut all_items, v, DatabaseItemType::Function, &sizes);
                    }
                    if let Ok(v) = triggers_result {
                        push_named(&mut all_items, v, DatabaseItemType::Trigger, &sizes);
                    }
                    match types_result {
                        Ok(types) => {
                            for (name, kind) in types {
                                let item_type = match kind {
                                    blanco_core::ObjectKind::Enum => DatabaseItemType::Enum,
                                    blanco_core::ObjectKind::CompositeType => {
                                        DatabaseItemType::CompositeType
                                    }
                                    blanco_core::ObjectKind::Domain => DatabaseItemType::Domain,
                                    _ => continue,
                                };
                                push_named(&mut all_items, vec![name], item_type, &sizes);
                            }
                        }
                        Err(error) => tracing::warn!("Could not list the types of {schema_name}: {error:#}"),
                    }
                    match sequences_result {
                        Ok(v) => push_named(&mut all_items, v, DatabaseItemType::Sequence, &sizes),
                        Err(error) => tracing::warn!("Could not list the sequences of {schema_name}: {error:#}"),
                    }

                    // Sort all items alphabetically by name
                    all_items.sort_by(|a, b| a.name.cmp(&b.name));

                    compute_relative_sizes(&mut all_items);

                    // Update the panel with loaded items
                    this_handle.update(cx, |this, cx| {
                        if let Some(objects) = listing {
                            ObjectIndex::record_schema(
                                connection_id,
                                database_name.clone(),
                                Some(schema_name.clone()),
                                objects,
                                cx,
                            );
                        }
                        this.note_reveal_load_landed(&format!(
                            "schema:{connection_id}:{database_name}:{schema_name}"
                        ));
                        if let Some(metadata) = this.database_metadata.get_mut(&connection_id) {
                            // Find the database and schema, then update its tables
                            if let Some(database) = metadata.databases.iter_mut().find(|db| db.name == database_name)
                                && let Some(schema) = database.schemas.iter_mut().find(|s| s.name == schema_name) {
                                    schema.tables = all_items;
                                    schema.is_expanded = true; // Mark as expanded
                                }

                            // Rebuild tree to show loaded tables
                            this.update_tree_items(cx);
                            cx.notify();
                        }
                    }).log_err();
                }
                Err(e) => {
                    tracing::error!("Failed to get connection for schema {} in database {} on connection {}: {}", schema_name, database_name, connection_id, e);
                    this_handle
                        .update(cx, |this, cx| {
                            this.note_reveal_load_landed(&format!(
                                "schema:{connection_id}:{database_name}:{schema_name}"
                            ));
                            this.advance_reveal(cx);
                        })
                        .log_err();
                }
            }
        })
        .detach();
    }
}

/// A schema's tables, views and materialized views as the search index
/// stores them.
fn indexed_objects(
    tables: &[String],
    views: &[String],
    materialized_views: &[String],
) -> Vec<(String, EntityType)> {
    tables
        .iter()
        .map(|name| (name.clone(), EntityType::Table))
        .chain(views.iter().map(|name| (name.clone(), EntityType::View)))
        .chain(
            materialized_views
                .iter()
                .map(|name| (name.clone(), EntityType::MaterializedView)),
        )
        .collect()
}

/// The database and schema a new session on the connection lands in, from
/// the dialect's `query`. The database is required, the schema optional.
/// The query runs in the configured database, since the PostgreSQL driver
/// takes no query without one; the others fall back to their default.
async fn current_namespace(
    connection: &dyn blanco_core::Connection,
    connection_id: i64,
    configured_database: Option<&str>,
    query: &str,
) -> anyhow::Result<Option<NamespaceTarget>> {
    let result = connection
        .execute_query(query, configured_database, None)
        .await
        .context("Failed to read the current database and schema")?;
    let mut columns = result
        .rows
        .into_iter()
        .next()
        .unwrap_or_default()
        .into_iter();
    let Some(database_name) = columns.next().flatten().filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    let schema_name = columns.next().flatten().filter(|name| !name.is_empty());
    Ok(Some(NamespaceTarget {
        connection_id,
        database_name,
        schema_name,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn database(name: &str) -> Database {
        Database {
            name: name.to_string(),
            schemas: Vec::new(),
            is_expanded: false,
            size_bytes: None,
            relative_size: None,
            is_template: false,
        }
    }

    fn schema(name: &str) -> DatabaseSchema {
        DatabaseSchema {
            name: name.to_string(),
            tables: Vec::new(),
            is_expanded: false,
        }
    }

    fn metadata(supports_schemas: bool) -> DatabaseMetadata {
        DatabaseMetadata {
            _connection_id: Some(1),
            databases: Vec::new(),
            schemas: Vec::new(),
            supports_schemas,
            size_bytes: None,
            keys_truncated: false,
        }
    }

    #[test]
    fn database_sizes_are_relative_to_the_largest_database() {
        let mut metadata = metadata(true);
        metadata.databases = vec![database("big"), database("small"), database("locked")];
        let sizes = HashMap::from([("big".to_string(), 400), ("small".to_string(), 100)]);

        metadata.apply_database_sizes(&sizes);

        let sizes: Vec<(Option<u64>, Option<f32>)> = metadata
            .databases
            .iter()
            .map(|database| (database.size_bytes, database.relative_size))
            .collect();
        assert_eq!(
            sizes,
            vec![
                (Some(400), Some(1.0)),
                (Some(100), Some(0.25)),
                (None, None)
            ]
        );
        assert_eq!(metadata.size_bytes, None);
    }

    #[test]
    fn a_backend_without_database_nodes_totals_its_schemas_on_the_connection() {
        let mut metadata = metadata(false);
        metadata.schemas = vec![schema("main"), schema("other")];
        let sizes = HashMap::from([
            ("main".to_string(), 300),
            ("other".to_string(), 200),
            ("unlisted".to_string(), 1000),
        ]);

        metadata.apply_database_sizes(&sizes);
        assert_eq!(metadata.size_bytes, Some(500));

        metadata.apply_database_sizes(&HashMap::new());
        assert_eq!(metadata.size_bytes, None);
    }
}
