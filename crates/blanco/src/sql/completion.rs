mod cache;
mod context;
mod enum_values;
mod fetch;
mod keywords;

use blanco_core::{ColumnInfo, DatabaseType, Dialect, FunctionSignatureInfo, QueryableEntity};
pub use cache::{CacheEntry, MetadataCache};
pub use context::{generate_table_abbreviation, resolve_table_alias};
pub use fetch::{
    fetch_columns, fetch_function_signatures, fetch_queryable_entities, fetch_schemas,
};

use crate::sql::functions;

use cache::columns_key;

use sql_parser::statement_parser::{
    self, CompletionContext as TsCompletionContext, DerivedRelation, SqlClause, TableAlias,
    ident_eq,
};

use anyhow::Result;
use database::DatabaseServiceTrait;
use futures::FutureExt as _;
use futures::future::Shared;
use gpui::{App, AppContext as _, BackgroundExecutor, Pixels, Task, Window, px};
use gpui_component::input::{CompletionProvider, Rope, RopeExt};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionItemLabelDetails,
    CompletionResponse, CompletionTextEdit, InsertTextFormat, Range, TextEdit,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const CACHE_TTL_SECONDS: u64 = 300; // 5 minutes cache TTL

/// Widest the completion menu grows. The default fits short identifiers but
/// cuts off long table and column names together with their type.
pub const COMPLETION_MENU_MAX_WIDTH: Pixels = px(480.);

/// Labels longer than this are shortened in the middle, so both the prefix
/// being typed and the distinguishing end of a long name stay visible.
const MAX_LABEL_CHARS: usize = 48;

/// Default schema used when a tab has no explicit schema, keyed by backend:
/// PostgreSQL uses `public`, SQL Server uses `dbo`, and the schema-less backends
/// (MySQL, SQLite, ClickHouse) fall back to the database name since their
/// "schema" is effectively the database.
fn default_schema_for(driver: DatabaseType, database_name: &str) -> String {
    driver
        .dialect()
        .default_schema()
        .map(str::to_string)
        .unwrap_or_else(|| database_name.to_string())
}

/// Reserved words, which `word.` never completes as a table name. Keywords
/// only some backends reserve, such as `SETTINGS` or `OUTPUT`, are left out
/// because they are ordinary table names elsewhere.
const RESERVED_WORDS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE", "WITH",
    "CREATE", "ALTER", "DROP", "TABLE", "INDEX", "VIEW", "JOIN", "INNER", "LEFT", "RIGHT", "CROSS",
    "OUTER", "ON", "GROUP", "BY", "ORDER", "HAVING", "LIMIT", "OFFSET", "AND", "OR", "NOT", "IN",
    "EXISTS", "BETWEEN", "LIKE", "IS", "NULL", "TRUE", "FALSE", "ASC", "DESC", "DISTINCT", "COUNT",
    "SUM", "AVG", "MIN", "MAX", "UNION", "ALL", "AS", "CASE", "WHEN", "THEN", "ELSE", "END",
];

/// A resolved table reference (schema-qualified) whose columns should be offered.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TableRef {
    schema: String,
    table: String,
}

/// A column offered for completion, with its data type when known (real table
/// columns have a type; CTE/derived-table projection columns do not) and the
/// name of the relation it comes from, as the query refers to it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ColumnCandidate {
    name: String,
    data_type: Option<String>,
    comment: Option<String>,
    source: String,
}

fn entity_type_label(entity_type: blanco_core::EntityType) -> std::borrow::Cow<'static, str> {
    match entity_type {
        blanco_core::EntityType::Table => t!("completion.entity.table"),
        blanco_core::EntityType::View => t!("completion.entity.view"),
        blanco_core::EntityType::MaterializedView => t!("completion.entity.materialized_view"),
    }
}

fn more_overloads(count: usize) -> String {
    if count == 1 {
        t!("completion.more_overloads_one").into_owned()
    } else {
        t!("completion.more_overloads_other", count = count).into_owned()
    }
}

/// A stored comment as the documentation shown beside a completion item.
fn comment_documentation(comment: Option<&str>) -> Option<lsp_types::Documentation> {
    comment.filter(|c| !c.is_empty()).map(|comment| {
        lsp_types::Documentation::MarkupContent(lsp_types::MarkupContent {
            kind: lsp_types::MarkupKind::Markdown,
            value: comment.to_string(),
        })
    })
}

/// What a completion item offers. Items are listed in this order, so where a
/// name is expected the names of the query and the current schema come before
/// other schemas, functions and keywords.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ItemGroup {
    /// The labels of the enum column a value is typed for.
    EnumLabel,
    /// Snippets whose trigger word is being typed.
    Snippet,
    /// Keywords the cursor's place in the statement calls for, such as
    /// `INTO` after `INSERT`.
    ExpectedKeyword,
    JoinCondition,
    Column,
    /// CTEs and the tables of the current schema.
    Relation,
    /// Other schemas, whose tables are one `.` away.
    Schema,
    Function,
    Keyword,
}

/// A relation of the query whose columns can be completed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ColumnSource {
    /// The name the query refers to the relation by: its alias, else its
    /// table or CTE name. Shown beside each column and used to qualify a
    /// column that more than one relation has.
    qualifier: String,
    columns: SourceColumns,
}

/// Where a relation's columns are found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SourceColumns {
    /// Columns fetched (and cached) from a real database table.
    Table(TableRef),
    /// Columns known statically from a CTE or derived-table (subquery)
    /// projection, so no database lookup is needed.
    Static(Vec<String>),
}

impl ColumnSource {
    fn table(qualifier: &str, schema: String, table: String) -> Self {
        Self {
            qualifier: qualifier.to_string(),
            columns: SourceColumns::Table(TableRef { schema, table }),
        }
    }

    fn listed(qualifier: &str, columns: Vec<String>) -> Self {
        Self {
            qualifier: qualifier.to_string(),
            columns: SourceColumns::Static(columns),
        }
    }
}

/// What the completion request resolves to once the SQL context has been
/// analysed. Computed by [`plan_completion`], which is pure so the routing
/// rules can be tested without a database.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CompletionPlan {
    /// Show the union of columns from one or more sources. A single entry is the
    /// dot-notation / single-relation case; multiple entries cover columns from
    /// all relations in scope (e.g. every table in a JOIN).
    Columns { sources: Vec<ColumnSource> },
    /// Show the tables of `schema` (drilling into `schema.` in a FROM/JOIN).
    SchemaTables { schema: String },
    /// Show the current schema's tables plus the other schema names.
    TablesAndSchemas,
    /// Show SQL keywords.
    Keywords,
    /// Nothing to complete.
    Nothing,
}

/// One piece of metadata the provider caches and fetches as a unit.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum MetadataKey {
    Schemas,
    Tables { schema: String },
    Columns { schema: String, table: String },
    Functions { schema: String },
}

impl std::fmt::Display for MetadataKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MetadataKey::Schemas => write!(formatter, "schemas"),
            MetadataKey::Tables { schema } => write!(formatter, "tables of {schema}"),
            MetadataKey::Columns { schema, table } => {
                write!(formatter, "columns of {schema}.{table}")
            }
            MetadataKey::Functions { schema } => write!(formatter, "functions of {schema}"),
        }
    }
}

/// A running metadata fetch. Every request that needs the same metadata awaits
/// the same fetch, and the provider keeps it alive when those requests go away.
type SharedFetch = Shared<Task<Result<(), Arc<anyhow::Error>>>>;

/// SQL Completion Provider that implements gpui-component's CompletionProvider trait
#[derive(Clone)]
pub struct SqlCompletionProvider {
    pub connection_id: i64,
    pub database_name: String,
    /// The schema the tab is connected to ("current schema"). Tables here are
    /// offered unqualified; other schemas appear as drill-in namespaces.
    pub current_schema: String,
    /// The connection's backend, which selects the built-in function catalog.
    pub driver: DatabaseType,
    db_service: Arc<dyn DatabaseServiceTrait>,
    cache: Arc<Mutex<MetadataCache>>,
    /// Fetches that have not finished yet. The editor drops a completion
    /// request as soon as the next keystroke replaces it, so a fetch owned by
    /// the request would restart on every key and never finish on a connection
    /// slower than the typing. Owned here, it runs to completion and fills the
    /// cache for the requests that follow.
    in_flight: Arc<Mutex<HashMap<MetadataKey, SharedFetch>>>,
    executor: BackgroundExecutor,
    /// Upper bound for one metadata fetch, `None` for unlimited. Without it a
    /// fetch that hangs on a dead connection would stay in flight forever and
    /// block every later request for the same metadata.
    fetch_timeout: Option<Duration>,
}

impl SqlCompletionProvider {
    pub fn new(
        connection_id: i64,
        database_name: String,
        schema_name: Option<String>,
        driver: DatabaseType,
        db_service: Arc<dyn DatabaseServiceTrait>,
        executor: BackgroundExecutor,
    ) -> Self {
        let current_schema = schema_name
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_schema_for(driver, &database_name));
        Self {
            connection_id,
            database_name,
            current_schema,
            driver,
            db_service,
            cache: Arc::new(Mutex::new(MetadataCache::new())),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            executor,
            fetch_timeout: None,
        }
    }

    /// The same provider (sharing its cache and running fetches) with the
    /// timeout applied to fetches it starts from now on. Callers pass the
    /// user's query timeout, read where an `App` is at hand.
    pub fn with_fetch_timeout(&self, fetch_timeout: Option<Duration>) -> Self {
        Self {
            fetch_timeout,
            ..self.clone()
        }
    }

    /// Read a cache entry without waiting. An expired entry is still returned,
    /// with a refresh started behind it, so suggestions do not go blank for the
    /// length of a round trip every time the TTL runs out.
    fn lookup<T>(
        &self,
        key: MetadataKey,
        entry: impl FnOnce(&MetadataCache) -> Option<&CacheEntry<T>>,
    ) -> Option<Arc<T>> {
        let (data, expired) = {
            let cache = self.cache.lock().ok()?;
            let entry = entry(&cache)?;
            (Arc::clone(&entry.data), entry.is_expired(CACHE_TTL_SECONDS))
        };
        if expired {
            // Not awaited: `in_flight` keeps the refresh running.
            drop(self.start_fetch(key));
        }
        Some(data)
    }

    /// Join the running fetch for `key`, starting one when there is none.
    fn start_fetch(&self, key: MetadataKey) -> SharedFetch {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(fetch) = in_flight.get(&key) {
            return fetch.clone();
        }

        let fetch = self
            .executor
            .spawn({
                let provider = self.clone();
                let key = key.clone();
                async move {
                    let result = provider.fetch_into_cache(&key).await.map_err(Arc::new);
                    if let Err(error) = &result {
                        tracing::warn!("Failed to load {key} for completion: {error:#}");
                    }
                    provider
                        .in_flight
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&key);
                    result
                }
            })
            .shared();
        in_flight.insert(key, fetch.clone());
        fetch
    }

    /// Wait for `key` to be fetched and cached.
    async fn load(&self, key: MetadataKey) -> Result<()> {
        self.start_fetch(key)
            .await
            .map_err(|error| anyhow::anyhow!("{error:#}"))
    }

    async fn fetch_into_cache(&self, key: &MetadataKey) -> Result<()> {
        let fetch = self.fetch_and_store(key);
        match self.fetch_timeout {
            Some(timeout) => {
                let deadline = async {
                    self.executor.timer(timeout).await;
                    Err(anyhow::anyhow!(
                        "loading {key} exceeded the configured {}s query timeout",
                        timeout.as_secs()
                    ))
                };
                smol::future::or(fetch, deadline).await
            }
            None => fetch.await,
        }
    }

    async fn fetch_and_store(&self, key: &MetadataKey) -> Result<()> {
        let db_service = &*self.db_service;
        let generation = self.cache_generation();
        match key {
            MetadataKey::Schemas => {
                let (schemas, supports) =
                    fetch_schemas(db_service, self.connection_id, &self.database_name).await?;
                self.store(generation, |cache| {
                    cache.supports_schemas = Some(supports);
                    cache.schemas = Some(CacheEntry::new(schemas));
                });
            }
            MetadataKey::Tables { schema } => {
                let entities = fetch_queryable_entities(
                    db_service,
                    self.connection_id,
                    &self.database_name,
                    Some(schema),
                )
                .await?;
                self.store(generation, |cache| {
                    cache
                        .tables_by_schema
                        .insert(schema.clone(), CacheEntry::new(entities));
                });
            }
            MetadataKey::Columns { schema, table } => {
                let columns = fetch_columns(
                    db_service,
                    self.connection_id,
                    table,
                    &self.database_name,
                    Some(schema),
                )
                .await?;
                self.store(generation, |cache| {
                    cache
                        .columns
                        .insert(columns_key(schema, table), CacheEntry::new(columns));
                });
            }
            MetadataKey::Functions { schema } => {
                let functions = fetch_function_signatures(
                    db_service,
                    self.connection_id,
                    &self.database_name,
                    Some(schema),
                )
                .await?;
                self.store(generation, |cache| {
                    cache
                        .functions_by_schema
                        .insert(schema.clone(), CacheEntry::new(functions));
                });
            }
        }
        Ok(())
    }

    fn cache_generation(&self) -> u64 {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .generation
    }

    /// Write a fetched result, unless the cache was invalidated while the
    /// fetch ran: what it read may predate the DDL that invalidated it.
    fn store(&self, generation: u64, write: impl FnOnce(&mut MetadataCache)) {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.generation == generation {
            write(&mut cache);
        }
    }

    /// Return cached (schemas, supports_schemas) if there is an entry. No waiting.
    pub fn try_get_cached_schemas(&self) -> Option<(Arc<Vec<String>>, bool)> {
        let supports = self.cache.lock().ok()?.supports_schemas?;
        let schemas = self.lookup(MetadataKey::Schemas, |cache| cache.schemas.as_ref())?;
        Some((schemas, supports))
    }

    /// Get cached schemas or fetch them. Returns the user schemas and whether
    /// the backend supports schemas at all.
    pub async fn get_cached_schemas(&self) -> Result<(Arc<Vec<String>>, bool)> {
        if let Some(cached) = self.try_get_cached_schemas() {
            return Ok(cached);
        }
        let key = MetadataKey::Schemas;
        self.load(key.clone()).await?;
        self.try_get_cached_schemas()
            .ok_or_else(|| not_cached(&key))
    }

    /// Return cached tables for a schema if there is an entry. No waiting.
    pub fn try_get_cached_tables(&self, schema: &str) -> Option<Arc<Vec<QueryableEntity>>> {
        let key = MetadataKey::Tables {
            schema: schema.to_string(),
        };
        self.lookup(key, |cache| cache.tables_by_schema.get(schema))
    }

    /// Return cached columns for `schema.table` if there is an entry. No waiting.
    pub fn try_get_cached_columns(
        &self,
        schema: &str,
        table: &str,
    ) -> Option<Arc<Vec<ColumnInfo>>> {
        let key = MetadataKey::Columns {
            schema: schema.to_string(),
            table: table.to_string(),
        };
        self.lookup(key, |cache| cache.columns.get(&columns_key(schema, table)))
    }

    /// Get cached tables for a schema or fetch them if not cached
    pub async fn get_cached_tables(&self, schema: &str) -> Result<Arc<Vec<QueryableEntity>>> {
        if let Some(cached) = self.try_get_cached_tables(schema) {
            return Ok(cached);
        }
        let key = MetadataKey::Tables {
            schema: schema.to_string(),
        };
        self.load(key.clone()).await?;
        self.try_get_cached_tables(schema)
            .ok_or_else(|| not_cached(&key))
    }

    /// Get cached columns for `schema.table` or fetch them if not cached
    pub async fn get_cached_columns(
        &self,
        schema: &str,
        table: &str,
    ) -> Result<Arc<Vec<ColumnInfo>>> {
        if let Some(cached) = self.try_get_cached_columns(schema, table) {
            return Ok(cached);
        }
        let key = MetadataKey::Columns {
            schema: schema.to_string(),
            table: table.to_string(),
        };
        self.load(key.clone()).await?;
        self.try_get_cached_columns(schema, table)
            .ok_or_else(|| not_cached(&key))
    }

    /// Return cached user-defined functions for a schema if there is an entry.
    /// No waiting.
    pub fn try_get_cached_functions(
        &self,
        schema: &str,
    ) -> Option<Arc<Vec<FunctionSignatureInfo>>> {
        let key = MetadataKey::Functions {
            schema: schema.to_string(),
        };
        self.lookup(key, |cache| cache.functions_by_schema.get(schema))
    }

    /// Cached user-defined functions for a schema, expired or not, without
    /// starting a fetch or a refresh.
    pub fn peek_cached_functions(&self, schema: &str) -> Option<Arc<Vec<FunctionSignatureInfo>>> {
        let cache = self.cache.lock().ok()?;
        Some(Arc::clone(&cache.functions_by_schema.get(schema)?.data))
    }

    /// Get cached user-defined functions for a schema or fetch them if not
    /// cached
    pub async fn get_cached_functions(
        &self,
        schema: &str,
    ) -> Result<Arc<Vec<FunctionSignatureInfo>>> {
        if let Some(cached) = self.try_get_cached_functions(schema) {
            return Ok(cached);
        }
        let key = MetadataKey::Functions {
            schema: schema.to_string(),
        };
        self.load(key.clone()).await?;
        self.try_get_cached_functions(schema)
            .ok_or_else(|| not_cached(&key))
    }

    /// Invalidate all cached metadata (call after DDL statements)
    /// The labels of the enum column whose value the cursor is typing, and
    /// whether the value is typed inside quotes. The column is resolved as
    /// one being completed where its name ends.
    async fn enum_label_items(
        &self,
        rope: &Rope,
        text: &str,
        offset: usize,
    ) -> Option<(bool, Vec<CompletionItem>)> {
        let target = enum_values::value_target(text, offset)?;
        let column_context = statement_parser::extract_completion_context(
            self.driver.sql_grammar(),
            rope,
            target.column_end,
        )?;
        let (schemas, supports_schemas) = self
            .get_cached_schemas()
            .await
            .inspect_err(|error| tracing::warn!("Completing without schemas: {error:#}"))
            .ok()?;
        let CompletionPlan::Columns { sources } = plan_completion(
            &column_context,
            &self.current_schema,
            &schemas,
            supports_schemas,
        ) else {
            return None;
        };
        for source in sources {
            let SourceColumns::Table(table) = source.columns else {
                continue;
            };
            let Ok(columns) = self.get_cached_columns(&table.schema, &table.table).await else {
                continue;
            };
            if let Some(column) = columns
                .iter()
                .find(|column| ident_eq(&column.name, &target.column))
            {
                if column.enum_labels.is_empty() {
                    return None;
                }
                return Some((
                    target.quoted,
                    build_enum_label_items(&column.enum_labels, &target, text, offset, rope),
                ));
            }
        }
        None
    }

    pub fn invalidate_cache(&self) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.invalidate_all();
        }
        // Fetches still running read the catalog before the DDL. Their results
        // are refused by `store`; forgetting them here makes the next request
        // start a fresh one instead of joining them.
        self.in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

/// The cache was invalidated between a fetch finishing and its result being
/// read back, so there is nothing to return for this request.
fn not_cached(key: &MetadataKey) -> anyhow::Error {
    anyhow::anyhow!("{key} were invalidated while loading")
}

fn is_valid_identifier(word: &str) -> bool {
    !word.is_empty()
        && word.chars().all(|c| c.is_alphanumeric() || c == '_')
        && !word.chars().next().is_none_or(|c| c.is_ascii_digit())
}

/// A word that starts with a digit is a number being typed, never a name.
fn is_number_literal(word: &str) -> bool {
    word.starts_with(|c: char| c.is_ascii_digit())
}

pub(crate) fn is_sql_keyword(word: &str) -> bool {
    RESERVED_WORDS.contains(&word.to_uppercase().as_str())
}

/// Clauses where a table/relation name is expected.
fn is_table_clause(clause: Option<SqlClause>) -> bool {
    matches!(
        clause,
        Some(SqlClause::From)
            | Some(SqlClause::Join)
            | Some(SqlClause::Insert)
            | Some(SqlClause::Update)
    )
}

/// Clauses where a column name is expected.
fn is_column_clause(clause: Option<SqlClause>) -> bool {
    matches!(
        clause,
        Some(SqlClause::Select)
            | Some(SqlClause::Where)
            | Some(SqlClause::Set)
            | Some(SqlClause::OrderBy)
            | Some(SqlClause::GroupBy)
            | Some(SqlClause::Having)
            | Some(SqlClause::On)
    )
}

/// Split a possibly schema-qualified name into `(schema, table)`. Bare names
/// fall back to `default_schema`. `"sales.orders"` -> `("sales", "orders")`.
fn split_schema_qualified(name: &str, default_schema: &str) -> (String, String) {
    match name.split_once('.') {
        Some((schema, table)) if !schema.is_empty() && !table.is_empty() => {
            (schema.to_string(), table.to_string())
        }
        _ => (default_schema.to_string(), name.to_string()),
    }
}

/// Look up the CTE or derived table referenced by `name`, either directly
/// (`FROM cte`) or via an alias that maps to such a relation.
fn lookup_derived_relation<'a>(
    context: &'a TsCompletionContext,
    name: &str,
) -> Option<&'a DerivedRelation> {
    if let Some(relation) = context
        .derived_relations
        .iter()
        .find(|relation| ident_eq(&relation.name, name))
    {
        return Some(relation);
    }
    let resolved = resolve_table_alias(&context.table_aliases, name)?;
    context
        .derived_relations
        .iter()
        .find(|relation| ident_eq(&relation.name, &resolved))
}

/// The column sources of a CTE or derived table: the columns it names, and the
/// tables it selects `*` from. All of them are the relation's columns, so they
/// go by the name the query gives it, `qualifier`.
fn derived_sources(
    relation: &DerivedRelation,
    qualifier: &str,
    current_schema: &str,
) -> Vec<ColumnSource> {
    let mut sources = Vec::new();
    if !relation.columns.is_empty() {
        sources.push(ColumnSource::listed(qualifier, relation.columns.clone()));
    }
    for table_name in &relation.all_columns_of {
        let (schema, table) = split_schema_qualified(table_name, current_schema);
        push_unique(&mut sources, ColumnSource::table(qualifier, schema, table));
    }
    sources
}

/// Push a source unless an equal one is already present (de-dupes repeated
/// relations without disturbing order).
fn push_unique(sources: &mut Vec<ColumnSource>, source: ColumnSource) {
    if !sources.contains(&source) {
        sources.push(source);
    }
}

/// Decide what to complete from the parsed SQL context. Pure: all database
/// state (`known_schemas`, `supports_schemas`) is passed in, so the routing
/// rules are unit-testable without IO.
fn plan_completion(
    context: &TsCompletionContext,
    current_schema: &str,
    known_schemas: &[String],
    supports_schemas: bool,
) -> CompletionPlan {
    if is_number_literal(&context.current_word) {
        return CompletionPlan::Nothing;
    }

    if context.is_dot_notation {
        let Some(name) = context.dot_table_name.as_deref() else {
            return CompletionPlan::Nothing;
        };

        // A CTE or derived-table referenced by this name -> its columns.
        if let Some(relation) = lookup_derived_relation(context, name) {
            return CompletionPlan::Columns {
                sources: derived_sources(relation, name, current_schema),
            };
        }

        // An alias always refers to a table -> show its columns.
        if let Some(table) = resolve_table_alias(&context.table_aliases, name) {
            let (schema, table) = split_schema_qualified(&table, current_schema);
            return CompletionPlan::Columns {
                sources: vec![ColumnSource::table(name, schema, table)],
            };
        }

        // `schema.` in a table position drills into that schema's tables.
        if supports_schemas
            && is_table_clause(context.clause)
            && let Some(schema) = known_schemas.iter().find(|s| ident_eq(s, name))
        {
            return CompletionPlan::SchemaTables {
                schema: schema.to_string(),
            };
        }

        // Otherwise treat it as a table in the current schema -> its columns.
        if is_valid_identifier(name) && !is_sql_keyword(name) {
            return CompletionPlan::Columns {
                sources: vec![ColumnSource::table(
                    name,
                    current_schema.to_string(),
                    name.to_string(),
                )],
            };
        }

        return CompletionPlan::Nothing;
    }

    if is_column_clause(context.clause) {
        // Offer columns from every relation in scope (all FROM/JOIN relations),
        // not just the first. Real tables are fetched from the database; CTEs and
        // derived tables contribute their projection columns.
        let mut sources: Vec<ColumnSource> = Vec::new();
        let mut covered_derived: Vec<&str> = Vec::new();

        for alias in &context.table_aliases {
            // A relation aliased to a CTE/derived name uses its columns
            // (e.g. `FROM cte c` or `FROM (subquery) c`).
            if let Some(relation) = lookup_derived_relation(context, &alias.alias) {
                covered_derived.push(&relation.name);
                for source in derived_sources(relation, &alias.alias, current_schema) {
                    push_unique(&mut sources, source);
                }
                continue;
            }
            let (schema, table) = split_schema_qualified(&alias.table_name, current_schema);
            push_unique(
                &mut sources,
                ColumnSource::table(&alias.alias, schema, table),
            );
        }

        // Derived tables (`FROM (subquery) sub`) have no table name, so they
        // are not in `table_aliases`.
        for relation in &context.derived_relations {
            if !covered_derived
                .iter()
                .any(|covered| ident_eq(covered, &relation.name))
            {
                for source in derived_sources(relation, &relation.name, current_schema) {
                    push_unique(&mut sources, source);
                }
            }
        }

        // Even with no resolvable tables (e.g. `SELECT ` before a FROM), this is
        // still an expression context, so return `Columns` so functions can be
        // offered. The source list may be empty.
        return CompletionPlan::Columns { sources };
    }

    if is_table_clause(context.clause) {
        return CompletionPlan::TablesAndSchemas;
    }

    CompletionPlan::Keywords
}

/// Filter items case-insensitively by the partial word, then sort shortest first.
fn filter_and_sort(items: &[String], current_word: &str) -> Vec<String> {
    let mut filtered: Vec<String> = if current_word.is_empty() {
        items.to_vec()
    } else {
        let needle = current_word.to_lowercase();
        items
            .iter()
            .filter(|item| item.to_lowercase().starts_with(&needle))
            .cloned()
            .collect()
    };
    filtered.sort_by_key(|a| a.len());
    filtered
}

/// Column items, each showing its data type and the relation it comes from.
/// A name that several relations have is offered once per relation, and
/// inserted qualified so the statement says which one it means.
fn build_column_items(
    columns: &[ColumnCandidate],
    current_word: &str,
    range: Range,
    dialect: Dialect,
) -> Vec<CompletionItem> {
    let needle = current_word.to_lowercase();
    let mut filtered: Vec<&ColumnCandidate> = if current_word.is_empty() {
        columns.iter().collect()
    } else {
        columns
            .iter()
            .filter(|column| column.name.to_lowercase().starts_with(&needle))
            .collect()
    };
    filtered.sort_by_key(|column| column.name.len());

    filtered
        .into_iter()
        .map(|column| {
            let ambiguous = columns.iter().any(|other| {
                ident_eq(&other.name, &column.name) && !ident_eq(&other.source, &column.source)
            });
            let insert = if ambiguous {
                format!("{}.{}", dialect.path_segment(&column.source), column.name)
            } else {
                column.name.clone()
            };
            CompletionItem {
                label: column.name.clone(),
                label_details: Some(CompletionItemLabelDetails {
                    detail: None,
                    description: Some(column.source.clone()),
                }),
                kind: Some(CompletionItemKind::FIELD),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                    range,
                    insert.clone(),
                ))),
                detail: column.data_type.clone(),
                documentation: comment_documentation(column.comment.as_deref()),
                insert_text: Some(insert),
                ..Default::default()
            }
        })
        .collect()
}

/// Build table completion items. Each inserts `name <abbrev>` so the user gets
/// a ready-made alias. Limited to 20 to keep the popup snappy.
fn build_table_items(
    entities: &[QueryableEntity],
    current_word: &str,
    range: Range,
) -> Vec<CompletionItem> {
    let mut filtered: Vec<&QueryableEntity> = if current_word.is_empty() {
        entities.iter().collect()
    } else {
        let needle = current_word.to_lowercase();
        entities
            .iter()
            .filter(|e| e.name.to_lowercase().starts_with(&needle))
            .collect()
    };
    filtered.sort_by_key(|e| e.name.len());

    filtered
        .into_iter()
        .take(20)
        .map(|entity| {
            let insert_text = generate_table_abbreviation(&entity.name);
            CompletionItem {
                label: entity.name.clone(),
                kind: Some(CompletionItemKind::CLASS),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                    range,
                    insert_text.clone(),
                ))),
                detail: Some(entity_type_label(entity.entity_type).into_owned()),
                documentation: comment_documentation(entity.comment.as_deref()),
                insert_text: Some(insert_text),
                ..Default::default()
            }
        })
        .collect()
}

/// Build completion items for the CTEs the statement defines. Like tables,
/// each inserts `name <abbrev>`.
fn build_cte_items(cte_names: &[String], current_word: &str, range: Range) -> Vec<CompletionItem> {
    let detail = t!("completion.cte");
    filter_and_sort(cte_names, current_word)
        .into_iter()
        .map(|name| {
            let insert_text = generate_table_abbreviation(&name);
            CompletionItem {
                label: name,
                kind: Some(CompletionItemKind::CLASS),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                    range,
                    insert_text.clone(),
                ))),
                detail: Some(detail.to_string()),
                insert_text: Some(insert_text),
                ..Default::default()
            }
        })
        .collect()
}

/// Build schema-namespace completion items. Inserting one yields the bare
/// schema name; the user then types `.` to drill into it.
fn build_schema_items(schemas: &[String], current_word: &str, range: Range) -> Vec<CompletionItem> {
    let detail = t!("completion.schema");
    filter_and_sort(schemas, current_word)
        .into_iter()
        .map(|schema| CompletionItem {
            label: schema.clone(),
            kind: Some(CompletionItemKind::MODULE),
            text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                range,
                schema.clone(),
            ))),
            detail: Some(detail.to_string()),
            insert_text: Some(schema),
            ..Default::default()
        })
        .collect()
}

/// Completion items shown when nothing has been typed yet. The dialect catalogs
/// hold up to a couple of thousand functions, far more than a menu can show.
const UNFILTERED_FUNCTION_LIMIT: usize = 200;

/// Build completion items for the dialect's built-in functions and the
/// schema's user-defined functions whose name starts with `current_word`.
///
/// Inserts `NAME($0)` as a snippet so the parentheses are balanced and the
/// cursor lands between them, where signature help takes over. Overloads
/// collapse into one item per name.
fn build_function_items(
    driver: DatabaseType,
    user_functions: &[FunctionSignatureInfo],
    current_word: &str,
    range: Range,
) -> Vec<CompletionItem> {
    let needle = current_word.to_lowercase();
    let matches = |name: &str| name.to_lowercase().starts_with(&needle);

    let make_item =
        |name: &str, detail: String, documentation: Option<lsp_types::Documentation>| {
            let insert_text = format!("{name}($0)");
            CompletionItem {
                label: name.to_string(),
                kind: Some(CompletionItemKind::FUNCTION),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                    range,
                    insert_text.clone(),
                ))),
                detail: Some(detail),
                documentation,
                insert_text: Some(insert_text),
                insert_text_format: Some(InsertTextFormat::SNIPPET),
                ..Default::default()
            }
        };

    let mut items: Vec<CompletionItem> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    // User-defined functions rank first: they are what this schema offers
    // beyond the dialect, and they are usually what the user is looking for.
    for function in user_functions {
        if !matches(&function.name) || !seen.insert(function.name.to_lowercase()) {
            continue;
        }
        let overloads = user_functions
            .iter()
            .filter(|other| other.name.eq_ignore_ascii_case(&function.name))
            .count();
        let mut detail = format!("{}({})", function.name, function.parameters.join(", "));
        if let Some(return_type) = function.return_type.as_deref().filter(|t| !t.is_empty()) {
            detail.push_str(" -> ");
            detail.push_str(return_type);
        }
        if overloads > 1 {
            detail.push(' ');
            detail.push_str(&more_overloads(overloads - 1));
        }
        let documentation = comment_documentation(function.comment.as_deref());
        items.push(make_item(&function.name, detail, documentation));
    }

    let mut builtins: Vec<&functions::FunctionGroup> = functions::function_groups(driver)
        .iter()
        .filter(|group| matches(group.name) && !seen.contains(&group.name.to_lowercase()))
        .collect();
    if needle.is_empty() {
        builtins.sort_by_key(|group| (group.name.len(), group.name));
        builtins.truncate(UNFILTERED_FUNCTION_LIMIT);
    }
    for group in builtins {
        let Some(first) = group.overloads.first() else {
            continue;
        };
        let mut detail = first.label();
        if group.overloads.len() > 1 {
            detail.push(' ');
            detail.push_str(&more_overloads(group.overloads.len() - 1));
        }
        items.push(make_item(group.name, detail, first.lsp_documentation()));
    }
    items
}

/// A real table participating in a join, with its alias and column metadata,
/// used to derive foreign-key join conditions.
struct JoinTable<'a> {
    alias: &'a str,
    table_name: &'a str,
    columns: &'a [ColumnInfo],
}

/// Build `alias.col = other_alias.ref_col` strings for every foreign key on an
/// in-scope table that references another in-scope table.
fn build_join_conditions(tables: &[JoinTable]) -> Vec<String> {
    let mut conditions = Vec::new();
    for table in tables {
        for column in table.columns {
            let Some(foreign_key) = &column.foreign_key else {
                continue;
            };
            for other in tables {
                if other.table_name == foreign_key.foreign_table_name {
                    conditions.push(format!(
                        "{}.{} = {}.{}",
                        table.alias, column.name, other.alias, foreign_key.foreign_column_name
                    ));
                }
            }
        }
    }
    conditions
}

/// Build foreign-key join-condition completion items for the in-scope relations,
/// filtered by `current_word`. Each item inserts a full `a.col = b.col` clause.
fn build_join_condition_items(
    table_aliases: &[TableAlias],
    fetched_tables: &[(TableRef, Arc<Vec<ColumnInfo>>)],
    current_schema: &str,
    current_word: &str,
    range: Range,
) -> Vec<CompletionItem> {
    // Pair each alias with its fetched column metadata.
    let owned: Vec<(String, String, Arc<Vec<ColumnInfo>>)> = table_aliases
        .iter()
        .filter_map(|alias| {
            let (schema, table) = split_schema_qualified(&alias.table_name, current_schema);
            let columns = fetched_tables
                .iter()
                .find(|(table_ref, _)| table_ref.schema == schema && table_ref.table == table)
                .map(|(_, columns)| Arc::clone(columns))?;
            Some((alias.alias.clone(), table, columns))
        })
        .collect();
    let tables: Vec<JoinTable> = owned
        .iter()
        .map(|(alias, table, columns)| JoinTable {
            alias,
            table_name: table,
            columns,
        })
        .collect();

    let needle = current_word.to_lowercase();
    let detail = t!("completion.join_condition");
    build_join_conditions(&tables)
        .into_iter()
        .filter(|condition| condition.to_lowercase().starts_with(&needle))
        .map(|condition| CompletionItem {
            label: condition.clone(),
            kind: Some(CompletionItemKind::SNIPPET),
            text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                range,
                condition.clone(),
            ))),
            detail: Some(detail.to_string()),
            insert_text: Some(condition),
            ..Default::default()
        })
        .collect()
}

/// The labels that start with the value typed so far. Inside quotes a label
/// replaces the typed text and closes the quote unless a quote follows;
/// without quotes it is inserted quoted.
fn build_enum_label_items(
    labels: &[String],
    target: &enum_values::ValueTarget,
    text: &str,
    offset: usize,
    rope: &Rope,
) -> Vec<CompletionItem> {
    let typed = text
        .get(target.value_start..offset)
        .unwrap_or_default()
        .to_lowercase();
    let closing = if text
        .get(offset..)
        .is_some_and(|rest| rest.starts_with('\''))
    {
        ""
    } else {
        "'"
    };
    let range = Range::new(
        rope.offset_to_position(target.value_start),
        rope.offset_to_position(offset),
    );
    let detail = t!("completion.enum_label");
    labels
        .iter()
        .filter(|label| label.to_lowercase().starts_with(&typed))
        .map(|label| {
            let escaped = label.replace('\'', "''");
            let new_text = if target.quoted {
                format!("{escaped}{closing}")
            } else {
                format!("'{escaped}'")
            };
            CompletionItem {
                label: label.clone(),
                kind: Some(CompletionItemKind::ENUM_MEMBER),
                detail: Some(detail.to_string()),
                filter_text: Some(label.clone()),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(range, new_text))),
                ..Default::default()
            }
        })
        .collect()
}

fn build_keyword_items(keywords: &[&str], range: Range) -> Vec<CompletionItem> {
    let detail = t!("completion.sql_keyword");
    keywords
        .iter()
        .map(|keyword| {
            let label = keyword.to_string();
            CompletionItem {
                label: label.clone(),
                kind: Some(CompletionItemKind::KEYWORD),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                    range,
                    label.clone(),
                ))),
                detail: Some(detail.to_string()),
                insert_text: Some(label),
                ..Default::default()
            }
        })
        .collect()
}

/// Shorten `text` to `max_chars` by replacing its middle with an ellipsis,
/// keeping at least `min_head` leading characters.
fn elide_middle(text: &str, max_chars: usize, min_head: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let head = (max_chars.saturating_sub(1) / 2).max(min_head);
    let tail = max_chars.saturating_sub(head + 1);
    if head + tail >= count {
        return text.to_string();
    }
    let mut elided: String = text.chars().take(head).collect();
    elided.push('…');
    elided.extend(text.chars().skip(count - tail));
    elided
}

/// Flatten the item groups into the order they are listed in, and number the
/// items in `sort_text` so a client that sorts keeps that order.
///
/// The menu highlights as many leading bytes of a label as the user has typed,
/// so an elided label keeps the typed prefix ahead of the ellipsis.
fn rank_items(
    mut groups: Vec<(ItemGroup, Vec<CompletionItem>)>,
    current_word: &str,
) -> Vec<CompletionItem> {
    groups.sort_by_key(|(group, _)| *group);
    let min_head = current_word.chars().count() + 1;
    groups
        .into_iter()
        .flat_map(|(_, items)| items)
        .enumerate()
        .map(|(position, item)| CompletionItem {
            label: elide_middle(&item.label, MAX_LABEL_CHARS, min_head),
            sort_text: Some(format!("{position:05}")),
            ..item
        })
        .collect()
}

/// Keyword item groups for a position where names are offered too. The
/// keywords the position expects come before the names. The rest follow them,
/// only once a word is being typed (an empty word would bury the names under
/// every keyword), and not when a function item already offers the word.
fn keyword_groups_around_names(
    expected: &[&str],
    rest: &[&str],
    current_word: &str,
    range: Range,
    function_items: &[CompletionItem],
) -> [(ItemGroup, Vec<CompletionItem>); 2] {
    let rest = if current_word.is_empty() {
        Vec::new()
    } else {
        build_keyword_items(rest, range)
            .into_iter()
            .filter(|keyword| {
                !function_items
                    .iter()
                    .any(|function| function.label.eq_ignore_ascii_case(&keyword.label))
            })
            .collect()
    };
    [
        (
            ItemGroup::ExpectedKeyword,
            build_keyword_items(expected, range),
        ),
        (ItemGroup::Keyword, rest),
    ]
}

impl CompletionProvider for SqlCompletionProvider {
    fn completions(
        &self,
        rope: &Rope,
        offset: usize,
        _trigger: CompletionContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let rope_clone = rope.clone();
        let snippets = crate::snippet_completion::SnippetTriggers::for_kind(
            app_database::EditorKind::Query,
            cx,
        );
        let provider = self.with_fetch_timeout(
            crate::app_settings::AppSettings::global(cx)
                .settings
                .database
                .query_timeout(),
        );
        let background_executor = cx.background_executor().clone();

        // Spawn on the foreground thread so the debounce timer is cancelled when
        // a new completion request replaces this task (via _context_menu_task).
        window.spawn(cx, async move |cx| {
            cx.background_spawn(async move {
                let offset = offset.min(rope_clone.len());
                let text: String = rope_clone.chunks().collect();
                // Inside a string only the labels of an enum column fit.
                let enum_labels = provider.enum_label_items(&rope_clone, &text, offset).await;
                let enum_label_items = match enum_labels {
                    Some((true, items)) => return Ok(CompletionResponse::Array(items)),
                    Some((false, items)) => items,
                    None => Vec::new(),
                };
                let context = statement_parser::extract_completion_context(
                    provider.driver.sql_grammar(),
                    &rope_clone,
                    offset,
                );
                let Some(context) = context else {
                    return Ok(CompletionResponse::Array(Vec::new()));
                };
                if is_number_literal(&context.current_word) {
                    return Ok(CompletionResponse::Array(Vec::new()));
                }

                // Debounce before any DB roundtrip, but only if something we need
                // is not already cached. We may sleep at most once.
                let mut debounced = false;

                // Schemas drive dot-notation disambiguation and the FROM listing.
                let (schemas, supports_schemas) = match provider.try_get_cached_schemas() {
                    Some(cached) => cached,
                    None => {
                        background_executor.timer(Duration::from_millis(300)).await;
                        debounced = true;
                        provider.get_cached_schemas().await.unwrap_or_else(|error| {
                            tracing::warn!("Completing without schemas: {error:#}");
                            (Arc::new(Vec::new()), false)
                        })
                    }
                };

                let (expected_keywords, other_keywords) =
                    keywords::KeywordPosition::at(&text, offset, &context.current_word)
                        .ranked(provider.driver.dialect(), &context.current_word);

                let plan = plan_completion(
                    &context,
                    &provider.current_schema,
                    &schemas,
                    supports_schemas,
                );

                let start_pos = rope_clone
                    .offset_to_position(offset.saturating_sub(context.current_word.len()));
                let end_pos = rope_clone.offset_to_position(offset);
                let range = Range::new(start_pos, end_pos);

                // Debounce table/column fetches that are not yet cached.
                let needs_fetch = match &plan {
                    CompletionPlan::Columns { sources } => {
                        sources.iter().any(|source| match &source.columns {
                            SourceColumns::Table(t) => provider
                                .try_get_cached_columns(&t.schema, &t.table)
                                .is_none(),
                            SourceColumns::Static(_) => false,
                        })
                    }
                    CompletionPlan::SchemaTables { schema } => {
                        provider.try_get_cached_tables(schema).is_none()
                    }
                    CompletionPlan::TablesAndSchemas => provider
                        .try_get_cached_tables(&provider.current_schema)
                        .is_none(),
                    CompletionPlan::Keywords | CompletionPlan::Nothing => false,
                };
                if needs_fetch && !debounced {
                    background_executor.timer(Duration::from_millis(300)).await;
                }

                // Where nothing else is offered (a string or a comment)
                // snippets are not offered either.
                let snippet_items = if matches!(plan, CompletionPlan::Nothing) {
                    Vec::new()
                } else {
                    crate::snippet_completion::snippet_items(
                        &snippets,
                        &context.current_word,
                        range,
                    )
                };

                let mut groups = match plan {
                    CompletionPlan::Columns { sources } => {
                        // Column and function fetches go out together: on a
                        // slow connection the round trips overlap instead of
                        // adding up.
                        let column_fetches =
                            futures::future::join_all(sources.iter().map(|source| async {
                                match &source.columns {
                                    SourceColumns::Table(table_ref) => provider
                                        .get_cached_columns(&table_ref.schema, &table_ref.table)
                                        .await
                                        .inspect_err(|error| {
                                            tracing::warn!(
                                                "Completing without columns of {}.{}: {error:#}",
                                                table_ref.schema,
                                                table_ref.table
                                            );
                                        })
                                        .ok(),
                                    SourceColumns::Static(_) => None,
                                }
                            }));
                        let (fetched_columns, user_functions) = futures::join!(
                            column_fetches,
                            provider.get_cached_functions(&provider.current_schema)
                        );

                        // Every relation in scope offers its columns. A CTE's
                        // listed columns and the tables it selects `*` from
                        // are one relation, so a name repeated among them is
                        // offered once, the first time. Keep the full column
                        // metadata of real tables so foreign-key join
                        // conditions can be built.
                        let mut all_columns: Vec<ColumnCandidate> = Vec::new();
                        let mut seen = std::collections::HashSet::new();
                        let mut fetched_tables: Vec<(TableRef, Arc<Vec<ColumnInfo>>)> = Vec::new();
                        let mut push_column = |candidate: ColumnCandidate| {
                            if seen.insert((
                                candidate.source.to_lowercase(),
                                candidate.name.to_lowercase(),
                            )) {
                                all_columns.push(candidate);
                            }
                        };
                        for (source, fetched) in sources.iter().zip(fetched_columns) {
                            match &source.columns {
                                SourceColumns::Table(table_ref) => {
                                    if let Some(columns) = fetched {
                                        for column in columns.iter() {
                                            push_column(ColumnCandidate {
                                                name: column.name.clone(),
                                                data_type: Some(column.data_type.clone()),
                                                comment: column.comment.clone(),
                                                source: source.qualifier.clone(),
                                            });
                                        }
                                        fetched_tables.push((table_ref.clone(), columns));
                                    }
                                }
                                SourceColumns::Static(columns) => {
                                    for column in columns {
                                        push_column(ColumnCandidate {
                                            name: column.clone(),
                                            data_type: None,
                                            comment: None,
                                            source: source.qualifier.clone(),
                                        });
                                    }
                                }
                            }
                        }

                        let mut groups = vec![(
                            ItemGroup::Column,
                            build_column_items(
                                &all_columns,
                                &context.current_word,
                                range,
                                provider.driver.dialect(),
                            ),
                        )];
                        // After `name.` only that relation's columns fit.
                        if !context.is_dot_notation {
                            // In an ON clause, offer ready-made foreign-key
                            // join conditions above raw columns.
                            if context.clause == Some(SqlClause::On) {
                                groups.push((
                                    ItemGroup::JoinCondition,
                                    build_join_condition_items(
                                        &context.table_aliases,
                                        &fetched_tables,
                                        &provider.current_schema,
                                        &context.current_word,
                                        range,
                                    ),
                                ));
                            }
                            let user_functions = user_functions.unwrap_or_else(|error| {
                                tracing::warn!("Completing without user functions: {error:#}");
                                Arc::new(Vec::new())
                            });
                            let function_items = build_function_items(
                                provider.driver,
                                &user_functions,
                                &context.current_word,
                                range,
                            );
                            groups.extend(keyword_groups_around_names(
                                &expected_keywords,
                                &other_keywords,
                                &context.current_word,
                                range,
                                &function_items,
                            ));
                            groups.push((ItemGroup::Function, function_items));
                        }
                        groups
                    }
                    CompletionPlan::SchemaTables { schema } => {
                        let tables = match provider.get_cached_tables(&schema).await {
                            Ok(entities) => {
                                build_table_items(&entities, &context.current_word, range)
                            }
                            Err(_) => Vec::new(),
                        };
                        vec![(ItemGroup::Relation, tables)]
                    }
                    CompletionPlan::TablesAndSchemas => {
                        let tables =
                            match provider.get_cached_tables(&provider.current_schema).await {
                                Ok(entities) => {
                                    build_table_items(&entities, &context.current_word, range)
                                }
                                Err(_) => Vec::new(),
                            };
                        let other_schemas: Vec<String> = schemas
                            .iter()
                            .filter(|s| *s != &provider.current_schema)
                            .cloned()
                            .collect();
                        let mut groups = vec![
                            (
                                ItemGroup::Relation,
                                build_cte_items(&context.cte_names, &context.current_word, range),
                            ),
                            (ItemGroup::Relation, tables),
                            (
                                ItemGroup::Schema,
                                build_schema_items(&other_schemas, &context.current_word, range),
                            ),
                        ];
                        groups.extend(keyword_groups_around_names(
                            &expected_keywords,
                            &other_keywords,
                            &context.current_word,
                            range,
                            &[],
                        ));
                        groups
                    }
                    CompletionPlan::Keywords => vec![
                        (
                            ItemGroup::ExpectedKeyword,
                            build_keyword_items(&expected_keywords, range),
                        ),
                        (
                            ItemGroup::Keyword,
                            build_keyword_items(&other_keywords, range),
                        ),
                    ],
                    CompletionPlan::Nothing => Vec::new(),
                };

                groups.push((ItemGroup::Snippet, snippet_items));
                groups.push((ItemGroup::EnumLabel, enum_label_items));

                Ok(CompletionResponse::Array(rank_items(
                    groups,
                    &context.current_word,
                )))
            })
            .await
        })
    }

    fn is_completion_trigger(&self, _offset: usize, new_text: &str, _cx: &mut App) -> bool {
        // A deletion arrives as empty text. The editor closes the list on
        // every edit, so answering one would reopen it on each repeat of a
        // held Delete or Backspace.
        // An opening quote may start the value of an enum column.
        matches!(new_text, " " | "." | "," | "(" | "'")
            || (!new_text.is_empty() && new_text.chars().all(|c| c.is_alphanumeric() || c == '_'))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use blanco_core::SqlGrammar;
    use sql_parser::statement_parser::TableAlias;

    fn schemas(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    /// A single-table `Columns` plan, the common case in these tests.
    fn columns_plan(qualifier: &str, schema: &str, table: &str) -> CompletionPlan {
        CompletionPlan::Columns {
            sources: vec![table_source(qualifier, schema, table)],
        }
    }

    /// A `Columns` plan made of statically-known columns (CTE / derived table).
    fn static_columns_plan(qualifier: &str, columns: &[&str]) -> CompletionPlan {
        CompletionPlan::Columns {
            sources: vec![listed_source(qualifier, columns)],
        }
    }

    fn table_source(qualifier: &str, schema: &str, table: &str) -> ColumnSource {
        ColumnSource::table(qualifier, schema.to_string(), table.to_string())
    }

    fn listed_source(qualifier: &str, columns: &[&str]) -> ColumnSource {
        ColumnSource::listed(
            qualifier,
            columns.iter().map(|column| column.to_string()).collect(),
        )
    }

    fn ctx(rope: &str, cursor: usize) -> TsCompletionContext {
        let rope = Rope::from_str(rope);
        statement_parser::extract_completion_context(SqlGrammar::PostgreSql, &rope, cursor).unwrap()
    }

    fn ctx_end(rope: &str) -> TsCompletionContext {
        let r = Rope::from_str(rope);
        statement_parser::extract_completion_context(SqlGrammar::PostgreSql, &r, r.len()).unwrap()
    }

    // ---- metadata fetching ----

    /// A database service whose connections never arrive until the test lets
    /// them fail, standing in for a connection slower than the typing.
    pub(crate) struct StalledService {
        attempts: std::sync::atomic::AtomicUsize,
        release: smol::channel::Receiver<()>,
    }

    impl StalledService {
        fn new() -> (Arc<Self>, smol::channel::Sender<()>) {
            let (sender, release) = smol::channel::unbounded();
            let service = Arc::new(Self {
                attempts: std::sync::atomic::AtomicUsize::new(0),
                release,
            });
            (service, sender)
        }

        pub(crate) fn attempts(&self) -> usize {
            self.attempts.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl DatabaseServiceTrait for StalledService {
        async fn get_or_create_connection_by_id(
            &self,
            _connection_id: i64,
            _database: Option<&str>,
        ) -> Result<Arc<dyn blanco_core::Connection>> {
            self.attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.release.recv().await?;
            anyhow::bail!("connection lost")
        }

        async fn get_connection_status(
            &self,
            _connection_id: i64,
            _database_name: Option<&str>,
        ) -> Result<blanco_core::ConnectionStatus> {
            anyhow::bail!("not connected")
        }

        async fn get_active_connection_statuses(
            &self,
        ) -> Result<HashMap<(i64, String), blanco_core::ConnectionStatus>> {
            Ok(HashMap::new())
        }
    }

    pub(crate) fn stalled_provider(
        cx: &gpui::TestAppContext,
    ) -> (
        SqlCompletionProvider,
        Arc<StalledService>,
        smol::channel::Sender<()>,
    ) {
        let (service, release) = StalledService::new();
        let provider = SqlCompletionProvider::new(
            1,
            "app".to_string(),
            None,
            DatabaseType::PostgreSQL,
            service.clone(),
            cx.executor(),
        );
        (provider, service, release)
    }

    /// Values typed for an enum column, inside quotes or right after the
    /// comparison, are offered the labels of its type, against the compose
    /// PostgreSQL server. Skipped when it is down, unless
    /// `BLANCO_RUN_DB_TESTS=1`.
    #[gpui::test]
    async fn enum_columns_offer_their_labels_as_values(cx: &mut gpui::TestAppContext) {
        use crate::test_harness::{LiveServer, TestHarness};

        let harness = TestHarness::new(cx);
        let mut cx = gpui::VisualTestContext::from_window(harness.window_handle.into(), cx);
        let Some(server) = LiveServer::connect(
            (DatabaseType::PostgreSQL, 5488),
            9701,
            "DROP SCHEMA IF EXISTS blanco_enum_complete CASCADE;
             CREATE SCHEMA blanco_enum_complete;
             CREATE TYPE blanco_enum_complete.status AS ENUM ('open', 'on hold', 'it''s done');
             CREATE TABLE blanco_enum_complete.tickets
                 (id integer PRIMARY KEY, status blanco_enum_complete.status, note text);",
            &mut cx,
        ) else {
            return;
        };
        let provider = SqlCompletionProvider::new(
            server.config_id,
            "blanco".to_string(),
            None,
            DatabaseType::PostgreSQL,
            Arc::new(server.service.clone()),
            cx.executor(),
        );

        // `|` marks the cursor.
        let complete = |text_with_cursor: &str| {
            let offset = text_with_cursor.find('|').expect("cursor");
            let text = text_with_cursor.replace('|', "");
            let provider = provider.clone();
            cx.background_spawn(async move {
                let rope = Rope::from(text.as_str());
                provider
                    .enum_label_items(&rope, &text, offset)
                    .await
                    .map(|(quoted, items)| {
                        let edits: Vec<(String, String)> = items
                            .into_iter()
                            .map(|item| {
                                let Some(CompletionTextEdit::Edit(edit)) = item.text_edit else {
                                    panic!("an edit");
                                };
                                (item.label, edit.new_text)
                            })
                            .collect();
                        (quoted, edits)
                    })
            })
        };
        let pair = |label: &str, text: &str| (label.to_string(), text.to_string());

        let from = "SELECT * FROM blanco_enum_complete.tickets t";
        assert_eq!(
            complete(&format!("{from} WHERE t.status = 'o|")).await,
            Some((
                true,
                vec![pair("open", "open'"), pair("on hold", "on hold'")]
            ))
        );
        assert_eq!(
            complete(&format!("{from} WHERE status = '|'")).await,
            Some((
                true,
                vec![
                    pair("open", "open"),
                    pair("on hold", "on hold"),
                    pair("it's done", "it''s done")
                ]
            )),
            "a quote after the cursor is not doubled"
        );
        assert_eq!(
            complete(&format!("{from} WHERE status IN ('open', |")).await,
            Some((
                false,
                vec![
                    pair("open", "'open'"),
                    pair("on hold", "'on hold'"),
                    pair("it's done", "'it''s done'")
                ]
            ))
        );
        assert_eq!(
            complete("UPDATE blanco_enum_complete.tickets SET status = it|").await,
            Some((false, vec![pair("it's done", "'it''s done'")]))
        );
        assert_eq!(complete(&format!("{from} WHERE note = '|")).await, None);

        server.script("DROP SCHEMA blanco_enum_complete CASCADE");
    }

    fn request_tables(
        provider: &SqlCompletionProvider,
        cx: &gpui::TestAppContext,
    ) -> Task<Result<Arc<Vec<QueryableEntity>>>> {
        let provider = provider.clone();
        cx.background_spawn(async move { provider.get_cached_tables("public").await })
    }

    /// The editor drops a completion request on the next keystroke. The fetch
    /// it started must keep running and serve the request that replaces it,
    /// instead of starting over.
    #[gpui::test]
    async fn metadata_fetch_outlives_the_request_that_started_it(cx: &mut gpui::TestAppContext) {
        let (provider, service, release) = stalled_provider(cx);

        let first = request_tables(&provider, cx);
        cx.run_until_parked();
        assert_eq!(service.attempts(), 1);

        drop(first);
        cx.run_until_parked();
        let second = request_tables(&provider, cx);
        cx.run_until_parked();
        assert_eq!(
            service.attempts(),
            1,
            "the replacing request should join the running fetch"
        );

        release.send(()).await.expect("service is waiting");
        let error = second.await.expect_err("the connection was lost");
        assert!(
            format!("{error:#}").contains("connection lost"),
            "{error:#}"
        );

        // A failure is not cached: the next request tries again.
        let _third = request_tables(&provider, cx);
        cx.run_until_parked();
        assert_eq!(service.attempts(), 2);
    }

    #[gpui::test]
    fn deleting_text_does_not_trigger_completion(cx: &mut gpui::TestAppContext) {
        let (provider, _service, _release) = stalled_provider(cx);
        cx.update(|cx| {
            assert!(!provider.is_completion_trigger(0, "", cx));
            for typed in ["s", "_", "1", " ", ".", ",", "("] {
                assert!(provider.is_completion_trigger(0, typed, cx), "{typed:?}");
            }
            assert!(!provider.is_completion_trigger(0, ";", cx));
        });
    }

    #[gpui::test]
    async fn stalled_metadata_fetch_gives_up_at_the_query_timeout(cx: &mut gpui::TestAppContext) {
        let (provider, service, _release) = stalled_provider(cx);
        let provider = provider.with_fetch_timeout(Some(Duration::from_secs(30)));

        let request = request_tables(&provider, cx);
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(31));
        let error = request.await.expect_err("the fetch never answered");
        assert!(
            format!("{error:#}").contains("30s query timeout"),
            "{error:#}"
        );

        // The stalled fetch is gone, so the next request is not stuck behind it.
        let _retry = request_tables(&provider, cx);
        cx.run_until_parked();
        assert_eq!(service.attempts(), 2);
    }

    // ---- statement parser context (kept from before) ----

    #[test]
    fn test_completion_context_basic_select() {
        let c = ctx_end("SELECT * FROM users WHERE ");
        assert_eq!(c.clause, Some(SqlClause::Where));
        assert!(!c.is_dot_notation);
    }

    #[test]
    fn test_completion_context_from_clause() {
        assert_eq!(ctx_end("SELECT * FROM ").clause, Some(SqlClause::From));
    }

    #[test]
    fn test_completion_context_dot_notation() {
        let c = ctx("SELECT u. FROM users u", 9);
        assert!(c.is_dot_notation);
        assert_eq!(c.dot_table_name, Some("u".to_string()));
    }

    #[test]
    fn test_completion_context_aliases() {
        let c = ctx_end("SELECT * FROM users u JOIN orders o ON u.id = o.user_id WHERE ");
        assert_eq!(c.table_aliases.len(), 2);
        assert_eq!(c.table_aliases[0].table_name, "users");
        assert_eq!(c.table_aliases[0].alias, "u");
        assert_eq!(c.table_aliases[1].table_name, "orders");
        assert_eq!(c.table_aliases[1].alias, "o");
    }

    #[test]
    fn test_completion_context_keyword_in_string() {
        let c = ctx_end("SELECT * FROM users WHERE name = 'FROM orders' AND ");
        assert_eq!(c.clause, Some(SqlClause::Where));
        assert_eq!(c.table_aliases.len(), 1);
        assert_eq!(c.table_aliases[0].table_name, "users");
    }

    #[test]
    fn test_completion_context_semicolon_in_string() {
        let c = ctx_end("INSERT INTO orders (a) VALUES ('hello;'); SELECT * FROM ");
        assert_eq!(c.clause, Some(SqlClause::From));
    }

    #[test]
    fn test_completion_context_join() {
        assert_eq!(
            ctx_end("SELECT * FROM users u INNER JOIN ").clause,
            Some(SqlClause::Join)
        );
    }

    #[test]
    fn test_completion_context_update_set() {
        assert_eq!(ctx_end("UPDATE users SET ").clause, Some(SqlClause::Set));
    }

    #[test]
    fn test_completion_context_current_word() {
        assert_eq!(ctx_end("SELECT * FROM use").current_word, "use");
    }

    // ---- split_schema_qualified ----

    #[test]
    fn test_split_schema_qualified() {
        assert_eq!(
            split_schema_qualified("sales.orders", "public"),
            ("sales".to_string(), "orders".to_string())
        );
        assert_eq!(
            split_schema_qualified("orders", "public"),
            ("public".to_string(), "orders".to_string())
        );
        // Degenerate forms fall back to default schema + the literal name.
        assert_eq!(
            split_schema_qualified(".orders", "public"),
            ("public".to_string(), ".orders".to_string())
        );
        assert_eq!(
            split_schema_qualified("sales.", "public"),
            ("public".to_string(), "sales.".to_string())
        );
    }

    // ---- plan_completion: namespace drill-down behavior ----

    #[test]
    fn test_plan_from_lists_tables_and_schemas() {
        let c = ctx_end("SELECT * FROM ");
        let plan = plan_completion(&c, "public", &schemas(&["public", "sales"]), true);
        assert_eq!(plan, CompletionPlan::TablesAndSchemas);
    }

    #[test]
    fn test_plan_schema_dot_drills_into_schema() {
        // `FROM sales.` -> list sales tables, not columns of a table called "sales".
        let sql = "SELECT * FROM sales.";
        let plan = plan_completion(
            &ctx(sql, sql.len()),
            "public",
            &schemas(&["public", "sales", "analytics"]),
            true,
        );
        assert_eq!(
            plan,
            CompletionPlan::SchemaTables {
                schema: "sales".to_string()
            }
        );
    }

    #[test]
    fn test_plan_unknown_dot_name_treated_as_table_columns() {
        // `FROM foo.` where foo is neither alias nor schema -> columns of foo.
        let sql = "SELECT * FROM foo.";
        let plan = plan_completion(
            &ctx(sql, sql.len()),
            "public",
            &schemas(&["public", "sales"]),
            true,
        );
        assert_eq!(plan, columns_plan("foo", "public", "foo"));
    }

    #[test]
    fn test_plan_alias_resolves_to_qualified_table_columns() {
        // `FROM sales.orders o ... o.` -> columns of sales.orders. Uses an
        // intact FROM (dot in WHERE) so the relation/alias parses cleanly.
        let sql = "SELECT * FROM sales.orders o WHERE o.";
        let plan = plan_completion(
            &ctx(sql, sql.len()),
            "public",
            &schemas(&["public", "sales"]),
            true,
        );
        assert_eq!(plan, columns_plan("o", "sales", "orders"));
    }

    #[test]
    fn test_plan_alias_wins_over_schema_name() {
        // A relation aliased "sales" must resolve as a table, not the schema.
        let aliases = vec![TableAlias {
            table_name: "shipments".to_string(),
            alias: "sales".to_string(),
        }];
        let context = TsCompletionContext {
            current_word: String::new(),
            clause: Some(SqlClause::Select),
            table_aliases: aliases,
            is_dot_notation: true,
            dot_table_name: Some("sales".to_string()),
            derived_relations: Vec::new(),
            cte_names: Vec::new(),
            enclosing_call: None,
        };
        let plan = plan_completion(&context, "public", &schemas(&["public", "sales"]), true);
        assert_eq!(plan, columns_plan("sales", "public", "shipments"));
    }

    #[test]
    fn test_plan_schema_dot_ignored_when_schemas_unsupported() {
        // MySQL/SQLite: `db.` should not be treated as a schema drill-down.
        let sql = "SELECT * FROM sales.";
        let plan = plan_completion(&ctx(sql, sql.len()), "public", &schemas(&["sales"]), false);
        assert_eq!(plan, columns_plan("sales", "public", "sales"));
    }

    #[test]
    fn test_plan_columns_in_where_use_first_alias() {
        let sql = "SELECT * FROM sales.orders o WHERE ";
        let plan = plan_completion(
            &ctx_end(sql),
            "public",
            &schemas(&["public", "sales"]),
            true,
        );
        assert_eq!(plan, columns_plan("o", "sales", "orders"));
    }

    #[test]
    fn test_plan_columns_in_join_union_all_tables() {
        // In a JOIN, columns from every relation in scope should be offered,
        // not just the first table.
        let aliases = vec![
            TableAlias {
                table_name: "users".to_string(),
                alias: "u".to_string(),
            },
            TableAlias {
                table_name: "sales.orders".to_string(),
                alias: "o".to_string(),
            },
        ];
        let context = TsCompletionContext {
            current_word: String::new(),
            clause: Some(SqlClause::Where),
            table_aliases: aliases,
            is_dot_notation: false,
            dot_table_name: None,
            derived_relations: Vec::new(),
            cte_names: Vec::new(),
            enclosing_call: None,
        };
        let plan = plan_completion(&context, "public", &schemas(&["public", "sales"]), true);
        assert_eq!(
            plan,
            CompletionPlan::Columns {
                sources: vec![
                    table_source("u", "public", "users"),
                    table_source("o", "sales", "orders"),
                ]
            }
        );
    }

    #[test]
    fn test_plan_cte_columns_in_where() {
        // Columns of a CTE referenced unqualified should be offered statically.
        let sql = "WITH cte AS (SELECT a, b FROM users) SELECT * FROM cte WHERE ";
        let plan = plan_completion(&ctx_end(sql), "public", &schemas(&["public"]), true);
        assert_eq!(plan, static_columns_plan("cte", &["a", "b"]));
    }

    #[test]
    fn test_plan_cte_columns_via_alias_dot() {
        // `c.` where `c` aliases the CTE should resolve to the CTE's columns.
        let sql = "WITH cte AS (SELECT a, b FROM users) SELECT * FROM cte c WHERE c.";
        let plan = plan_completion(&ctx(sql, sql.len()), "public", &schemas(&["public"]), true);
        assert_eq!(plan, static_columns_plan("c", &["a", "b"]));
    }

    #[test]
    fn test_plan_derived_table_columns() {
        // A derived table (subquery in FROM) exposes its projection columns.
        let sql = "SELECT * FROM (SELECT a, b FROM users) sub WHERE ";
        let plan = plan_completion(&ctx_end(sql), "public", &schemas(&["public"]), true);
        assert_eq!(plan, static_columns_plan("sub", &["a", "b"]));
    }

    #[test]
    fn test_plan_derived_table_columns_via_dot() {
        let sql = "SELECT * FROM (SELECT a, b FROM users) sub WHERE sub.";
        let plan = plan_completion(&ctx(sql, sql.len()), "public", &schemas(&["public"]), true);
        assert_eq!(plan, static_columns_plan("sub", &["a", "b"]));
    }

    #[test]
    fn test_plan_cte_aliased_column_uses_alias_name() {
        // `SELECT x AS y` projects `y`, not `x`.
        let sql = "WITH cte AS (SELECT x AS y, z FROM users) SELECT * FROM cte WHERE ";
        let plan = plan_completion(&ctx_end(sql), "public", &schemas(&["public"]), true);
        assert_eq!(plan, static_columns_plan("cte", &["y", "z"]));
    }

    #[test]
    fn test_plan_cte_joined_with_real_table_unions_both() {
        // A CTE joined with a real table contributes static columns alongside
        // the real table's fetched columns.
        let sql = "WITH cte AS (SELECT a FROM users) SELECT * FROM cte c JOIN orders o ON c.a = o.a WHERE ";
        let plan = plan_completion(&ctx_end(sql), "public", &schemas(&["public"]), true);
        assert_eq!(
            plan,
            CompletionPlan::Columns {
                sources: vec![
                    listed_source("c", &["a"]),
                    table_source("o", "public", "orders"),
                ]
            }
        );
    }

    /// Plan at the `|` in `sql`, the way the editor asks while the user types.
    fn plan_at_marker(sql: &str) -> CompletionPlan {
        let cursor = sql.find('|').expect("sql has a cursor marker");
        let text = sql.replacen('|', "", 1);
        plan_completion(
            &ctx(&text, cursor),
            "public",
            &schemas(&["public", "sales"]),
            true,
        )
    }

    #[test]
    fn test_plan_derived_columns_after_name_in_select_list() {
        // An unfinished `x.` in the select list breaks the statement apart;
        // the FROM clause after it must still resolve.
        assert_eq!(
            plan_at_marker("WITH cte AS (SELECT a, b FROM users) SELECT c.| FROM cte c"),
            static_columns_plan("c", &["a", "b"])
        );
        assert_eq!(
            plan_at_marker("WITH cte AS (SELECT a, b FROM users) SELECT cte.| FROM cte"),
            static_columns_plan("cte", &["a", "b"])
        );
        assert_eq!(
            plan_at_marker("SELECT sub.| FROM (SELECT a, b FROM users) sub"),
            static_columns_plan("sub", &["a", "b"])
        );
        assert_eq!(
            plan_at_marker(
                "SELECT o.id, sub.| FROM orders o JOIN (SELECT a, b FROM users) AS sub ON true"
            ),
            static_columns_plan("sub", &["a", "b"])
        );
    }

    #[test]
    fn test_plan_table_alias_in_select_list() {
        assert_eq!(
            plan_at_marker("SELECT u.| FROM sales.users u"),
            columns_plan("u", "sales", "users")
        );
    }

    #[test]
    fn test_plan_columns_of_select_list_before_from() {
        assert_eq!(
            plan_at_marker("WITH cte AS (SELECT a, b FROM users) SELECT | FROM cte"),
            static_columns_plan("cte", &["a", "b"])
        );
    }

    #[test]
    fn test_plan_cte_column_list_names_the_columns() {
        assert_eq!(
            plan_at_marker(
                "WITH cte(x, y) AS (SELECT a, b FROM users) SELECT * FROM cte WHERE cte.|"
            ),
            static_columns_plan("cte", &["x", "y"])
        );
    }

    #[test]
    fn test_plan_cte_star_resolves_to_its_tables() {
        assert_eq!(
            plan_at_marker("WITH recent AS (SELECT * FROM sales.orders) SELECT r.| FROM recent r"),
            columns_plan("r", "sales", "orders")
        );
        assert_eq!(
            plan_at_marker(
                "WITH paid AS (SELECT o.*, u.name FROM orders o JOIN users u ON u.id = o.user_id) \
                 SELECT * FROM paid WHERE paid.|"
            ),
            CompletionPlan::Columns {
                sources: vec![
                    listed_source("paid", &["name"]),
                    table_source("paid", "public", "orders"),
                ]
            }
        );
        // `*` of an earlier CTE takes that CTE's columns.
        assert_eq!(
            plan_at_marker(
                "WITH a AS (SELECT x FROM t), b AS (SELECT * FROM a) SELECT * FROM b WHERE b.|"
            ),
            static_columns_plan("b", &["x"])
        );
    }

    #[test]
    fn test_plan_cte_columns_skip_unnamed_expressions() {
        // Function calls are named after the function, as PostgreSQL does;
        // a bare literal has no usable name.
        assert_eq!(
            plan_at_marker(
                "WITH totals AS (SELECT user_id, count(*), sum(total) AS spent, 1 FROM orders GROUP BY user_id) \
                 SELECT * FROM totals t WHERE t.|"
            ),
            static_columns_plan("t", &["user_id", "count", "spent"])
        );
    }

    #[test]
    fn test_plan_inside_cte_body_uses_its_own_tables() {
        assert_eq!(
            plan_at_marker("WITH a AS (SELECT | FROM users u) SELECT * FROM orders o"),
            columns_plan("u", "public", "users")
        );
        // The outer query does not see the tables inside a CTE body.
        assert_eq!(
            plan_at_marker("WITH a AS (SELECT x FROM t) SELECT * FROM a WHERE |"),
            static_columns_plan("a", &["x"])
        );
    }

    #[test]
    fn test_plan_correlated_subquery_sees_outer_tables() {
        assert_eq!(
            plan_at_marker(
                "SELECT * FROM users u WHERE EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u.id AND |)"
            ),
            CompletionPlan::Columns {
                sources: vec![
                    table_source("o", "public", "orders"),
                    table_source("u", "public", "users"),
                ]
            }
        );
    }

    #[test]
    fn test_plan_columns_of_unaliased_tables() {
        assert_eq!(
            plan_at_marker("SELECT * FROM users WHERE |"),
            columns_plan("users", "public", "users")
        );
        assert_eq!(
            plan_at_marker("UPDATE users SET |"),
            columns_plan("users", "public", "users")
        );
        assert_eq!(
            plan_at_marker("DELETE FROM sales.orders WHERE |"),
            columns_plan("orders", "sales", "orders")
        );
        assert_eq!(
            plan_at_marker("SELECT * FROM users WHERE users.|"),
            columns_plan("users", "public", "users")
        );
    }

    #[test]
    fn test_completion_context_lists_ctes_for_from() {
        let context =
            ctx_end("WITH recent AS (SELECT 1 AS x), paid AS (SELECT 2 AS y) SELECT * FROM ");
        assert_eq!(context.cte_names, vec!["recent", "paid"]);
        // The placeholder standing in for the word being typed never shows up.
        assert!(context.table_aliases.is_empty());
        assert_eq!(
            plan_completion(&context, "public", &schemas(&["public"]), true),
            CompletionPlan::TablesAndSchemas
        );
    }

    #[test]
    fn test_plan_nothing_while_typing_a_number() {
        assert_eq!(
            plan_at_marker("SELECT * FROM users WHERE id = 12|"),
            CompletionPlan::Nothing
        );
        assert_eq!(
            plan_at_marker("SELECT * FROM users WHERE price > 1.5|"),
            CompletionPlan::Nothing
        );
        assert_eq!(
            plan_at_marker("SELECT * FROM users LIMIT 1|"),
            CompletionPlan::Nothing
        );
        assert_eq!(plan_at_marker("SELECT 1e|"), CompletionPlan::Nothing);
    }

    #[test]
    fn test_plan_column_clause_without_tables_still_columns() {
        // `SELECT ` with no FROM yet is still a column/expression context, so the
        // plan is `Columns` (with no sources) and functions can be offered.
        let sql = "SELECT ";
        let plan = plan_completion(&ctx_end(sql), "public", &schemas(&["public"]), true);
        assert_eq!(
            plan,
            CompletionPlan::Columns {
                sources: Vec::new()
            }
        );
    }

    #[test]
    fn test_plan_keywords_when_no_clause() {
        let context = TsCompletionContext {
            current_word: "SEL".to_string(),
            clause: None,
            table_aliases: Vec::new(),
            is_dot_notation: false,
            dot_table_name: None,
            derived_relations: Vec::new(),
            cte_names: Vec::new(),
            enclosing_call: None,
        };
        assert_eq!(
            plan_completion(&context, "public", &[], false),
            CompletionPlan::Keywords
        );
    }

    // ---- builders ----

    fn dummy_range() -> Range {
        Range::default()
    }

    #[test]
    fn test_build_table_items_inserts_alias_abbreviation() {
        let entities = vec![QueryableEntity {
            name: "orders".to_string(),
            entity_type: blanco_core::EntityType::Table,
            comment: None,
        }];
        let items = build_table_items(&entities, "", dummy_range());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "orders");
        assert_eq!(items[0].insert_text.as_deref(), Some("orders o"));
        assert_eq!(items[0].kind, Some(CompletionItemKind::CLASS));
    }

    #[test]
    fn test_build_schema_items_are_namespaces() {
        let items = build_schema_items(&schemas(&["sales", "analytics"]), "", dummy_range());
        assert_eq!(items.len(), 2);
        assert!(
            items
                .iter()
                .all(|i| i.kind == Some(CompletionItemKind::MODULE))
        );
        assert_eq!(items[0].insert_text.as_deref(), Some("sales"));
        assert_eq!(items[0].detail.as_deref(), Some("Schema"));
    }

    #[test]
    fn test_build_schema_items_filter_by_word() {
        let items = build_schema_items(&schemas(&["sales", "analytics"]), "an", dummy_range());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "analytics");
    }

    fn typed_candidate(name: &str, data_type: &str) -> ColumnCandidate {
        sourced_candidate("customers", name, Some(data_type))
    }

    fn sourced_candidate(source: &str, name: &str, data_type: Option<&str>) -> ColumnCandidate {
        ColumnCandidate {
            name: name.to_string(),
            data_type: data_type.map(str::to_string),
            comment: None,
            source: source.to_string(),
        }
    }

    fn description(item: &CompletionItem) -> Option<&str> {
        item.label_details.as_ref()?.description.as_deref()
    }

    #[test]
    fn test_build_column_items_filter_and_detail() {
        let cols = vec![
            typed_candidate("id", "integer"),
            typed_candidate("company", "text"),
            typed_candidate("region", "text"),
        ];
        let items = build_column_items(
            &cols,
            "co",
            dummy_range(),
            DatabaseType::PostgreSQL.dialect(),
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "company");
        assert_eq!(items[0].detail.as_deref(), Some("text"));
        assert_eq!(description(&items[0]), Some("customers"));
        assert_eq!(items[0].insert_text.as_deref(), Some("company"));
        assert_eq!(items[0].kind, Some(CompletionItemKind::FIELD));
    }

    #[test]
    fn test_comments_are_shown_beside_tables_and_columns() {
        let documentation = |item: &CompletionItem| match &item.documentation {
            Some(lsp_types::Documentation::MarkupContent(content)) => Some(content.value.clone()),
            _ => None,
        };

        let mut column = typed_candidate("email", "text");
        column.comment = Some("Where receipts go".to_string());
        let items = build_column_items(
            &[column],
            "",
            dummy_range(),
            DatabaseType::PostgreSQL.dialect(),
        );
        assert_eq!(
            documentation(&items[0]).as_deref(),
            Some("Where receipts go")
        );

        let entities = vec![QueryableEntity {
            name: "orders".to_string(),
            entity_type: blanco_core::EntityType::Table,
            comment: Some("One row per checkout".to_string()),
        }];
        let items = build_table_items(&entities, "", dummy_range());
        assert_eq!(
            documentation(&items[0]).as_deref(),
            Some("One row per checkout")
        );
    }

    #[test]
    fn test_build_column_items_without_a_type_show_only_their_source() {
        let cols = vec![sourced_candidate("summary", "total", None)];
        let items =
            build_column_items(&cols, "", dummy_range(), DatabaseType::PostgreSQL.dialect());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].detail, None);
        assert_eq!(description(&items[0]), Some("summary"));
    }

    #[test]
    fn test_build_column_items_qualify_a_name_several_sources_have() {
        let cols = vec![
            sourced_candidate("u", "id", Some("integer")),
            sourced_candidate("u", "email", Some("text")),
            sourced_candidate("o", "ID", Some("bigint")),
            sourced_candidate("Order Lines", "id", Some("integer")),
        ];
        let items =
            build_column_items(&cols, "", dummy_range(), DatabaseType::PostgreSQL.dialect());
        let offered: Vec<(&str, Option<&str>, Option<&str>)> = items
            .iter()
            .map(|item| {
                (
                    item.label.as_str(),
                    description(item),
                    item.insert_text.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            offered,
            [
                ("id", Some("u"), Some("u.id")),
                ("ID", Some("o"), Some("o.ID")),
                ("id", Some("Order Lines"), Some("\"Order Lines\".id")),
                ("email", Some("u"), Some("email")),
            ]
        );
        let Some(CompletionTextEdit::Edit(edit)) = &items[0].text_edit else {
            panic!("a column item replaces the typed word");
        };
        assert_eq!(edit.new_text, "u.id");
    }

    #[test]
    fn test_build_function_items_filter_and_signature() {
        let items = build_function_items(DatabaseType::PostgreSQL, &[], "split_", dummy_range());
        let split_part = items
            .iter()
            .find(|item| item.label == "split_part")
            .expect("split_part offered for postgres");
        assert_eq!(split_part.kind, Some(CompletionItemKind::FUNCTION));
        assert_eq!(
            split_part.detail.as_deref(),
            Some("split_part(text, text, integer) -> text")
        );
        assert_eq!(split_part.insert_text.as_deref(), Some("split_part($0)"));
        assert_eq!(
            split_part.insert_text_format,
            Some(InsertTextFormat::SNIPPET)
        );
        assert!(split_part.documentation.is_some());
        assert!(items.iter().all(|item| item.label.starts_with("split_")));
        assert!(
            items
                .iter()
                .all(|item| item.label.to_lowercase().starts_with("split_"))
        );
    }

    #[test]
    fn test_build_function_items_are_dialect_specific() {
        let mysql = build_function_items(DatabaseType::MySQL, &[], "substring", dummy_range());
        assert!(mysql.iter().any(|item| item.label == "SUBSTRING_INDEX"));
        assert!(mysql.iter().all(|item| item.label != "split_part"));
        let sqlite = build_function_items(DatabaseType::SQLite, &[], "split", dummy_range());
        assert!(sqlite.is_empty());
        let mssql = build_function_items(DatabaseType::MsSql, &[], "date", dummy_range());
        assert!(mssql.iter().any(|item| item.label == "DATEDIFF"));
        let clickhouse =
            build_function_items(DatabaseType::ClickHouse, &[], "splitBy", dummy_range());
        assert!(clickhouse.iter().any(|item| item.label == "splitByChar"));
    }

    #[test]
    fn test_build_function_items_empty_word_is_capped_and_groups_overloads() {
        let items = build_function_items(DatabaseType::PostgreSQL, &[], "", dummy_range());
        assert!(!items.is_empty());
        assert!(items.len() <= UNFILTERED_FUNCTION_LIMIT);
        let labels: std::collections::HashSet<&str> =
            items.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(labels.len(), items.len(), "one item per function name");

        let round = build_function_items(DatabaseType::PostgreSQL, &[], "round", dummy_range());
        let round = round
            .iter()
            .find(|item| item.label == "round")
            .expect("round");
        assert!(round.detail.as_deref().unwrap_or("").contains("overloads"));
    }

    #[test]
    fn test_build_function_items_user_functions_rank_first() {
        let udf = FunctionSignatureInfo {
            schema: Some("public".into()),
            name: "split_words".into(),
            parameters: vec!["text text".into()],
            return_type: Some("text[]".into()),
            comment: Some("Splits on whitespace".into()),
        };
        let items = build_function_items(
            DatabaseType::PostgreSQL,
            std::slice::from_ref(&udf),
            "split",
            dummy_range(),
        );
        assert_eq!(items[0].label, "split_words");
        assert_eq!(
            items[0].detail.as_deref(),
            Some("split_words(text text) -> text[]")
        );
        assert!(items.iter().skip(1).any(|item| item.label == "split_part"));
    }

    fn labelled(label: &str) -> CompletionItem {
        CompletionItem {
            label: label.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn test_rank_items_lists_names_before_functions_and_keywords() {
        let items = rank_items(
            vec![
                (ItemGroup::Keyword, vec![labelled("WHERE")]),
                (ItemGroup::Function, vec![labelled("whatever_fn")]),
                (ItemGroup::Schema, vec![labelled("warehouse")]),
                (
                    ItemGroup::Relation,
                    vec![labelled("wcte"), labelled("widgets")],
                ),
                (ItemGroup::Column, vec![labelled("weight")]),
                (ItemGroup::JoinCondition, vec![labelled("w.id = o.w_id")]),
            ],
            "w",
        );
        let labels: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "w.id = o.w_id",
                "weight",
                "wcte",
                "widgets",
                "warehouse",
                "whatever_fn",
                "WHERE"
            ]
        );
        let sort_texts: Vec<&str> = items
            .iter()
            .filter_map(|item| item.sort_text.as_deref())
            .collect();
        assert_eq!(sort_texts.len(), items.len());
        assert!(sort_texts.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn test_expected_keywords_lead_and_the_rest_wait_for_a_typed_word() {
        let labels = |groups: &[(ItemGroup, Vec<CompletionItem>)], group: ItemGroup| {
            groups
                .iter()
                .filter(|(item_group, _)| *item_group == group)
                .flat_map(|(_, items)| items.iter().map(|item| item.label.clone()))
                .collect::<Vec<String>>()
        };

        let groups = keyword_groups_around_names(&["SET"], &["WHERE"], "", dummy_range(), &[]);
        assert_eq!(labels(&groups, ItemGroup::ExpectedKeyword), ["SET"]);
        assert!(labels(&groups, ItemGroup::Keyword).is_empty());

        let groups = keyword_groups_around_names(&[], &["WHERE", "WITH"], "w", dummy_range(), &[]);
        assert_eq!(labels(&groups, ItemGroup::Keyword), ["WHERE", "WITH"]);

        // A keyword a function item already offers is not offered again.
        let exists = CompletionItem {
            label: "exists".to_string(),
            ..Default::default()
        };
        let groups = keyword_groups_around_names(&[], &["EXISTS"], "ex", dummy_range(), &[exists]);
        assert!(labels(&groups, ItemGroup::Keyword).is_empty());
    }

    #[test]
    fn test_build_cte_items_insert_alias_abbreviation() {
        let items = build_cte_items(
            &["recent_orders".to_string(), "paid".to_string()],
            "re",
            dummy_range(),
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "recent_orders");
        assert_eq!(items[0].insert_text.as_deref(), Some("recent_orders ro"));
        assert_eq!(items[0].detail.as_deref(), Some("CTE"));
    }

    #[test]
    fn test_elide_middle_keeps_both_ends() {
        assert_eq!(elide_middle("orders", 10, 1), "orders");
        let name = "customer_subscription_billing_history_archive_2024_q3";
        let elided = elide_middle(name, 20, 1);
        assert_eq!(elided.chars().count(), 20);
        assert_eq!(elided, "customer_…ve_2024_q3");
        // The typed prefix stays ahead of the ellipsis.
        let elided = elide_middle(name, 20, 14);
        assert!(elided.starts_with("customer_subsc…"), "{elided}");
        assert_eq!(elided.chars().count(), 20);
        // Multibyte characters are cut on character boundaries.
        assert_eq!(elide_middle("åäöåäöåäöåäö", 5, 1), "åä…äö");
    }

    #[test]
    fn test_rank_items_elides_long_labels_but_inserts_the_full_name() {
        let name = "customer_subscription_billing_history_archive_2024_q3_rollup";
        let columns = vec![sourced_candidate("t", name, Some("text"))];
        let items = rank_items(
            vec![(
                ItemGroup::Column,
                build_column_items(
                    &columns,
                    "cust",
                    dummy_range(),
                    DatabaseType::PostgreSQL.dialect(),
                ),
            )],
            "cust",
        );
        assert_eq!(items[0].label.chars().count(), MAX_LABEL_CHARS);
        assert!(items[0].label.starts_with("cust"));
        assert!(items[0].label.ends_with("q3_rollup"));
        assert_eq!(items[0].insert_text.as_deref(), Some(name));
    }

    fn plain_column(name: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.to_string(),
            data_type: "integer".to_string(),
            is_nullable: false,
            is_primary_key: false,
            default_value: None,
            character_maximum_length: None,
            foreign_key: None,
            comment: None,
            numeric_precision: None,
            numeric_scale: None,
            enum_labels: Vec::new(),
        }
    }

    fn fk_column(name: &str, foreign_table: &str, foreign_column: &str) -> ColumnInfo {
        ColumnInfo {
            foreign_key: Some(blanco_core::ForeignKeyInfo {
                foreign_table_name: foreign_table.to_string(),
                foreign_column_name: foreign_column.to_string(),
                constraint_name: None,
            }),
            ..plain_column(name)
        }
    }

    #[test]
    fn test_build_join_conditions_from_fk() {
        let orders = vec![plain_column("id"), fk_column("user_id", "users", "id")];
        let users = vec![plain_column("id")];
        let tables = vec![
            JoinTable {
                alias: "o",
                table_name: "orders",
                columns: &orders,
            },
            JoinTable {
                alias: "u",
                table_name: "users",
                columns: &users,
            },
        ];
        assert_eq!(
            build_join_conditions(&tables),
            vec!["o.user_id = u.id".to_string()]
        );
    }

    #[test]
    fn test_build_join_conditions_ignores_out_of_scope_target() {
        // FK references a table that is not part of the join -> no suggestion.
        let orders = vec![fk_column("user_id", "users", "id")];
        let tables = vec![JoinTable {
            alias: "o",
            table_name: "orders",
            columns: &orders,
        }];
        assert!(build_join_conditions(&tables).is_empty());
    }

    #[test]
    fn test_build_join_condition_items_filtered_by_word() {
        let orders = vec![fk_column("user_id", "users", "id")];
        let users = vec![plain_column("id")];
        let aliases = vec![
            TableAlias {
                table_name: "orders".to_string(),
                alias: "o".to_string(),
            },
            TableAlias {
                table_name: "users".to_string(),
                alias: "u".to_string(),
            },
        ];
        let fetched = vec![
            (
                TableRef {
                    schema: "public".to_string(),
                    table: "orders".to_string(),
                },
                Arc::new(orders),
            ),
            (
                TableRef {
                    schema: "public".to_string(),
                    table: "users".to_string(),
                },
                Arc::new(users),
            ),
        ];
        let items = build_join_condition_items(&aliases, &fetched, "public", "o.", dummy_range());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "o.user_id = u.id");
        assert_eq!(items[0].kind, Some(CompletionItemKind::SNIPPET));

        // A non-matching prefix filters it out.
        let none = build_join_condition_items(&aliases, &fetched, "public", "zzz", dummy_range());
        assert!(none.is_empty());
    }

    /// The labels the editor's provider offers at the end of `sql`, against
    /// the harness's SQLite connection.
    async fn offered_labels(sql: &str, cx: &mut gpui::TestAppContext) -> Vec<String> {
        use futures::FutureExt as _;

        let harness = crate::test_harness::TestHarness::new(cx);
        let mut cx = gpui::VisualTestContext::from_window(harness.window_handle.into(), cx);
        let provider = cx.update(|_, cx| {
            SqlCompletionProvider::new(
                harness.connection_id,
                "main".to_string(),
                None,
                DatabaseType::SQLite,
                Arc::new(database::DatabaseService::global(cx).clone()),
                cx.background_executor().clone(),
            )
        });
        let rope = Rope::from(sql);
        let mut request = cx.update(|window, cx| {
            provider.completions(
                &rope,
                sql.len(),
                CompletionContext {
                    trigger_kind: lsp_types::CompletionTriggerKind::INVOKED,
                    trigger_character: None,
                },
                window,
                cx,
            )
        });
        for _ in 0..100 {
            cx.run_until_parked();
            if let Some(response) = (&mut request).now_or_never() {
                let Ok(CompletionResponse::Array(items)) = response else {
                    panic!("completion failed for {sql:?}");
                };
                return items.into_iter().map(|item| item.label).collect();
            }
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.executor().timer(Duration::from_millis(20)).await;
        }
        panic!("no completions for {sql:?}");
    }

    #[gpui::test]
    async fn test_insert_offers_into_before_table_names(cx: &mut gpui::TestAppContext) {
        let labels = offered_labels("INSERT ", cx).await;
        assert_eq!(
            labels.first().map(String::as_str),
            Some("INTO"),
            "{labels:?}"
        );
    }

    #[gpui::test]
    async fn test_delete_offers_from_first_and_keeps_the_rest(cx: &mut gpui::TestAppContext) {
        let labels = offered_labels("DELETE ", cx).await;
        assert_eq!(
            labels.first().map(String::as_str),
            Some("FROM"),
            "{labels:?}"
        );
        assert!(labels.iter().any(|label| label == "WHERE"), "{labels:?}");
        assert!(
            labels.iter().any(|label| label == "RETURNING"),
            "{labels:?}"
        );
        assert!(!labels.iter().any(|label| label == "TOP"), "{labels:?}");
    }

    #[gpui::test]
    async fn test_update_table_offers_set_first(cx: &mut gpui::TestAppContext) {
        let labels = offered_labels("UPDATE users ", cx).await;
        assert_eq!(
            labels.first().map(String::as_str),
            Some("SET"),
            "{labels:?}"
        );
    }
}
