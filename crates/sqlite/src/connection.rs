mod connection_impl;

use anyhow::Result;
use blanco_core::{QueryResult, QueryTiming, StatementTimer, connection_trait::ColumnType};
use futures::StreamExt;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};
use sqlx::{Column, ConnectOptions, Row, TypeInfo, ValueRef};
use std::str::FromStr;

/// A statement running on a pooled connection. Stop and the query timeout
/// drop the run, and sqlx stops a statement only when it next has a row to
/// pass on, so one that returns nothing until it ends (an aggregate, an
/// endless recursive query) would hold its connection and the database lock
/// until then. Dropped before it finished, it interrupts the statement.
struct RunningStatement {
    connection: sqlx::pool::PoolConnection<sqlx::Sqlite>,
    /// Cleared once the statement has ended, with rows or an error.
    interrupt: Option<Interrupt>,
}

/// The handle of a connection, used only to interrupt it.
struct Interrupt(std::ptr::NonNull<libsqlite3_sys::sqlite3>);

// SAFETY: the handle is only passed to `sqlite3_interrupt`, which SQLite
// allows from any thread while the connection is open.
unsafe impl Send for Interrupt {}

impl RunningStatement {
    async fn start(pool: &SqlitePool) -> Result<Self, sqlx::Error> {
        let mut connection = pool.acquire().await?;
        let handle = connection.lock_handle().await?.as_raw_handle();
        Ok(Self {
            connection,
            interrupt: Some(Interrupt(handle)),
        })
    }
}

impl Drop for RunningStatement {
    fn drop(&mut self) {
        if let Some(Interrupt(handle)) = self.interrupt.take() {
            // SAFETY: `handle` belongs to `self.connection`, which is still
            // open: fields are dropped after this runs. Interrupting a
            // connection with no statement running does nothing.
            unsafe { libsqlite3_sys::sqlite3_interrupt(handle.as_ptr()) };
        }
    }
}

/// SQLite connection implementation of the Connection trait
/// This uses SQLX directly to provide a unified interface
pub struct SqliteConnection {
    pool: Option<SqlitePool>,
    connection_key: SqliteConnectionKey,
    display_name: String,
    database_path: String,
}

/// Connection key for SQLite connections
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct SqliteConnectionKey {
    pub database_path: String,
}

impl SqliteConnectionKey {
    pub fn new(database_path: String) -> Self {
        Self { database_path }
    }

    /// Extract connection key from a SQLite connection string
    pub fn from_connection_string(connection_string: &str) -> Result<Self> {
        // Handle different SQLite connection string formats:
        // - sqlite://path/to/db.sqlite
        // - sqlite:path/to/db.sqlite
        // - path/to/db.sqlite (direct path)

        let path = if connection_string.starts_with("sqlite://") {
            connection_string.trim_start_matches("sqlite://")
        } else if connection_string.starts_with("sqlite:") {
            connection_string.trim_start_matches("sqlite:")
        } else {
            connection_string
        };

        // Tilde expansion is not supported; paths must be absolute or relative to cwd
        let expanded_path = path.to_string();

        // Convert to absolute path
        let absolute_path = if std::path::Path::new(&expanded_path).is_absolute() {
            expanded_path
        } else {
            match std::env::current_dir() {
                Ok(current_dir) => {
                    let path_buf = current_dir.join(&expanded_path);
                    path_buf.to_string_lossy().to_string()
                }
                Err(_) => expanded_path,
            }
        };

        Ok(SqliteConnectionKey {
            database_path: absolute_path,
        })
    }

    /// Generate a connection string from this key
    pub fn to_connection_string(&self) -> String {
        format!("sqlite://{}", self.database_path)
    }
}

impl SqliteConnection {
    /// Map SQLite type name to ColumnType enum
    fn map_sqlite_type(type_name: &str) -> ColumnType {
        blanco_core::DatabaseType::SQLite
            .dialect()
            .column_type(type_name)
    }

    /// Create a new SQLite connection
    pub fn new(database_path: String) -> Result<Self> {
        let connection_key = SqliteConnectionKey::from_connection_string(&database_path)?;
        let display_name = Self::generate_display_name(&connection_key.database_path);

        Ok(Self {
            pool: None,
            connection_key,
            display_name,
            database_path,
        })
    }

    #[cfg(test)]
    pub(crate) fn pool(&self) -> Option<&SqlitePool> {
        self.pool.as_ref()
    }

    /// Helper method to connect asynchronously
    async fn connect_async(&mut self, database_path: &str) -> Result<sqlx::SqlitePool> {
        let options = SqliteConnectOptions::from_str(database_path)?
            .create_if_missing(true)
            .disable_statement_logging();

        let pool = SqlitePool::connect_with(options).await?;
        Ok(pool)
    }

    /// Execute a query asynchronously using SQLX directly
    async fn execute_query_async(
        &self,
        query: &str,
        parameters: Option<&[String]>,
    ) -> Result<QueryResult> {
        let pool = self
            .pool
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!(t!("sqlite.not_connected")))?;
        // Taken before the timer starts, so opening a connection does not
        // count as execution.
        let mut statement = RunningStatement::start(pool).await?;
        let mut timer = StatementTimer::start();

        // Build query: use raw_sql for no parameters, otherwise bind parameters
        let sql_query = match parameters {
            Some(params) if !params.is_empty() => {
                let mut q = sqlx::query(sqlx::AssertSqlSafe(query));
                for param in params {
                    q = q.bind(param);
                }
                #[allow(deprecated)]
                q.fetch_many(&mut *statement.connection)
            }
            _ => sqlx::raw_sql(sqlx::AssertSqlSafe(query)).fetch_many(&mut *statement.connection),
        };

        // Use fetch_many to handle both row-returning and row-affecting queries
        use sqlx::Either;
        let mut results = sql_query;

        let mut columns: Vec<String> = Vec::new();
        let mut column_types: Vec<ColumnType> = Vec::new();
        let mut raw_column_types: Vec<String> = Vec::new();
        let mut rows: Vec<Vec<Option<String>>> = Vec::new();
        let mut rows_affected: u64 = 0;

        while let Some(result) = results.next().await {
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    statement.interrupt = None;
                    return Err(error.into());
                }
            };
            match result {
                Either::Left(execution_result) => {
                    rows_affected += execution_result.rows_affected();
                }
                Either::Right(row) => {
                    timer.row();
                    // Extract column info from the first row
                    if columns.is_empty() {
                        columns = row
                            .columns()
                            .iter()
                            .map(|col| col.name().to_string())
                            .collect();

                        let (types, raw_types) = result_column_types(&row);
                        column_types = types;
                        raw_column_types = raw_types;
                    }

                    // Convert row to strings immediately to avoid memory doubling
                    let row_data: Vec<Option<String>> = columns
                        .iter()
                        .enumerate()
                        .map(|(i, _)| {
                            convert_sqlite_row_value_to_string(
                                &row,
                                i,
                                &column_types,
                                &raw_column_types,
                            )
                        })
                        .collect();
                    rows.push(row_data);
                }
            }
        }
        let timing = timer.finish();
        statement.interrupt = None;

        Ok(QueryResult {
            columns,
            column_types,
            rows,
            rows_affected,
            query_text: None,
            timing: Some(timing),
            is_error: false,
            table_name: None,
            connection_id: None,
            table_columns: None,
        })
    }

    /// Execute a multi-statement script, returning one `QueryResult` per
    /// statement. Each `Either::Left` sqlx yields marks a statement boundary, so
    /// a script like `SELECT ...; SELECT ...` produces two result-sets instead
    /// of collapsing into one (the behaviour of the trait's default
    /// `execute_script`).
    pub(crate) async fn execute_script_async(&self, query: &str) -> Result<Vec<QueryResult>> {
        use sqlx::Either;

        let pool = self
            .pool
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!(t!("sqlite.not_connected")))?;
        // Taken before the timer starts, so opening a connection does not
        // count as execution.
        let mut statement = RunningStatement::start(pool).await?;
        let mut timer = StatementTimer::start();

        let mut results =
            sqlx::raw_sql(sqlx::AssertSqlSafe(query)).fetch_many(&mut *statement.connection);

        let mut out: Vec<QueryResult> = Vec::new();
        let mut current: Option<SqliteStatementAcc> = None;

        while let Some(result) = results.next().await {
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    statement.interrupt = None;
                    return Err(error.into());
                }
            };
            match result {
                Either::Left(execution_result) => {
                    let mut acc = current.take().unwrap_or_default();
                    acc.rows_affected += execution_result.rows_affected();
                    out.push(acc.finalize(timer.finish_and_restart()));
                }
                Either::Right(row) => {
                    timer.row();
                    let acc = current.get_or_insert_with(SqliteStatementAcc::default);
                    acc.absorb_row(&row);
                }
            }
        }
        statement.interrupt = None;
        // A trailing row-returning statement has no Left marker of its own.
        if let Some(acc) = current.take() {
            out.push(acc.finalize(timer.finish()));
        }

        if out.is_empty() {
            out.push(QueryResult {
                timing: Some(timer.finish()),
                ..QueryResult::default()
            });
        }
        Ok(out)
    }

    /// Generate a human-readable display name for the connection
    fn generate_display_name(database_path: &str) -> String {
        let path = std::path::Path::new(database_path);

        // Try to get just the filename
        if let Some(file_name) = path.file_name()
            && let Some(name_str) = file_name.to_str()
        {
            // Remove the .sqlite, .db, or .db3 extension if present
            let name = if let Some(dot_pos) = name_str.rfind('.') {
                &name_str[..dot_pos]
            } else {
                name_str
            };

            return format!("SQLite - {}", name);
        }

        // Fallback to full path if we can't extract a nice name
        format!("SQLite - {}", database_path)
    }

    /// Get the database file path
    pub fn get_database_path(&self) -> &str {
        &self.database_path
    }

    /// Check if the database file exists
    pub fn database_file_exists(&self) -> bool {
        std::path::Path::new(&self.database_path).exists()
    }

    /// Get the size of the database file in bytes
    pub fn get_database_size(&self) -> Result<u64> {
        let metadata = std::fs::metadata(&self.database_path)?;
        Ok(metadata.len())
    }
}

// Helper functions for SQLite type conversion

/// Check if a value is NULL without attempting type conversion
fn is_null_value(row: &sqlx::sqlite::SqliteRow, column_index: usize) -> bool {
    if let Ok(raw_value) = row.try_get_raw(column_index) {
        raw_value.is_null()
    } else {
        false
    }
}

/// Handle SQLite integer types using the raw type name (already lowercased)
fn handle_integer_type(
    row: &sqlx::sqlite::SqliteRow,
    column_index: usize,
    raw_type: &str,
) -> Option<String> {
    // BIGINT, INT8
    if (raw_type.contains("bigint") || raw_type == "int8")
        && let Ok(Some(v)) = row.try_get::<Option<i64>, _>(column_index)
    {
        return Some(v.to_string());
    }

    // SMALLINT, INT2
    if (raw_type.contains("smallint") || raw_type == "int2")
        && let Ok(Some(v)) = row.try_get::<Option<i16>, _>(column_index)
    {
        return Some(v.to_string());
    }

    // TINYINT
    if raw_type.contains("tinyint")
        && let Ok(Some(v)) = row.try_get::<Option<i8>, _>(column_index)
    {
        return Some(v.to_string());
    }

    // INTEGER, INT, INT4, MEDIUMINT
    if let Ok(Some(v)) = row.try_get::<Option<i32>, _>(column_index) {
        return Some(v.to_string());
    }
    // Fallback to i64
    if let Ok(Some(v)) = row.try_get::<Option<i64>, _>(column_index) {
        return Some(v.to_string());
    }
    None
}

/// Handle SQLite numeric types using the raw type name (already lowercased)
fn handle_numeric_type(
    row: &sqlx::sqlite::SqliteRow,
    column_index: usize,
    raw_type: &str,
) -> Option<String> {
    // DECIMAL, NUMERIC
    if raw_type.contains("decimal") || raw_type.contains("numeric") {
        if let Ok(Some(v)) = row.try_get::<Option<i64>, _>(column_index) {
            return Some(v.to_string());
        }
        if let Ok(Some(v)) = row.try_get::<Option<f64>, _>(column_index) {
            return Some(v.to_string());
        }
    }

    // REAL, DOUBLE, FLOAT
    if (raw_type.contains("real") || raw_type.contains("double") || raw_type.contains("float"))
        && let Ok(Some(v)) = row.try_get::<Option<f64>, _>(column_index)
    {
        return Some(v.to_string());
    }

    // Fallback for NUMERIC affinity: try f64 then i64
    if let Ok(Some(v)) = row.try_get::<Option<f64>, _>(column_index) {
        return Some(v.to_string());
    }
    if let Ok(Some(v)) = row.try_get::<Option<i64>, _>(column_index) {
        return Some(v.to_string());
    }
    None
}

/// Handle SQLite datetime types using the raw type name (already lowercased)
fn handle_datetime_type(
    row: &sqlx::sqlite::SqliteRow,
    column_index: usize,
    raw_type: &str,
) -> Option<String> {
    // DATE
    if raw_type == "date"
        && let Ok(Some(v)) = row.try_get::<Option<chrono::NaiveDate>, _>(column_index)
    {
        return Some(v.format("%Y-%m-%d").to_string());
    }

    // TIME
    if raw_type == "time"
        && let Ok(Some(v)) = row.try_get::<Option<chrono::NaiveTime>, _>(column_index)
    {
        return Some(v.format("%H:%M:%S").to_string());
    }

    // DATETIME, TIMESTAMP
    if (raw_type.contains("datetime") || raw_type.contains("timestamp"))
        && let Ok(Some(v)) = row.try_get::<Option<chrono::NaiveDateTime>, _>(column_index)
    {
        return Some(v.format("%Y-%m-%d %H:%M:%S").to_string());
    }

    // Fallback: try string conversion (SQLite often stores dates as strings)
    if let Ok(Some(v)) = row.try_get::<Option<String>, _>(column_index) {
        return Some(v);
    }
    None
}

/// The type each column of a result is read as, with SQLite's own name for
/// it: the declared type of a table column. An expression has none, so it is
/// read as what its value in `row`, the first of the result, is.
pub(crate) fn result_column_types(row: &sqlx::sqlite::SqliteRow) -> (Vec<ColumnType>, Vec<String>) {
    row.columns()
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let declared = column.type_info().name();
            let raw_type = if declared.eq_ignore_ascii_case("null") {
                value_type_name(row, index).unwrap_or_else(|| declared.to_string())
            } else {
                declared.to_string()
            };
            (SqliteConnection::map_sqlite_type(&raw_type), raw_type)
        })
        .unzip()
}

/// What the value at `column_index` is stored as: `INTEGER`, `REAL`, `TEXT`,
/// `BLOB` or `NULL`.
fn value_type_name(row: &sqlx::sqlite::SqliteRow, column_index: usize) -> Option<String> {
    let value = row.try_get_raw(column_index).ok()?;
    Some(value.type_info().name().to_string())
}

/// Helper function for SQLite type conversion using column-type-first approach
fn convert_sqlite_row_value_to_string(
    row: &sqlx::sqlite::SqliteRow,
    column_index: usize,
    column_types: &[ColumnType],
    raw_column_types: &[String],
) -> Option<String> {
    let column_type = column_types
        .get(column_index)
        .copied()
        .unwrap_or(ColumnType::Unknown);

    let raw_type = raw_column_types
        .get(column_index)
        .map(|s| s.to_lowercase())
        .unwrap_or_default();

    // Handle NULL values immediately
    if is_null_value(row, column_index) {
        return None;
    }

    // Route based on SQLite type affinity
    match column_type {
        ColumnType::Integer => handle_integer_type(row, column_index, &raw_type),
        ColumnType::Numeric => handle_numeric_type(row, column_index, &raw_type),
        ColumnType::Text => {
            if let Ok(val) = row.try_get::<Option<String>, _>(column_index) {
                return val;
            }
            None
        }
        ColumnType::Boolean => {
            if let Ok(Some(v)) = row.try_get::<Option<bool>, _>(column_index) {
                return Some(if v { "true" } else { "false" }.to_string());
            }
            None
        }
        ColumnType::DateTime => handle_datetime_type(row, column_index, &raw_type),
        ColumnType::Json => {
            if let Ok(val) = row.try_get::<Option<String>, _>(column_index) {
                return val;
            }
            None
        }
        ColumnType::Binary => {
            if let Ok(Some(v)) = row.try_get::<Option<Vec<u8>>, _>(column_index) {
                return Some(blanco_core::binary::encode(&v));
            }
            None
        }
        ColumnType::Unknown => {
            // An untyped column takes each value as it is stored. Bytes are
            // read as bytes: as text they are lost unless they are UTF-8.
            if value_type_name(row, column_index).is_some_and(|name| name == "BLOB")
                && let Ok(Some(v)) = row.try_get::<Option<Vec<u8>>, _>(column_index)
            {
                return Some(blanco_core::binary::encode(&v));
            }
            // SQLite's dynamic typing: try common types in order
            if let Ok(Some(v)) = row.try_get::<Option<i64>, _>(column_index) {
                return Some(v.to_string());
            }
            if let Ok(Some(v)) = row.try_get::<Option<f64>, _>(column_index) {
                return Some(v.to_string());
            }
            if let Ok(val) = row.try_get::<Option<String>, _>(column_index) {
                return val;
            }
            None
        }
        _ => None,
    }
}

/// Per-statement accumulator used by `execute_script_async` to keep the columns
/// and rows of one result-set isolated from the next.
#[derive(Default)]
struct SqliteStatementAcc {
    columns: Vec<String>,
    column_types: Vec<ColumnType>,
    raw_column_types: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    rows_affected: u64,
}

impl SqliteStatementAcc {
    fn absorb_row(&mut self, row: &sqlx::sqlite::SqliteRow) {
        if self.columns.is_empty() {
            self.columns = row
                .columns()
                .iter()
                .map(|col| col.name().to_string())
                .collect();
            let (types, raw_types) = result_column_types(row);
            self.column_types = types;
            self.raw_column_types = raw_types;
        }

        let row_data: Vec<Option<String>> = (0..self.columns.len())
            .map(|i| {
                convert_sqlite_row_value_to_string(
                    row,
                    i,
                    &self.column_types,
                    &self.raw_column_types,
                )
            })
            .collect();
        self.rows.push(row_data);
    }

    fn finalize(self, timing: QueryTiming) -> QueryResult {
        QueryResult {
            columns: self.columns,
            column_types: self.column_types,
            rows: self.rows,
            rows_affected: self.rows_affected,
            query_text: None,
            timing: Some(timing),
            is_error: false,
            table_name: None,
            connection_id: None,
            table_columns: None,
        }
    }
}
