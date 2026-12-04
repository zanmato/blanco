//! The tables and views of every saved connection, kept in the app database
//! and in memory, which the command palette searches by name across
//! connections and databases. Searching never asks a server: the index holds
//! what the sidebar listed and what indexing a connection found, however old
//! that is. Indexing runs after the sidebar connects, at most daily, on short
//! lived read only connections of its own, unless the user turned it off.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use app_database::{AppDatabase, IndexedObject, IndexedSchema};
use blanco_core::{Connection, Dialect, EntityType};
use database::{DatabaseService, DatabaseType};
use futures::StreamExt as _;
use gpui::{App, BorrowAppContext as _, Global};

use crate::app_settings::AppSettings;
use crate::result_ext::ResultExt as _;
use crate::status_bar::{ActivityReporter, ActivityResult};

/// How old a connection's index may get before connecting indexes it again.
const REINDEX_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// The most results a search returns.
const SEARCH_LIMIT: usize = 200;

struct Entry {
    object: IndexedObject,
    lowercase_name: String,
}

impl Entry {
    fn new(object: IndexedObject) -> Self {
        Self {
            lowercase_name: object.name.to_lowercase(),
            object,
        }
    }

    fn is_in(&self, connection_id: i64, database_name: &str) -> bool {
        self.object.connection_id == connection_id && self.object.database_name == database_name
    }
}

/// A connection to index, as the sidebar knows it.
#[derive(Clone, Debug)]
pub(crate) struct IndexTarget {
    pub connection_id: i64,
    pub connection_name: String,
    pub db_type: DatabaseType,
    /// The only database to index, when the connection is restricted to it.
    pub pinned_database: Option<String>,
}

impl IndexTarget {
    pub(crate) fn from_connection(connection: &app_database::ConnectionData) -> Option<Self> {
        Some(Self {
            connection_id: connection.id?,
            connection_name: connection.name.clone(),
            db_type: connection.db_type,
            pinned_database: connection.pinned_database().map(str::to_string),
        })
    }
}

/// What indexing a connection reports back to the foreground.
enum IndexEvent {
    Database {
        database_name: String,
        schemas: Vec<IndexedSchema>,
        seen_at: i64,
    },
    Finished {
        databases: Vec<String>,
        failures: Vec<String>,
        indexed_at: i64,
    },
    Failed(String),
}

#[derive(Default)]
pub(crate) struct ObjectIndex {
    entries: Vec<Entry>,
    /// When each connection was last indexed whole, in seconds since the epoch.
    indexed_at: HashMap<i64, i64>,
    indexing: HashSet<i64>,
    loaded: bool,
    /// Connections that came due before the index was read from disk.
    due_before_load: Vec<IndexTarget>,
}

impl Global for ObjectIndex {}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl ObjectIndex {
    /// Install the global and read the stored index in the background.
    pub(crate) fn init(cx: &mut App) {
        cx.set_global(Self::default());
        let Some(database) = cx.try_global::<AppDatabase>().cloned() else {
            return;
        };
        cx.spawn(async move |cx| {
            let loaded = async {
                let objects = database.load_indexed_objects().await?;
                let times = database.load_connection_index_times().await?;
                anyhow::Ok((objects, times))
            }
            .await;
            cx.update(|cx| {
                let due = cx.update_global::<Self, _>(|index, _| {
                    match loaded {
                        Ok((objects, times)) => {
                            // Listings recorded while the index was read
                            // are newer than what it read.
                            let recorded: Vec<Entry> = std::mem::take(&mut index.entries);
                            let stored: Vec<Entry> = objects
                                .into_iter()
                                .filter(|object| {
                                    !recorded.iter().any(|entry| {
                                        entry.is_in(object.connection_id, &object.database_name)
                                            && entry.object.schema_name == object.schema_name
                                    })
                                })
                                .map(Entry::new)
                                .collect();
                            index.entries = stored.into_iter().chain(recorded).collect();
                            index.indexed_at.extend(times);
                        }
                        Err(error) => {
                            tracing::error!("Failed to read the search index: {error:#}");
                        }
                    }
                    index.loaded = true;
                    std::mem::take(&mut index.due_before_load)
                });
                for target in due {
                    Self::index_if_due(target, cx);
                }
            });
        })
        .detach();
    }

    fn update(cx: &mut App, update: impl FnOnce(&mut Self)) -> bool {
        if cx.try_global::<Self>().is_none() {
            return false;
        }
        cx.update_global::<Self, _>(|index, _| update(index));
        true
    }

    /// Store the tables and views a listing found in one schema, in place of
    /// what the index held for it. `schema_name` is `None` on backends
    /// without schemas, where `database_name` is what the sidebar lists.
    pub(crate) fn record_schema(
        connection_id: i64,
        database_name: String,
        schema_name: Option<String>,
        objects: Vec<(String, EntityType)>,
        cx: &mut App,
    ) {
        if connection_id < 0 {
            return;
        }
        let seen_at = now();
        let schema = IndexedSchema {
            schema_name,
            objects,
        };
        let recorded = Self::update(cx, |index| {
            index.entries.retain(|entry| {
                !(entry.is_in(connection_id, &database_name)
                    && entry.object.schema_name == schema.schema_name)
            });
            index.entries.extend(entries(
                connection_id,
                &database_name,
                std::slice::from_ref(&schema),
                seen_at,
            ));
        });
        if !recorded {
            return;
        }
        let Some(database) = cx.try_global::<AppDatabase>().cloned() else {
            return;
        };
        cx.spawn(async move |_| {
            database
                .replace_indexed_schema(connection_id, &database_name, schema, seen_at)
                .await
                .context("storing a listing in the search index")
                .log_err();
        })
        .detach();
    }

    fn apply_database(
        connection_id: i64,
        database_name: String,
        schemas: Vec<IndexedSchema>,
        seen_at: i64,
        cx: &mut App,
    ) {
        Self::update(cx, |index| {
            index
                .entries
                .retain(|entry| !entry.is_in(connection_id, &database_name));
            index
                .entries
                .extend(entries(connection_id, &database_name, &schemas, seen_at));
        });
        let Some(database) = cx.try_global::<AppDatabase>().cloned() else {
            return;
        };
        cx.spawn(async move |_| {
            database
                .replace_indexed_database(connection_id, &database_name, schemas, seen_at)
                .await
                .context("storing a database in the search index")
                .log_err();
        })
        .detach();
    }

    fn finish(connection_id: i64, databases: Vec<String>, indexed_at: i64, cx: &mut App) {
        Self::update(cx, |index| {
            index.entries.retain(|entry| {
                entry.object.connection_id != connection_id
                    || databases.contains(&entry.object.database_name)
            });
            index.indexed_at.insert(connection_id, indexed_at);
        });
        let Some(database) = cx.try_global::<AppDatabase>().cloned() else {
            return;
        };
        cx.spawn(async move |_| {
            database
                .finish_connection_index(connection_id, databases, indexed_at)
                .await
                .context("finishing a connection's search index")
                .log_err();
        })
        .detach();
    }

    /// Forget a connection's index when an edit may point it at another
    /// server or database, and keep it for one that renames it or changes
    /// how it signs in.
    pub(crate) fn forget_if_retargeted(
        before: &app_database::ConnectionData,
        after: &app_database::ConnectionData,
        cx: &mut App,
    ) {
        let target = |connection: &app_database::ConnectionData| {
            (
                connection.db_type,
                connection.host.clone(),
                connection.port,
                connection.database_name.clone(),
                connection.database_path.clone(),
                connection.ssh_host.clone(),
                connection.ssh_port,
                connection.ssh_jump_hosts.clone(),
                connection.only_configured_database,
            )
        };
        if let Some(connection_id) = after.id
            && target(before) != target(after)
        {
            Self::forget_connection(connection_id, cx);
        }
    }

    /// Forget a connection's index, when it may now reach another server.
    pub(crate) fn forget_connection(connection_id: i64, cx: &mut App) {
        if connection_id < 0 {
            return;
        }
        Self::update(cx, |index| {
            index
                .entries
                .retain(|entry| entry.object.connection_id != connection_id);
            index.indexed_at.remove(&connection_id);
        });
        let Some(database) = cx.try_global::<AppDatabase>().cloned() else {
            return;
        };
        cx.spawn(async move |_| {
            database
                .clear_connection_index(connection_id)
                .await
                .context("clearing a connection's search index")
                .log_err();
        })
        .detach();
    }

    /// Index `target` when indexing is on and its index is missing or older
    /// than a day. Called once the sidebar has connected.
    pub(crate) fn index_if_due(target: IndexTarget, cx: &mut App) {
        if target.connection_id < 0
            || !target.db_type.supports_sql()
            || !AppSettings::global(cx).settings.database.index_for_search
            || cx.try_global::<Self>().is_none()
        {
            return;
        }
        let index = cx.global::<Self>();
        if !index.loaded {
            cx.update_global::<Self, _>(|index, _| index.due_before_load.push(target));
            return;
        }
        let fresh = index
            .indexed_at
            .get(&target.connection_id)
            .is_some_and(|indexed_at| {
                now().saturating_sub(*indexed_at) < REINDEX_AFTER.as_secs() as i64
            });
        if fresh {
            return;
        }
        Self::index_connection(target, cx);
    }

    pub(crate) fn is_indexing(connection_id: i64, cx: &App) -> bool {
        cx.try_global::<Self>()
            .is_some_and(|index| index.indexing.contains(&connection_id))
    }

    /// List every table and view of `target` in the background, one database
    /// at a time, on short lived read only connections.
    pub(crate) fn index_connection(target: IndexTarget, cx: &mut App) {
        if target.connection_id < 0
            || !target.db_type.supports_sql()
            || Self::is_indexing(target.connection_id, cx)
        {
            return;
        }
        let started = Self::update(cx, |index| {
            index.indexing.insert(target.connection_id);
        });
        if !started {
            return;
        }
        let service = DatabaseService::global(cx).clone();
        let timeout = AppSettings::global(cx).settings.database.query_timeout();
        let activity = ActivityReporter::global(cx).begin(t!(
            "palette.index.indexing",
            connection = target.connection_name
        ));
        let (sender, mut receiver) = futures::channel::mpsc::unbounded();
        // Detached: the crawl closes its connections whatever the window does.
        gpui_tokio::Tokio::handle(cx).spawn({
            let target = target.clone();
            async move {
                let outcome = crawl(&service, &target, timeout, &sender).await;
                let event = match outcome {
                    Ok((databases, failures)) => IndexEvent::Finished {
                        databases,
                        failures,
                        indexed_at: now(),
                    },
                    Err(error) => IndexEvent::Failed(format!("{error:#}")),
                };
                if sender.unbounded_send(event).is_err() {
                    tracing::debug!("The search index went away before indexing finished");
                }
            }
        });
        let connection_id = target.connection_id;
        let connection_name = target.connection_name;
        cx.spawn(async move |cx| {
            let mut result = None;
            while let Some(event) = receiver.next().await {
                match event {
                    IndexEvent::Database {
                        database_name,
                        schemas,
                        seen_at,
                    } => {
                        cx.update(|cx| {
                            Self::apply_database(connection_id, database_name, schemas, seen_at, cx)
                        });
                    }
                    IndexEvent::Finished {
                        databases,
                        failures,
                        indexed_at,
                    } => {
                        cx.update(|cx| Self::finish(connection_id, databases, indexed_at, cx));
                        result = Some(if failures.is_empty() {
                            ActivityResult::Ok(
                                t!("palette.index.indexed", connection = connection_name).into(),
                            )
                        } else {
                            ActivityResult::Err(
                                t!(
                                    "palette.index.partly_indexed",
                                    connection = connection_name,
                                    databases = failures.join(", ")
                                )
                                .into(),
                            )
                        });
                    }
                    IndexEvent::Failed(message) => {
                        tracing::warn!("Indexing {connection_name} failed: {message}");
                        result = Some(ActivityResult::Err(
                            t!(
                                "palette.index.failed",
                                connection = connection_name,
                                error = message
                            )
                            .into(),
                        ));
                    }
                }
            }
            cx.update(|cx| {
                Self::update(cx, |index| {
                    index.indexing.remove(&connection_id);
                });
            });
            match result {
                Some(result) => activity.finish(result),
                None => drop(activity),
            }
        })
        .detach();
    }

    /// The tables and views whose names match `query`, best first, among
    /// connections `include` accepts. A query such as `shop.public.prod`
    /// narrows to a database or schema: the parts before the last `.` must
    /// name consecutive levels of the object's path.
    pub(crate) fn search(&self, query: &str, include: impl Fn(i64) -> bool) -> Vec<IndexedObject> {
        let query = query.trim().to_lowercase();
        let (path, name) = match query.rsplit_once('.') {
            Some((path, name)) => (
                path.split('.')
                    .filter(|segment| !segment.is_empty())
                    .collect::<Vec<_>>(),
                name,
            ),
            None => (Vec::new(), query.as_str()),
        };
        if path.is_empty() && name.is_empty() {
            return Vec::new();
        }
        let name_chars: Vec<char> = name.chars().collect();
        let mut matches: Vec<(&Entry, i64)> = self
            .entries
            .iter()
            .filter(|entry| include(entry.object.connection_id))
            .filter(|entry| path_matches(&entry.object, &path))
            .filter_map(|entry| {
                let mut score =
                    crate::command_palette::fuzzy_score(&entry.lowercase_name, &name_chars)?;
                if !name.is_empty() {
                    if entry.lowercase_name == name {
                        score += 1000;
                    } else if entry.lowercase_name.starts_with(name) {
                        score += 500;
                    }
                }
                Some((entry, score))
            })
            .collect();
        matches.sort_by(|(left, left_score), (right, right_score)| {
            right_score
                .cmp(left_score)
                .then_with(|| left.object.name.len().cmp(&right.object.name.len()))
                .then_with(|| left.object.name.cmp(&right.object.name))
                .then_with(|| left.object.connection_id.cmp(&right.object.connection_id))
                .then_with(|| left.object.database_name.cmp(&right.object.database_name))
                .then_with(|| left.object.schema_name.cmp(&right.object.schema_name))
        });
        matches
            .into_iter()
            .take(SEARCH_LIMIT)
            .map(|(entry, _)| entry.object.clone())
            .collect()
    }

    /// Whether anything is indexed for the connections `include` accepts.
    pub(crate) fn is_empty(&self, include: impl Fn(i64) -> bool) -> bool {
        !self
            .entries
            .iter()
            .any(|entry| include(entry.object.connection_id))
    }
}

fn entries(
    connection_id: i64,
    database_name: &str,
    schemas: &[IndexedSchema],
    seen_at: i64,
) -> impl Iterator<Item = Entry> {
    let objects: Vec<IndexedObject> = schemas
        .iter()
        .flat_map(|schema| {
            schema.objects.iter().map(|(name, kind)| IndexedObject {
                connection_id,
                database_name: database_name.to_string(),
                schema_name: schema.schema_name.clone(),
                name: name.clone(),
                kind: *kind,
                seen_at,
            })
        })
        .collect();
    objects.into_iter().map(Entry::new)
}

fn path_matches(object: &IndexedObject, path: &[&str]) -> bool {
    if path.is_empty() {
        return true;
    }
    let levels: Vec<String> = std::iter::once(object.database_name.to_lowercase())
        .chain(
            object
                .schema_name
                .iter()
                .map(|schema| schema.to_lowercase()),
        )
        .collect();
    levels
        .windows(path.len())
        .any(|window| window.iter().zip(path).all(|(level, part)| level == part))
}

async fn bounded<T>(
    timeout: Option<Duration>,
    future: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    match timeout {
        Some(timeout) => tokio::time::timeout(timeout, future)
            .await
            .map_err(|_| anyhow::anyhow!("timed out after {} seconds", timeout.as_secs()))?,
        None => future.await,
    }
}

/// The user schemas of the database `connection` is on, with their tables
/// and views.
async fn list_schemas(
    connection: &dyn Connection,
    dialect: Dialect,
    timeout: Option<Duration>,
) -> anyhow::Result<Vec<IndexedSchema>> {
    let schema_names = bounded(timeout, connection.get_schemas()).await?;
    let mut schemas = Vec::new();
    for schema_name in schema_names {
        if dialect.is_system_schema(&schema_name) {
            continue;
        }
        let objects = bounded(
            timeout,
            connection.get_queryable_entities(Some(&schema_name)),
        )
        .await?
        .into_iter()
        .map(|entity| (entity.name, entity.entity_type))
        .collect();
        schemas.push(IndexedSchema {
            schema_name: Some(schema_name),
            objects,
        });
    }
    Ok(schemas)
}

/// Walk every database of `target`, sending each as it is listed. Returns
/// the databases listed or tried, and the names of those that failed, whose
/// earlier index stays.
async fn crawl(
    service: &DatabaseService,
    target: &IndexTarget,
    timeout: Option<Duration>,
    sender: &futures::channel::mpsc::UnboundedSender<IndexEvent>,
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let dialect = target.db_type.dialect();
    let send = |database_name: String, schemas: Vec<IndexedSchema>| {
        let event = IndexEvent::Database {
            database_name,
            schemas,
            seen_at: now(),
        };
        if sender.unbounded_send(event).is_err() {
            tracing::debug!("The search index went away while indexing");
        }
    };

    let root = service
        .open_short_lived_read_connection(target.connection_id, None)
        .await?;
    let connection: Arc<dyn Connection> = root.connection.clone();
    let listing = async {
        if connection.supports_schemas() {
            let databases = match &target.pinned_database {
                Some(database) => vec![database.clone()],
                None => bounded(timeout, connection.list_databases())
                    .await?
                    .into_iter()
                    .filter(|database| !database.is_template)
                    .map(|database| database.name)
                    .collect(),
            };
            return anyhow::Ok(Listing::Databases(databases));
        }
        // Without schemas, the sidebar's top level (MySQL's databases,
        // SQLite's main) is what a table's context names as its database,
        // and one connection reads them all.
        let mut databases = Vec::new();
        let mut failures = Vec::new();
        for schema_name in bounded(timeout, connection.get_schemas()).await? {
            if dialect.is_system_schema(&schema_name) {
                continue;
            }
            match bounded(
                timeout,
                connection.get_queryable_entities(Some(&schema_name)),
            )
            .await
            {
                Ok(objects) => send(
                    schema_name.clone(),
                    vec![IndexedSchema {
                        schema_name: None,
                        objects: objects
                            .into_iter()
                            .map(|entity| (entity.name, entity.entity_type))
                            .collect(),
                    }],
                ),
                Err(error) => {
                    tracing::warn!("Could not index {schema_name}: {error:#}");
                    failures.push(schema_name.clone());
                }
            }
            databases.push(schema_name);
        }
        anyhow::Ok(Listing::Done {
            databases,
            failures,
        })
    }
    .await;
    drop(connection);
    service.close_short_lived_connection(root).await;
    let databases = match listing? {
        Listing::Done {
            databases,
            failures,
        } => return Ok((databases, failures)),
        Listing::Databases(databases) => databases,
    };

    // A server with schemas is read one database at a time, since a
    // PostgreSQL connection reaches only the database it opened.
    let mut failures = Vec::new();
    for database_name in &databases {
        let schemas = async {
            let connection = service
                .open_short_lived_read_connection(target.connection_id, Some(database_name))
                .await?;
            let schemas = list_schemas(connection.connection.as_ref(), dialect, timeout).await;
            service.close_short_lived_connection(connection).await;
            schemas
        }
        .await;
        match schemas {
            Ok(schemas) => send(database_name.clone(), schemas),
            Err(error) => {
                tracing::warn!("Could not index {database_name}: {error:#}");
                failures.push(database_name.clone());
            }
        }
    }
    Ok((databases, failures))
}

enum Listing {
    /// The databases still to read, each on a connection of its own.
    Databases(Vec<String>),
    /// Everything was read on the first connection.
    Done {
        databases: Vec<String>,
        failures: Vec<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(objects: &[(i64, &str, Option<&str>, &str)]) -> ObjectIndex {
        ObjectIndex {
            entries: objects
                .iter()
                .map(|(connection_id, database, schema, name)| {
                    Entry::new(IndexedObject {
                        connection_id: *connection_id,
                        database_name: database.to_string(),
                        schema_name: schema.map(str::to_string),
                        name: name.to_string(),
                        kind: EntityType::Table,
                        seen_at: 0,
                    })
                })
                .collect(),
            loaded: true,
            ..ObjectIndex::default()
        }
    }

    fn names(results: Vec<IndexedObject>) -> Vec<String> {
        results
            .into_iter()
            .map(|object| match object.schema_name {
                Some(schema) => format!("{}.{schema}.{}", object.database_name, object.name),
                None => format!("{}.{}", object.database_name, object.name),
            })
            .collect()
    }

    #[test]
    fn exact_and_prefix_matches_come_before_scattered_ones() {
        let index = index(&[
            (1, "shop", Some("public"), "reviews_of_products"),
            (1, "shop", Some("public"), "product_reviews"),
            (1, "shop", Some("public"), "products"),
            (1, "shop", Some("public"), "orders"),
        ]);
        assert_eq!(
            names(index.search("products", |_| true)),
            vec![
                "shop.public.products",
                "shop.public.reviews_of_products",
                "shop.public.product_reviews",
            ],
            "the whole word inside a name beats its letters spread out"
        );
        assert_eq!(
            names(index.search("PROD", |_| true)),
            vec![
                "shop.public.products",
                "shop.public.product_reviews",
                "shop.public.reviews_of_products",
            ],
            "case is ignored"
        );
    }

    #[test]
    fn leading_parts_narrow_to_a_database_or_schema() {
        let index = index(&[
            (1, "shop", Some("public"), "orders"),
            (1, "shop", Some("sales"), "orders"),
            (1, "archive", Some("public"), "orders"),
            (2, "crm", None, "orders"),
        ]);
        assert_eq!(
            names(index.search("shop.ord", |_| true)),
            vec!["shop.public.orders", "shop.sales.orders"]
        );
        assert_eq!(
            names(index.search("sales.", |_| true)),
            vec!["shop.sales.orders"],
            "a schema alone narrows, and an empty name lists it"
        );
        assert_eq!(
            names(index.search("shop.public.orders", |_| true)),
            vec!["shop.public.orders"]
        );
        assert_eq!(
            names(index.search("crm.orders", |_| true)),
            vec!["crm.orders"]
        );
        assert!(index.search("public.shop.orders", |_| true).is_empty());
    }

    #[test]
    fn only_included_connections_are_searched() {
        let index = index(&[
            (1, "shop", Some("public"), "orders"),
            (2, "shop", Some("public"), "orders"),
        ]);
        let results = index.search("orders", |connection_id| connection_id == 2);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].connection_id, 2);
        assert!(index.search("  ", |_| true).is_empty());
    }
}
