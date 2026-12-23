mod connection_impl;

use anyhow::Result;
use blanco_core::DatabaseType;
use blanco_core::connection_trait::ColumnType;
use blanco_core::sqlx_cancel::{RunningStatement, SessionId};
use smol::lock::RwLock;
use sqlx::Row;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};
use std::collections::HashMap;
use std::sync::Arc;

/// A database's pool and the session id of the connection it holds.
#[derive(Clone)]
pub(crate) struct DatabasePool {
    pub(crate) pool: sqlx::MySqlPool,
    pub(crate) session: SessionId,
}

impl DatabasePool {
    async fn start_statement(&self) -> Result<RunningStatement<sqlx::MySql>, sqlx::Error> {
        RunningStatement::start(&self.pool, &self.session, DatabaseType::MySQL).await
    }
}

/// MySQL connection implementation of the Connection trait
/// This uses SQLX directly to provide a unified interface with database-specific connection pools
pub struct MysqlConnection {
    pools: Arc<RwLock<HashMap<String, DatabasePool>>>, // database_name -> connection pool
    /// What the connection string names, credentials decoded and its SSL
    /// parameters included. Each pool sets its own database on a copy.
    options: MySqlConnectOptions,
    display_name: String,
    initial_database: Option<String>, // Original database from connection string
    /// Whether the server is MySQL or MariaDB, asked once.
    server_variant: Arc<RwLock<Option<blanco_core::ServerVariant>>>,
}

/// The options a connection string names. sqlx decodes the user name,
/// password and database and reads the SSL parameters, so they arrive as
/// typed, including characters a URL has to encode.
pub(crate) fn connect_options(connection_string: &str) -> Result<MySqlConnectOptions> {
    let url = url::Url::parse(connection_string)?;
    if url.scheme() != "mysql" {
        return Err(anyhow::anyhow!(t!("mysql.invalid_scheme")));
    }
    // sqlx would fall back to `root` for a URL without a user.
    if url.username().is_empty() {
        return Err(anyhow::anyhow!(t!("mysql.username_required")));
    }
    let options: MySqlConnectOptions = connection_string.parse()?;
    if options.get_database().is_none_or(str::is_empty) {
        return Err(anyhow::anyhow!(t!("mysql.database_required")));
    }
    Ok(options)
}

impl MysqlConnection {
    /// The names `query` lists for the connection's database, which it takes
    /// as its one parameter.
    pub(crate) async fn list_database_names(&self, query: &str) -> Result<Vec<String>> {
        let database = self
            .initial_database
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!(t!("mysql.no_database")))?;
        let pool = self.get_or_create_pool(database).await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(database)
            .fetch_all(&pool)
            .await?;
        Ok(rows
            .iter()
            .filter_map(|row| row.try_get::<String, _>(0).ok())
            .collect())
    }

    /// Map MySQL type name to ColumnType enum
    fn map_mysql_type(type_name: &str) -> ColumnType {
        blanco_core::DatabaseType::MySQL
            .dialect()
            .column_type(type_name)
    }

    /// Create a new MySQL connection from a connection string
    pub fn from_connection_string(connection_string: &str) -> Result<Self> {
        let options = connect_options(connection_string)?;
        Ok(Self {
            pools: Arc::new(RwLock::new(HashMap::new())),
            display_name: Self::generate_server_display_name(&options),
            initial_database: options.get_database().map(str::to_string),
            options,
            server_variant: Arc::new(RwLock::new(None)),
        })
    }

    fn generate_server_display_name(options: &MySqlConnectOptions) -> String {
        format!(
            "MySQL - {}@{}:{}",
            options.get_username(),
            options.get_host(),
            options.get_port()
        )
    }

    /// The connection's options for one database, or for none when it is
    /// empty, which MySQL allows.
    fn database_options(&self, database: &str) -> MySqlConnectOptions {
        if database.is_empty() {
            self.options.clone()
        } else {
            self.options.clone().database(database)
        }
    }

    /// Get or create a connection pool for the specified database
    pub async fn get_or_create_pool(&self, database_name: &str) -> Result<sqlx::MySqlPool> {
        Ok(self.get_or_create_database_pool(database_name).await?.pool)
    }

    pub(crate) async fn get_or_create_database_pool(
        &self,
        database_name: &str,
    ) -> Result<DatabasePool> {
        let pools = self.pools.read().await;

        if let Some(pool) = pools.get(database_name) {
            return Ok(pool.clone());
        }

        // Release the read lock before acquiring write lock
        drop(pools);

        let mut pools = self.pools.write().await;

        // Check again in case another thread created it while we were waiting
        if let Some(pool) = pools.get(database_name) {
            return Ok(pool.clone());
        }

        let options = self.database_options(database_name);
        let session = SessionId::default();
        let pool = MySqlPoolOptions::new()
            // One connection, as a session: `SET @name`, temporary tables and
            // a transaction carry from one run to the next, and the session
            // id the last connection recorded is the one a run acquires.
            .max_connections(1)
            // sqlx pings a pooled connection before handing it out, which
            // costs a full round trip on every query to a remote server. A
            // connection the server dropped fails its query instead, and
            // `note_possible_disconnect` evicts it so the next run reconnects.
            .test_before_acquire(false)
            // Bound how long acquiring (and therefore establishing) a connection
            // may take so an unreachable host fails fast instead of hanging.
            .acquire_timeout(blanco_core::connect_timeout())
            .after_connect({
                let session = session.clone();
                move |connection, _| {
                    let session = session.clone();
                    Box::pin(async move {
                        session.set(read_session_id(connection).await);
                        Ok(())
                    })
                }
            })
            .connect_with(options)
            .await
            .map_err(blanco_core::tag_sqlx)?;

        let pool = DatabasePool { pool, session };
        pools.insert(database_name.to_string(), pool.clone());

        Ok(pool)
    }

    /// Get MySQL database name from connection string
    pub fn get_database_name_from_connection_string(connection_string: &str) -> Result<String> {
        connect_options(connection_string)?
            .get_database()
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!(t!("mysql.no_database_in_connection_string")))
    }

    /// Handle MySQL integer types using the raw type name (already uppercased)
    fn handle_integer_type(
        &self,
        row: &sqlx::mysql::MySqlRow,
        column_index: usize,
        raw_type: &str,
    ) -> Option<String> {
        // Check for TINYINT(1) which is often used for booleans
        if raw_type.contains("TINYINT") {
            // Check if it's TINYINT(1) - boolean representation
            if (raw_type.contains("TINYINT(1)") || raw_type == "TINYINT")
                && let Ok(Some(v)) = row.try_get::<Option<i8>, _>(column_index)
            {
                if v == 0 || v == 1 {
                    return Some(if v == 1 { "true" } else { "false" }.to_string());
                }
                return Some(v.to_string());
            }
            if let Ok(Some(v)) = row.try_get::<Option<i8>, _>(column_index) {
                return Some(v.to_string());
            }
        }

        // SMALLINT
        if raw_type.contains("SMALLINT")
            && let Ok(Some(v)) = row.try_get::<Option<i16>, _>(column_index)
        {
            return Some(v.to_string());
        }

        // MEDIUMINT
        if raw_type.contains("MEDIUMINT")
            && let Ok(Some(v)) = row.try_get::<Option<i32>, _>(column_index)
        {
            return Some(v.to_string());
        }

        // INT, INTEGER
        if raw_type.contains("INT")
            && !raw_type.contains("TINYINT")
            && !raw_type.contains("SMALLINT")
            && !raw_type.contains("MEDIUMINT")
            && !raw_type.contains("BIGINT")
            && let Ok(Some(v)) = row.try_get::<Option<i32>, _>(column_index)
        {
            return Some(v.to_string());
        }

        // BIGINT
        if raw_type.contains("BIGINT")
            && let Ok(Some(v)) = row.try_get::<Option<i64>, _>(column_index)
        {
            return Some(v.to_string());
        }

        // Fallback: try i64
        if let Ok(Some(v)) = row.try_get::<Option<i64>, _>(column_index) {
            return Some(v.to_string());
        }
        None
    }

    /// Handle MySQL unsigned integer types (raw_type already uppercased)
    fn handle_unsigned_integer_type(
        &self,
        row: &sqlx::mysql::MySqlRow,
        column_index: usize,
        raw_type: &str,
    ) -> Option<String> {
        if raw_type.contains("TINYINT")
            && let Ok(Some(v)) = row.try_get::<Option<u8>, _>(column_index)
        {
            return Some(v.to_string());
        }
        if raw_type.contains("SMALLINT")
            && let Ok(Some(v)) = row.try_get::<Option<u16>, _>(column_index)
        {
            return Some(v.to_string());
        }
        if raw_type.contains("MEDIUMINT")
            && let Ok(Some(v)) = row.try_get::<Option<u32>, _>(column_index)
        {
            return Some(v.to_string());
        }
        if raw_type.contains("BIGINT")
            && let Ok(Some(v)) = row.try_get::<Option<u64>, _>(column_index)
        {
            return Some(v.to_string());
        }

        // Fallback
        if let Ok(Some(v)) = row.try_get::<Option<u64>, _>(column_index) {
            return Some(v.to_string());
        }
        None
    }

    /// Handle MySQL numeric types using the raw type name (already uppercased)
    fn handle_numeric_type(
        &self,
        row: &sqlx::mysql::MySqlRow,
        column_index: usize,
        raw_type: &str,
    ) -> Option<String> {
        // MySQL sends a DECIMAL as its digits in both protocols, so they are
        // read as they come. `rust_decimal` holds 28 digits and a DECIMAL up
        // to 65, and sqlx's type check would refuse reading it as text.
        if (raw_type.contains("DECIMAL") || raw_type.contains("NUMERIC"))
            && let Ok(value) = row.try_get_unchecked::<Option<String>, _>(column_index)
        {
            return value;
        }

        // FLOAT
        if raw_type.contains("FLOAT")
            && let Ok(Some(v)) = row.try_get::<Option<f32>, _>(column_index)
        {
            return Some(v.to_string());
        }

        // DOUBLE, REAL
        if (raw_type.contains("DOUBLE") || raw_type.contains("REAL"))
            && let Ok(Some(v)) = row.try_get::<Option<f64>, _>(column_index)
        {
            return Some(v.to_string());
        }

        // Fallback: try decimal then f64
        if let Ok(Some(v)) = row.try_get::<Option<rust_decimal::Decimal>, _>(column_index) {
            return Some(v.to_string());
        }
        if let Ok(Some(v)) = row.try_get::<Option<f64>, _>(column_index) {
            return Some(v.to_string());
        }
        None
    }

    /// Handle MySQL datetime types using the raw type name (already uppercased)
    fn handle_datetime_type(
        &self,
        row: &sqlx::mysql::MySqlRow,
        column_index: usize,
        raw_type: &str,
    ) -> Option<String> {
        // DATE
        if raw_type.contains("DATE")
            && !raw_type.contains("DATETIME")
            && let Ok(Some(v)) = row.try_get::<Option<chrono::NaiveDate>, _>(column_index)
        {
            return Some(v.format("%Y-%m-%d").to_string());
        }

        // TIME is a duration, from -838:59:59 to 838:59:59, which
        // `NaiveTime` cannot hold.
        if raw_type.contains("TIME")
            && !raw_type.contains("DATETIME")
            && !raw_type.contains("TIMESTAMP")
            && let Ok(Some(v)) =
                row.try_get::<Option<sqlx::mysql::types::MySqlTime>, _>(column_index)
        {
            return Some(format_mysql_time(&v));
        }

        // DATETIME, TIMESTAMP — sqlx decodes TIMESTAMP as DateTime<Utc>
        // (since TIMESTAMP is stored as UTC), and DATETIME as NaiveDateTime.
        if raw_type.contains("TIMESTAMP")
            && let Ok(Some(v)) =
                row.try_get::<Option<chrono::DateTime<chrono::Utc>>, _>(column_index)
        {
            return Some(v.format("%Y-%m-%d %H:%M:%S%.f").to_string());
        }
        if raw_type.contains("DATETIME")
            && let Ok(Some(v)) = row.try_get::<Option<chrono::NaiveDateTime>, _>(column_index)
        {
            return Some(v.format("%Y-%m-%d %H:%M:%S%.f").to_string());
        }

        // YEAR — sqlx may decode as u16, i16, i32, or u32 depending on driver version.
        if raw_type.contains("YEAR") {
            if let Ok(Some(v)) = row.try_get::<Option<u16>, _>(column_index) {
                return Some(v.to_string());
            }
            if let Ok(Some(v)) = row.try_get::<Option<i16>, _>(column_index) {
                return Some(v.to_string());
            }
            if let Ok(Some(v)) = row.try_get::<Option<i32>, _>(column_index) {
                return Some(v.to_string());
            }
        }

        // Fallback: try string conversion
        if let Ok(Some(v)) = row.try_get::<Option<String>, _>(column_index) {
            return Some(v);
        }
        None
    }

    /// Convert MySQL row value to Option<String> (None = SQL NULL)
    pub fn convert_row_value_to_string(
        &self,
        row: &sqlx::mysql::MySqlRow,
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
            .map(|s| s.to_uppercase())
            .unwrap_or_default();

        let decoded = match column_type {
            ColumnType::Integer => self.handle_integer_type(row, column_index, &raw_type),
            ColumnType::UnsignedInteger => {
                self.handle_unsigned_integer_type(row, column_index, &raw_type)
            }
            ColumnType::Numeric => self.handle_numeric_type(row, column_index, &raw_type),
            ColumnType::Boolean => {
                if let Ok(Some(v)) = row.try_get::<Option<bool>, _>(column_index) {
                    return Some(if v { "true" } else { "false" }.to_string());
                }
                None
            }
            ColumnType::DateTime => self.handle_datetime_type(row, column_index, &raw_type),
            ColumnType::Text => {
                if let Ok(v) = row.try_get::<Option<String>, _>(column_index) {
                    return v;
                }
                None
            }
            ColumnType::Json => {
                if let Ok(v) = row.try_get::<Option<String>, _>(column_index) {
                    return v;
                }
                None
            }
            ColumnType::Binary => {
                if let Ok(Some(v)) = row.try_get::<Option<Vec<u8>>, _>(column_index) {
                    return Some(blanco_core::binary::encode(&v));
                }
                None
            }
            // BIT(n) holds n bits, which sqlx's bool decoding reduces to
            // whether any is set.
            ColumnType::Unknown if raw_type.starts_with("BIT") => row
                .try_get_unchecked::<Option<u64>, _>(column_index)
                .ok()
                .flatten()
                .map(|v| v.to_string()),
            ColumnType::Unknown => {
                // Fallback for unknown types
                if let Ok(Some(v)) = row.try_get::<Option<bool>, _>(column_index) {
                    return Some(if v { "true" } else { "false" }.to_string());
                }
                if let Ok(Some(v)) = row.try_get::<Option<i64>, _>(column_index) {
                    return Some(v.to_string());
                }
                if let Ok(Some(v)) = row.try_get::<Option<f64>, _>(column_index) {
                    return Some(v.to_string());
                }
                if let Ok(v) = row.try_get::<Option<String>, _>(column_index) {
                    return v;
                }
                None
            }
            _ => None,
        };
        if decoded.is_some() {
            return decoded;
        }
        // A value no decoder above takes (zero dates, GEOMETRY, a type sqlx
        // does not know) is shown as the server sent it, never as NULL.
        raw_value_text(row, column_index, column_type, &raw_type)
    }
}

/// The bytes of a value as text: the server's own text on the text protocol,
/// `0x` hex when they are not UTF-8. `None` only for SQL NULL.
fn raw_value_text(
    row: &sqlx::mysql::MySqlRow,
    column_index: usize,
    column_type: ColumnType,
    raw_type: &str,
) -> Option<String> {
    // Read without `Option`, since sqlx takes a zero date in the binary
    // protocol (a length byte of 0) for NULL. Only a value without bytes
    // fails to decode as them.
    match row.try_get_unchecked::<Vec<u8>, _>(column_index) {
        Ok(bytes)
            if column_type == ColumnType::DateTime
                && let Some(text) = binary_date_text(
                    &bytes,
                    raw_type.contains("DATETIME") || raw_type.contains("TIMESTAMP"),
                ) =>
        {
            Some(text)
        }
        Ok(bytes) => Some(match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => blanco_core::binary::encode(error.as_bytes()),
        }),
        Err(_)
            if row
                .try_get_raw(column_index)
                .is_ok_and(|value| sqlx::ValueRef::is_null(&value)) =>
        {
            None
        }
        Err(error) => Some(format!("[!{raw_type}: cannot read raw value: {error}]")),
    }
}

/// A DATE, DATETIME or TIMESTAMP in the binary protocol's layout, which
/// chrono cannot hold when a part is zero (`2024-00-00`), written as the text
/// protocol writes it. The layout is a length byte (0, 4, 7 or 11), then as
/// many bytes of year (two, little endian), month, day, hour, minute, second
/// and microseconds (four), the parts left out being zero. Text starts with
/// a digit, so it is never taken for one.
fn binary_date_text(bytes: &[u8], with_time: bool) -> Option<String> {
    let (&length, parts) = bytes.split_first()?;
    if usize::from(length) != parts.len() || !matches!(length, 0 | 4 | 7 | 11) {
        return None;
    }
    let part = |index: usize| parts.get(index).copied().unwrap_or_default();
    let year = u16::from_le_bytes([part(0), part(1)]);
    let mut text = format!("{year:04}-{:02}-{:02}", part(2), part(3));
    if with_time {
        text.push_str(&format!(" {:02}:{:02}:{:02}", part(4), part(5), part(6)));
        let microseconds = u32::from_le_bytes([part(7), part(8), part(9), part(10)]);
        if microseconds != 0 {
            text.push_str(&format!(".{microseconds:06}"));
        }
    }
    Some(text)
}

/// A TIME value as MySQL writes it: at least two hour digits, a sign when
/// negative and microseconds when there are any.
fn format_mysql_time(time: &sqlx::mysql::types::MySqlTime) -> String {
    let sign = if time.is_negative() { "-" } else { "" };
    let mut text = format!(
        "{sign}{:02}:{:02}:{:02}",
        time.hours(),
        time.minutes(),
        time.seconds()
    );
    if time.microseconds() != 0 {
        text.push_str(&format!(".{:06}", time.microseconds()));
    }
    text
}

/// The id of the session `connection` is, which a run cancelled from another
/// connection is found by. `None` leaves runs on it uncancellable, which is
/// logged rather than failing the connection.
async fn read_session_id(connection: &mut sqlx::MySqlConnection) -> Option<String> {
    let query = DatabaseType::MySQL.dialect().own_session_id_query()?;
    match sqlx::query_scalar::<_, String>(query)
        .fetch_one(connection)
        .await
    {
        Ok(id) => Some(id),
        Err(error) => {
            tracing::warn!("Could not read the session id, so runs cannot be cancelled: {error}");
            None
        }
    }
}
