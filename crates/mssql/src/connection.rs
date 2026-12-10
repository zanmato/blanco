use anyhow::Result;
use async_trait::async_trait;
use blanco_core::{
    ColumnInfo, Connection, FunctionSignatureInfo, QueryResult, QueryTiming, StatementTimer,
    connection_trait::{
        ColumnType, DatabaseSchemaResult, EntityType, ForeignKeyInfo, InboundForeignKey, IndexInfo,
        ObjectKind, PaginationInfo, QueryableEntity, TableSchemaInfo,
    },
};
use futures::{Stream, TryStreamExt};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tiberius::{AuthMethod, Client, Config as TiberiusConfig, Query, QueryItem, Row};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use crate::schema;

/// A live tiberius client over a tokio TCP stream (tiberius speaks futures-io,
/// so the stream is adapted with tokio-util's compat shim).
type MssqlClient = Client<Compat<TcpStream>>;

/// A batch running on a database's client. Stop and the query timeout drop
/// the run, and the client would stay cached halfway through its reply with
/// the batch still running on the server. Dropped before the server answered,
/// it drops the client too: SQL Server stops a batch whose connection closed,
/// and the next run connects again.
struct RunningBatch {
    guard: OwnedMutexGuard<Option<MssqlClient>>,
    finished: bool,
}

impl RunningBatch {
    fn client(&mut self) -> &mut MssqlClient {
        self.guard
            .as_mut()
            .expect("client established before the batch started")
    }

    /// The server has answered, with results or an error.
    fn finish(&mut self) -> &mut Option<MssqlClient> {
        self.finished = true;
        &mut self.guard
    }
}

impl Drop for RunningBatch {
    fn drop(&mut self) {
        if !self.finished {
            *self.guard = None;
        }
    }
}

/// Run a batch and collect its result sets, timing each one. A set starts
/// with its metadata and ends at the last message it got, since the stream
/// only shows where a set ended when the next one begins. Unlike
/// `into_results`, which buffers everything, this sees each row arrive.
async fn timed_results(
    client: &mut MssqlClient,
    sql: &str,
) -> Result<Vec<(Vec<Row>, QueryTiming)>, tiberius::error::Error> {
    let mut timer = StatementTimer::start();
    let mut stream = client.simple_query(sql).await?;
    let mut last_message = Instant::now();
    let mut results = Vec::new();
    let mut current: Option<Vec<Row>> = None;
    while let Some(item) = stream.try_next().await? {
        let received = Instant::now();
        match item {
            QueryItem::Metadata(_) => {
                if let Some(rows) = current.take() {
                    results.push((rows, timer.finish_at(last_message)));
                    timer = StatementTimer::started_at(last_message);
                }
                current = Some(Vec::new());
            }
            QueryItem::Row(row) => {
                timer.row();
                current.get_or_insert_with(Vec::new).push(row);
            }
        }
        last_message = received;
    }
    if let Some(rows) = current {
        results.push((rows, timer.finish_at(last_message)));
    }
    Ok(results)
}

/// Run a script batch by batch, split on its `GO` lines. Like SSMS, a batch
/// that fails does not stop the ones after it, so a closing batch such as
/// `SET SHOWPLAN_ALL OFF` always runs. The first failure is returned once
/// every batch has run. A lost connection stops at once.
async fn run_batches(
    client: &mut MssqlClient,
    sql: &str,
) -> Result<Vec<(Vec<Row>, QueryTiming)>, tiberius::error::Error> {
    let mut results = Vec::new();
    let mut first_error = None;
    for batch in crate::batches::split_batches(sql) {
        for _ in 0..batch.count {
            match timed_results(client, &batch.sql).await {
                Ok(sets) => results.extend(sets),
                Err(error) if is_connection_lost(&error) => return Err(error),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(results),
    }
}

/// Cap on SQL Server connection redirects (`Error::Routing`, used by named
/// instances / Azure gateways) before giving up.
const MAX_ROUTING_REDIRECTS: usize = 2;

/// Whether a tiberius error means the connection is no longer usable and the
/// cached client should be dropped. `Server` errors are SQL-level (bad query,
/// permission, ...) and leave the connection healthy; everything else
/// (I/O, protocol, TLS) indicates a dead transport.
/// Run a transaction control statement (`BEGIN`/`COMMIT`/`ROLLBACK
/// TRANSACTION`) as a plain batch. `Query::execute` would wrap it in
/// `sp_executesql`, and SQL Server refuses a transaction count that changes
/// inside a procedure (error 266). Draining the stream with `into_results`
/// ends the client borrow before the caller touches the slot again.
async fn control_statement(
    client: &mut MssqlClient,
    sql: &str,
) -> Result<(), tiberius::error::Error> {
    client.simple_query(sql).await?.into_results().await?;
    Ok(())
}

fn is_connection_lost(error: &tiberius::error::Error) -> bool {
    !matches!(error, tiberius::error::Error::Server(_))
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct MssqlServerKey {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub trust_cert: bool,
    pub encrypt: bool,
}

pub struct MssqlConnection {
    /// One lazily-established client per database. The outer mutex guards the
    /// map; each inner mutex serializes access to a single client (a tiberius
    /// client cannot run concurrent queries) and lets a broken client be
    /// transparently replaced on the next use.
    clients: Arc<Mutex<HashMap<String, Arc<Mutex<Option<MssqlClient>>>>>>,
    server_key: MssqlServerKey,
    password: String,
    display_name: String,
    initial_database: Option<String>,
}

impl MssqlConnection {
    pub fn from_connection_string(connection_string: &str) -> Result<Self> {
        let parsed = url::Url::parse(connection_string)
            .map_err(|e| anyhow::anyhow!(t!("mssql.invalid_url", error = e)))?;

        let scheme = parsed.scheme();
        if scheme != "mssql" && scheme != "sqlserver" {
            return Err(anyhow::anyhow!(t!("mssql.invalid_scheme", scheme = scheme)));
        }

        let host = parsed.host_str().unwrap_or("localhost").to_string();
        let port = parsed.port().unwrap_or(1433);
        // `url` hands back the user name, password and database as they are
        // written in the URL, percent encoded.
        let decode = |text: &str| -> String {
            percent_encoding::percent_decode_str(text)
                .decode_utf8_lossy()
                .into_owned()
        };
        let username = decode(parsed.username());
        let password = decode(parsed.password().unwrap_or(""));

        if username.is_empty() {
            return Err(anyhow::anyhow!(t!("mssql.username_required")));
        }

        let database = decode(parsed.path().trim_start_matches('/'));
        let initial_database = if database.is_empty() {
            None
        } else {
            Some(database)
        };

        let trust_cert = parsed.query_pairs().any(|(k, v)| {
            (k == "trust_cert" || k == "trustServerCertificate") && (v == "true" || v == "yes")
        });
        let encrypt = parsed
            .query_pairs()
            .find(|(k, _)| k == "encrypt")
            .map(|(_, v)| v == "true" || v == "yes" || v == "mandatory")
            .unwrap_or(false);

        let display_name = format!("{username}@{host}:{port}");

        Ok(Self {
            clients: Arc::new(Mutex::new(HashMap::new())),
            server_key: MssqlServerKey {
                host,
                port,
                username,
                trust_cert,
                encrypt,
            },
            password,
            display_name,
            initial_database,
        })
    }

    fn build_tiberius_config(&self, database: Option<&str>) -> TiberiusConfig {
        let mut config = TiberiusConfig::new();
        config.host(&self.server_key.host);
        config.port(self.server_key.port);
        config.authentication(AuthMethod::sql_server(
            &self.server_key.username,
            &self.password,
        ));
        if self.server_key.trust_cert {
            config.trust_cert();
        }
        config.encryption(if self.server_key.encrypt {
            tiberius::EncryptionLevel::Required
        } else {
            tiberius::EncryptionLevel::Off
        });

        if let Some(db) = database.or(self.initial_database.as_deref()) {
            config.database(db);
        }
        // Blanco bounds connecting with its connect timeout and a run with
        // the query timeout setting. tiberius' own limits, 15 seconds for the
        // handshake and 30 seconds of silence while reading results, would
        // fail a long query the user allowed to run.
        config.handshake_timeout(None);
        config.command_timeout(None);

        config
    }

    fn resolve_database(&self, database: Option<&str>) -> String {
        database
            .or(self.initial_database.as_deref())
            .unwrap_or("master")
            .to_string()
    }

    /// Open a fresh tiberius connection for `database`, following SQL Server
    /// connection redirects (named instances / Azure) up to a small bound.
    async fn establish(&self, database: Option<&str>) -> Result<MssqlClient> {
        let mut redirect: Option<(String, u16)> = None;
        for _ in 0..=MAX_ROUTING_REDIRECTS {
            let mut config = self.build_tiberius_config(database);
            if let Some((host, port)) = &redirect {
                config.host(host);
                config.port(*port);
            }
            let addr = config.get_addr();

            let tcp = TcpStream::connect(&addr).await.map_err(|e| {
                anyhow::anyhow!(t!(
                    "mssql.connect_address_failed",
                    address = addr,
                    error = e
                ))
            })?;
            tcp.set_nodelay(true).ok();

            match Client::connect(config, tcp.compat_write()).await {
                Ok(client) => return Ok(client),
                Err(tiberius::error::Error::Routing { host, port }) => {
                    redirect = Some((host, port));
                }
                Err(e) => return Err(anyhow::anyhow!(t!("mssql.connect_failed", error = e))),
            }
        }
        Err(anyhow::anyhow!(t!(
            "mssql.too_many_redirects",
            attempts = MAX_ROUTING_REDIRECTS
        )))
    }

    /// Lock `database`'s client, connecting it if needed, for a batch whose
    /// client is dropped if the batch is.
    async fn start_batch(&self, database: Option<&str>) -> Result<RunningBatch> {
        let mut guard = self.client_slot(database).await.lock_owned().await;
        if guard.is_none() {
            *guard = Some(self.establish(database).await?);
        }
        Ok(RunningBatch {
            guard,
            finished: false,
        })
    }

    /// Get (creating if needed) the per-database client slot. The returned slot
    /// may hold `None` until first use; callers lock it and establish on demand.
    async fn client_slot(&self, database: Option<&str>) -> Arc<Mutex<Option<MssqlClient>>> {
        let db = self.resolve_database(database);
        let mut clients = self.clients.lock().await;
        clients
            .entry(db)
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone()
    }

    fn column_value_to_string(
        row: &Row,
        col_index: usize,
        col_type: &ColumnType,
    ) -> Option<String> {
        // Always use `try_get`, never `get`: tiberius' `get` *panics* on a
        // Rust/SQL type mismatch, and SQL Server's integer/temporal types map to
        // several distinct Rust types (INT->i32, BIGINT->i64, DATE->NaiveDate,
        // ...). We therefore probe the plausible representations in turn.
        let try_str = |index: usize| -> Option<String> {
            row.try_get::<&str, _>(index)
                .ok()
                .flatten()
                .map(String::from)
        };

        match col_type {
            ColumnType::Boolean => row
                .try_get::<bool, _>(col_index)
                .ok()
                .flatten()
                .map(|v| v.to_string()),
            ColumnType::Integer | ColumnType::UnsignedInteger => row
                .try_get::<i32, _>(col_index)
                .ok()
                .flatten()
                .map(|v| v.to_string())
                .or_else(|| {
                    row.try_get::<i64, _>(col_index)
                        .ok()
                        .flatten()
                        .map(|v| v.to_string())
                })
                .or_else(|| {
                    row.try_get::<i16, _>(col_index)
                        .ok()
                        .flatten()
                        .map(|v| v.to_string())
                })
                .or_else(|| {
                    row.try_get::<u8, _>(col_index)
                        .ok()
                        .flatten()
                        .map(|v| v.to_string())
                }),
            // tiberius' own `Numeric` holds every DECIMAL(38). Its conversion
            // to `rust_decimal` panics beyond 28 digits of scale.
            ColumnType::Numeric => row
                .try_get::<tiberius::numeric::Numeric, _>(col_index)
                .ok()
                .flatten()
                .map(|v| numeric_text(v.value(), v.scale()))
                .or_else(|| {
                    row.try_get::<f64, _>(col_index)
                        .ok()
                        .flatten()
                        .map(|v| v.to_string())
                })
                .or_else(|| {
                    row.try_get::<f32, _>(col_index)
                        .ok()
                        .flatten()
                        .map(|v| v.to_string())
                }),
            ColumnType::Uuid => row
                .try_get::<uuid::Uuid, _>(col_index)
                .ok()
                .flatten()
                .map(|v| v.to_string()),
            ColumnType::DateTime => row
                .try_get::<chrono::NaiveDateTime, _>(col_index)
                .ok()
                .flatten()
                .map(|v| v.to_string())
                .or_else(|| {
                    row.try_get::<chrono::NaiveDate, _>(col_index)
                        .ok()
                        .flatten()
                        .map(|v| v.to_string())
                })
                .or_else(|| {
                    row.try_get::<chrono::NaiveTime, _>(col_index)
                        .ok()
                        .flatten()
                        .map(|v| v.to_string())
                })
                .or_else(|| {
                    row.try_get::<chrono::DateTime<chrono::FixedOffset>, _>(col_index)
                        .ok()
                        .flatten()
                        .map(|v| v.to_string())
                }),
            ColumnType::Binary => row
                .try_get::<&[u8], _>(col_index)
                .ok()
                .flatten()
                .map(blanco_core::binary::encode),
            ColumnType::Unknown => row
                .cells()
                .nth(col_index)
                .and_then(|(_, data)| column_data_text(data)),
            _ => try_str(col_index),
        }
    }

    pub fn map_mssql_type(type_name: &str) -> ColumnType {
        blanco_core::DatabaseType::MsSql
            .dialect()
            .column_type(type_name)
    }

    fn map_tiberius_column_type(ct: tiberius::ColumnType) -> ColumnType {
        use tiberius::ColumnType as TC;
        match ct {
            TC::Bit | TC::Bitn => ColumnType::Boolean,
            TC::Int1 | TC::Int2 | TC::Int4 | TC::Int8 | TC::Intn => ColumnType::Integer,
            TC::Float4 | TC::Float8 | TC::Floatn | TC::Decimaln | TC::Numericn => {
                ColumnType::Numeric
            }
            TC::Money | TC::Money4 => ColumnType::Numeric,
            TC::Datetime4
            | TC::Datetime
            | TC::Datetimen
            | TC::Datetime2
            | TC::DatetimeOffsetn
            | TC::Daten
            | TC::Timen => ColumnType::DateTime,
            TC::Guid => ColumnType::Uuid,
            TC::BigVarChar
            | TC::BigChar
            | TC::NVarchar
            | TC::NChar
            | TC::Text
            | TC::NText
            | TC::Xml => ColumnType::Text,
            TC::BigVarBin | TC::BigBinary | TC::Image => ColumnType::Binary,
            TC::Udt | TC::SSVariant | TC::Null => ColumnType::Unknown,
        }
    }
}

impl Clone for MssqlConnection {
    fn clone(&self) -> Self {
        Self {
            clients: Arc::clone(&self.clients),
            server_key: self.server_key.clone(),
            password: self.password.clone(),
            display_name: self.display_name.clone(),
            initial_database: self.initial_database.clone(),
        }
    }
}

impl MssqlConnection {
    /// The names listed by the query `query` builds from the schema (`dbo`
    /// when none is given) written as a string literal. The client takes no
    /// bind parameters, hence the literal.
    async fn list_schema_names(
        &self,
        schema: Option<&str>,
        query: impl FnOnce(&str) -> String,
    ) -> Result<Vec<String>> {
        let schema = self
            .database_type()
            .dialect()
            .string_literal(schema.unwrap_or("dbo"));
        Ok(self
            .execute_query(&query(&schema), self.initial_database.as_deref(), None)
            .await?
            .into_first_column())
    }

    async fn fetch_inbound_foreign_keys(
        &self,
        database_name: Option<&str>,
        tables: &[TableSchemaInfo],
    ) -> Result<HashMap<(String, String), Vec<InboundForeignKey>>> {
        if tables.is_empty() {
            return Ok(HashMap::new());
        }

        let pairs: Vec<String> = tables
            .iter()
            .map(|t| {
                format!(
                    "('{}', '{}')",
                    t.schema.replace('\'', "''"),
                    t.name.replace('\'', "''"),
                )
            })
            .collect();
        let pair_list = pairs.join(",");

        let sql = format!(
            r#"
            WITH targets(schema_name, table_name) AS (
                SELECT v.schema_name, v.table_name FROM (VALUES {pair_list}) AS v(schema_name, table_name)
            )
            SELECT
                ts.name           AS target_schema,
                tt.name           AS target_table,
                tc.name           AS target_column,
                ss.name + '.' + st.name AS from_table,
                sc.name           AS from_column,
                fk.name           AS constraint_name
            FROM sys.foreign_keys fk
            JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id
            JOIN sys.tables st  ON st.object_id = fkc.parent_object_id
            JOIN sys.schemas ss ON ss.schema_id = st.schema_id
            JOIN sys.columns sc ON sc.object_id = fkc.parent_object_id AND sc.column_id = fkc.parent_column_id
            JOIN sys.tables tt  ON tt.object_id = fkc.referenced_object_id
            JOIN sys.schemas ts ON ts.schema_id = tt.schema_id
            JOIN sys.columns tc ON tc.object_id = fkc.referenced_object_id AND tc.column_id = fkc.referenced_column_id
            JOIN targets t ON t.schema_name = ts.name AND t.table_name = tt.name
            ORDER BY ts.name, tt.name, ss.name, st.name, fkc.constraint_column_id
            "#
        );

        let result = self.execute_query(&sql, database_name, None).await?;
        let mut map: HashMap<(String, String), Vec<InboundForeignKey>> = HashMap::new();
        for row in result.rows {
            if row.len() >= 6 {
                let target_schema = row[0].clone().unwrap_or_default();
                let target_table = row[1].clone().unwrap_or_default();
                let target_column = row[2].clone().unwrap_or_default();
                let from_table = row[3].clone().unwrap_or_default();
                let from_column = row[4].clone().unwrap_or_default();
                let constraint_name = row[5].clone().filter(|s| !s.is_empty());
                map.entry((target_schema, target_table))
                    .or_default()
                    .push(InboundForeignKey {
                        from_table,
                        from_column,
                        to_column: target_column,
                        constraint_name,
                    });
            }
        }
        Ok(map)
    }
}

#[async_trait]
impl Connection for MssqlConnection {
    fn database_type(&self) -> blanco_core::DatabaseType {
        blanco_core::DatabaseType::MsSql
    }

    fn get_display_name(&self) -> String {
        self.display_name.clone()
    }

    fn supports_schemas(&self) -> bool {
        true
    }

    async fn connect(&mut self, _connection_string: &str) -> Result<()> {
        let mut client = self
            .establish(None)
            .await
            .map_err(|e| anyhow::anyhow!(t!("mssql.connection_test_failed", error = e)))?;
        client
            .simple_query("SELECT 1")
            .await
            .map_err(|e| anyhow::anyhow!(t!("mssql.connection_test_failed", error = e)))?;
        tracing::info!(
            "Connected to SQL Server at {}:{}",
            self.server_key.host,
            self.server_key.port
        );
        Ok(())
    }

    async fn ping(&self) -> Result<()> {
        // A throwaway connection surfaces the real login error immediately and
        // bounds the attempt with the configured connect timeout.
        let timeout = blanco_core::connect_timeout();

        let mut client = tokio::time::timeout(timeout, self.establish(None))
            .await
            .map_err(|_| {
                anyhow::anyhow!(t!("mssql.connect_timed_out", seconds = timeout.as_secs()))
            })??;

        client
            .simple_query("SELECT 1")
            .await
            .map_err(|e| anyhow::anyhow!(t!("mssql.connection_check_failed", error = e)))?;

        Ok(())
    }

    async fn close(&self) -> Result<()> {
        let slots: Vec<_> = self
            .clients
            .lock()
            .await
            .drain()
            .map(|(_, slot)| slot)
            .collect();
        for slot in slots {
            if let Some(client) = slot.lock().await.take() {
                client
                    .close()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to close the SQL Server client: {e}"))?;
            }
        }
        Ok(())
    }

    async fn execute_query(
        &self,
        query: &str,
        database_name: Option<&str>,
        _parameters: Option<&[String]>,
    ) -> Result<QueryResult> {
        let mut batch = self.start_batch(database_name).await?;
        let outcome = run_batches(batch.client(), query).await;
        let slot = batch.finish();
        let result_sets = match outcome {
            Ok(result_sets) => result_sets,
            Err(error) => {
                if is_connection_lost(&error) {
                    *slot = None;
                }
                return Err(anyhow::anyhow!(t!("mssql.query_error", error = error)));
            }
        };
        drop(batch);
        let timing = QueryTiming::sum(result_sets.iter().map(|(_, timing)| *timing));

        let mut columns: Vec<String> = Vec::new();
        let mut column_types: Vec<ColumnType> = Vec::new();
        let mut rows: Vec<Vec<Option<String>>> = Vec::new();

        for (result_set, _) in &result_sets {
            if let Some(first_row) = result_set.first()
                && columns.is_empty()
            {
                for col in first_row.columns() {
                    columns.push(col.name().to_string());
                    column_types.push(Self::map_tiberius_column_type(col.column_type()));
                }
            }

            for row in result_set {
                let values: Vec<Option<String>> = column_types
                    .iter()
                    .enumerate()
                    .map(|(i, ct)| Self::column_value_to_string(row, i, ct))
                    .collect();
                rows.push(values);
            }
        }

        let rows_affected = rows.len() as u64;
        let query_text = query.to_string();

        Ok(QueryResult {
            columns,
            column_types,
            rows,
            rows_affected,
            query_text: Some(query_text),
            timing,
            is_error: false,
            table_name: None,
            connection_id: None,
            table_columns: None,
        })
    }

    async fn describe_query_columns(
        &self,
        query: &str,
        database_name: Option<&str>,
    ) -> Result<(Vec<String>, Vec<ColumnType>)> {
        let slot = self.client_slot(database_name).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            *guard = Some(self.establish(database_name).await?);
        }
        let client = guard.as_mut().expect("client established above");

        // sp_describe_first_result_set compiles the batch without running it,
        // unlike `query`, which would execute the statement a second time.
        let rows = match async {
            let stream = client
                .query(
                    "EXEC sp_describe_first_result_set @tsql = @P1, @params = NULL, @browse_information_mode = 0",
                    &[&query],
                )
                .await?;
            stream.into_first_result().await
        }
        .await
        {
            Ok(rows) => rows,
            Err(error) => {
                if is_connection_lost(&error) {
                    *guard = None;
                }
                return Err(anyhow::anyhow!(t!("mssql.describe_error", error = error)));
            }
        };
        drop(guard);

        let mut columns = Vec::with_capacity(rows.len());
        let mut column_types = Vec::with_capacity(rows.len());
        for row in &rows {
            if row.try_get::<bool, _>("is_hidden")?.unwrap_or(false) {
                continue;
            }
            let name = row.try_get::<&str, _>("name")?.unwrap_or_default();
            let type_name = row
                .try_get::<&str, _>("system_type_name")?
                .unwrap_or_default();
            columns.push(name.to_string());
            column_types.push(Self::map_mssql_type(type_name));
        }
        Ok((columns, column_types))
    }

    async fn execute_script(
        &self,
        query: &str,
        database_name: Option<&str>,
    ) -> Result<Vec<QueryResult>> {
        let mut batch = self.start_batch(database_name).await?;
        let outcome = run_batches(batch.client(), query).await;
        let slot = batch.finish();
        let result_sets = match outcome {
            Ok(result_sets) => result_sets,
            Err(error) => {
                if is_connection_lost(&error) {
                    *slot = None;
                }
                return Err(anyhow::anyhow!(t!("mssql.query_error", error = error)));
            }
        };
        drop(batch);

        let mut out: Vec<QueryResult> = Vec::with_capacity(result_sets.len());
        for (result_set, timing) in result_sets {
            let mut columns: Vec<String> = Vec::new();
            let mut column_types: Vec<ColumnType> = Vec::new();
            if let Some(first_row) = result_set.first() {
                for col in first_row.columns() {
                    columns.push(col.name().to_string());
                    column_types.push(Self::map_tiberius_column_type(col.column_type()));
                }
            }
            let mut rows: Vec<Vec<Option<String>>> = Vec::with_capacity(result_set.len());
            for row in &result_set {
                let values: Vec<Option<String>> = column_types
                    .iter()
                    .enumerate()
                    .map(|(i, ct)| Self::column_value_to_string(row, i, ct))
                    .collect();
                rows.push(values);
            }
            let rows_affected = rows.len() as u64;
            out.push(QueryResult {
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
            });
        }
        Ok(out)
    }

    async fn execute_write(
        &self,
        query: &str,
        database_name: Option<&str>,
        parameters: &[Option<String>],
    ) -> Result<u64> {
        let slot = self.client_slot(database_name).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            *guard = Some(self.establish(database_name).await?);
        }
        let client = guard.as_mut().expect("client established above");

        let mut q = Query::new(query);
        for param in parameters {
            match param {
                Some(val) => q.bind(val.as_str()),
                None => q.bind(Option::<&str>::None),
            }
        }

        match q.execute(client).await {
            Ok(result) => Ok(result.total()),
            Err(error) => {
                if is_connection_lost(&error) {
                    *guard = None;
                }
                Err(anyhow::anyhow!(t!("mssql.write_error", error = error)))
            }
        }
    }

    async fn execute_operations_transactional(
        &self,
        operations: &[blanco_core::WriteOperation],
        database_name: Option<&str>,
    ) -> Result<blanco_core::BatchOutcome, blanco_core::BatchFailure> {
        use blanco_core::{BatchFailure, BatchOutcome};

        let slot = self.client_slot(database_name).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            match self.establish(database_name).await {
                Ok(client) => *guard = Some(client),
                Err(error) => return Err(BatchFailure::atomic(error)),
            }
        }
        let client = guard.as_mut().expect("client established above");

        if let Err(error) = control_statement(client, "BEGIN TRANSACTION").await {
            let lost = is_connection_lost(&error);
            let failure =
                BatchFailure::atomic(anyhow::anyhow!(t!("mssql.begin_error", error = error)));
            if lost {
                *guard = None;
            }
            return Err(failure);
        }

        let client = guard.as_mut().expect("client established above");
        let mut outcome = BatchOutcome::default();
        let mut failed: Option<(anyhow::Error, bool)> = None;
        for operation in operations {
            let mut query = Query::new(operation.sql.as_str());
            for parameter in &operation.parameters {
                match parameter {
                    Some(value) => query.bind(value.as_str()),
                    None => query.bind(Option::<&str>::None),
                }
            }
            match query.execute(client).await {
                Ok(result) => {
                    outcome.rows_affected += result.total();
                    outcome.operations_executed += 1;
                }
                Err(error) => {
                    let lost = is_connection_lost(&error);
                    failed = Some((
                        anyhow::anyhow!(t!("mssql.operation_error", error = error)),
                        lost,
                    ));
                    break;
                }
            }
        }

        if let Some((error, lost)) = failed {
            // Roll the whole batch back so nothing is applied. Skip it when the
            // connection is gone (the rollback would fail too); dropping the
            // client discards the aborted transaction.
            if !lost
                && let Err(rollback_error) = control_statement(client, "ROLLBACK TRANSACTION").await
            {
                tracing::warn!("MSSQL rollback failed: {rollback_error}");
            }
            if lost {
                *guard = None;
            }
            return Err(BatchFailure::atomic(error));
        }

        let client = guard.as_mut().expect("client established above");
        if let Err(error) = control_statement(client, "COMMIT TRANSACTION").await {
            let lost = is_connection_lost(&error);
            let failure =
                BatchFailure::atomic(anyhow::anyhow!(t!("mssql.commit_error", error = error)));
            if lost {
                *guard = None;
            }
            return Err(failure);
        }

        Ok(outcome)
    }

    async fn execute_query_stream_rows(
        &self,
        query: &str,
        database_name: Option<&str>,
    ) -> Result<(
        Vec<String>,
        Vec<ColumnType>,
        Box<dyn Stream<Item = Result<Vec<Option<String>>>> + Send + Unpin>,
    )> {
        let result = self.execute_query(query, database_name, None).await?;
        let stream = futures::stream::iter(result.rows.into_iter().map(Ok));
        Ok((result.columns, result.column_types, Box::new(stream)))
    }

    async fn get_databases(&self) -> Result<Vec<String>> {
        let result = self
            .execute_query(
                "SELECT name FROM sys.databases WHERE database_id > 4 ORDER BY name",
                self.initial_database.as_deref(),
                None,
            )
            .await?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|mut row| row.pop().flatten())
            .collect())
    }

    async fn get_schemas(&self) -> Result<Vec<String>> {
        // Ids 16384 to 16399 are reserved for the schemas SQL Server creates
        // for its fixed database roles (db_owner, db_datareader, ...), which
        // hold no objects. Their owner says nothing: a user's schema may be
        // owned by db_owner too.
        let result = self
            .execute_query(
                "SELECT name FROM sys.schemas WHERE schema_id NOT BETWEEN 16384 AND 16399 AND name NOT IN ('sys','INFORMATION_SCHEMA','guest') ORDER BY name",
                self.initial_database.as_deref(),
                None,
            )
            .await?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|mut row| row.pop().flatten())
            .collect())
    }

    async fn get_tables(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let sql = match schema {
            Some(s) => format!(
                "SELECT TABLE_NAME FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_TYPE = 'BASE TABLE' AND TABLE_SCHEMA = '{}' ORDER BY TABLE_NAME",
                s.replace('\'', "''")
            ),
            None => String::from(
                "SELECT TABLE_NAME FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_TYPE = 'BASE TABLE' ORDER BY TABLE_NAME",
            ),
        };
        let result = self
            .execute_query(&sql, self.initial_database.as_deref(), None)
            .await?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|mut row| row.pop().flatten())
            .collect())
    }

    async fn get_views(&self, schema: Option<&str>) -> Result<Vec<String>> {
        let sql = match schema {
            Some(s) => format!(
                "SELECT TABLE_NAME FROM INFORMATION_SCHEMA.VIEWS WHERE TABLE_SCHEMA = '{}' ORDER BY TABLE_NAME",
                s.replace('\'', "''")
            ),
            None => {
                String::from("SELECT TABLE_NAME FROM INFORMATION_SCHEMA.VIEWS ORDER BY TABLE_NAME")
            }
        };
        let result = self
            .execute_query(&sql, self.initial_database.as_deref(), None)
            .await?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|mut row| row.pop().flatten())
            .collect())
    }

    async fn get_materialized_views(&self, _schema: Option<&str>) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    async fn get_database_sizes(&self) -> Result<std::collections::HashMap<String, u64>> {
        // sys.master_files shows a database's files only to a login with
        // VIEW ANY DEFINITION (or CREATE/ALTER ANY DATABASE), so the others
        // get no size. size counts 8 KB pages, data and log files together.
        let result = self
            .execute_query(
                "SELECT DB_NAME(database_id), SUM(CAST(size AS bigint)) * 8192
                 FROM sys.master_files
                 GROUP BY database_id",
                self.initial_database.as_deref(),
                None,
            )
            .await?;
        Ok(blanco_core::sizes_from_rows(result.rows))
    }

    async fn get_object_comments(
        &self,
        schema: Option<&str>,
    ) -> Result<blanco_core::ObjectComments> {
        let result = self
            .execute_query(
                &schema::object_comments_sql(schema),
                self.initial_database.as_deref(),
                None,
            )
            .await?;
        let mut comments = blanco_core::ObjectComments::default();
        for row in result.rows {
            if let [Some(kind), Some(name), Some(comment)] = row.as_slice() {
                comments.insert_row(kind, name.clone(), comment.clone());
            }
        }
        Ok(comments)
    }

    async fn get_queryable_entities(&self, schema: Option<&str>) -> Result<Vec<QueryableEntity>> {
        let comments = self.get_object_comments(schema).await?.relations;

        let mut entities = Vec::new();
        for table in self.get_tables(schema).await? {
            entities.push(QueryableEntity {
                comment: comments.get(&table).cloned(),
                name: table,
                entity_type: EntityType::Table,
            });
        }
        for view in self.get_views(schema).await? {
            entities.push(QueryableEntity {
                comment: comments.get(&view).cloned(),
                name: view,
                entity_type: EntityType::View,
            });
        }
        entities.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entities)
    }

    async fn table_info(
        &self,
        schema: Option<&str>,
        table_name: &str,
    ) -> Result<blanco_core::TableInfo> {
        let sql = schema::table_info_sql(table_name, schema);
        let result = self
            .execute_query(&sql, self.initial_database.as_deref(), None)
            .await?;
        let row = result
            .rows
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!(t!("mssql.table_not_found", table = table_name)))?;
        let get = |ix: usize| {
            row.get(ix)
                .cloned()
                .flatten()
                .filter(|value| !value.is_empty())
        };
        let number = |ix: usize| get(ix).and_then(|value| value.parse::<u64>().ok());
        let mut info = blanco_core::TableInfo {
            comment: get(0),
            estimated_rows: number(1),
            data_bytes: number(2),
            index_bytes: number(3),
            created: get(4),
            ..Default::default()
        };
        // The index usage statistics need VIEW SERVER STATE, which a user
        // may lack. The rest of the information stands without them.
        let usage = self
            .execute_query(
                &schema::table_last_update_sql(table_name, schema),
                self.initial_database.as_deref(),
                None,
            )
            .await;
        match usage {
            Ok(usage) => {
                info.last_modified = usage
                    .rows
                    .into_iter()
                    .next()
                    .and_then(|row| row.into_iter().next().flatten())
                    .map(|at| blanco_core::LastModified {
                        at,
                        note: t!("mssql.modified_since_restart").into_owned(),
                    });
            }
            Err(error) => {
                tracing::debug!("Reading when {table_name} was last updated failed: {error:#}")
            }
        }
        Ok(info)
    }

    async fn get_columns_for_table(
        &self,
        table_name: &str,
        schema: Option<&str>,
    ) -> Result<Vec<ColumnInfo>> {
        let sql = schema::columns_for_table_sql(table_name, schema);
        let result = self
            .execute_query(&sql, self.initial_database.as_deref(), None)
            .await?;
        Ok(result
            .rows
            .into_iter()
            .map(|row| {
                let get = |i: usize| -> Option<String> { row.get(i).cloned().flatten() };
                let foreign_key = ForeignKeyInfo::from_parts(get(6), get(7), get(8));
                ColumnInfo {
                    name: get(0).unwrap_or_default(),
                    data_type: get(1).unwrap_or_default(),
                    is_nullable: get(2).map(|v| v == "YES").unwrap_or(true),
                    is_primary_key: get(3).map(|v| v == "1").unwrap_or(false),
                    default_value: get(4).filter(|v| !v.is_empty()),
                    character_maximum_length: get(5).and_then(|v| v.parse().ok()),
                    foreign_key,
                    comment: get(9).filter(|v| !v.is_empty()),
                    numeric_precision: get(10).and_then(|v| v.parse().ok()),
                    numeric_scale: get(11).and_then(|v| v.parse().ok()),
                    enum_labels: Vec::new(),
                }
            })
            .collect())
    }

    async fn get_foreign_keys_for_table(
        &self,
        table_name: &str,
        schema: Option<&str>,
    ) -> Result<Vec<blanco_core::ForeignKeyConstraint>> {
        let sql = schema::foreign_keys_for_table_sql(table_name, schema);
        let result = self
            .execute_query(&sql, self.initial_database.as_deref(), None)
            .await?;
        Ok(blanco_core::ForeignKeyConstraint::from_column_rows(
            &result.rows,
        ))
    }

    async fn schema_foreign_keys(
        &self,
        schema: Option<&str>,
    ) -> Result<Vec<blanco_core::connection_trait::SchemaForeignKey>> {
        let sql = schema::schema_foreign_keys_sql(schema);
        let result = self
            .execute_query(&sql, self.initial_database.as_deref(), None)
            .await?;
        let mut keys = Vec::new();
        // Rows of one listed table are folded on their own, so namesakes
        // listed from several schemas each get their keys, as table by table.
        let mut group: Option<(Option<String>, Option<String>)> = None;
        let mut group_rows: Vec<Vec<Option<String>>> = Vec::new();
        let mut flush = |table: Option<String>, rows: &mut Vec<Vec<Option<String>>>| {
            if let Some(table) = table {
                for key in blanco_core::ForeignKeyConstraint::from_column_rows(rows) {
                    keys.push(blanco_core::connection_trait::SchemaForeignKey {
                        table: table.clone(),
                        key,
                    });
                }
            }
            rows.clear();
        };
        for row in result.rows {
            let listed = (
                row.first().cloned().flatten(),
                row.get(1).cloned().flatten(),
            );
            if group.as_ref() != Some(&listed) {
                if let Some((table, _)) = group.take() {
                    flush(table, &mut group_rows);
                }
                group = Some(listed);
            }
            group_rows.push(row.into_iter().skip(2).collect());
        }
        if let Some((table, _)) = group {
            flush(table, &mut group_rows);
        }
        Ok(keys)
    }

    async fn schema_columns(
        &self,
        schema: Option<&str>,
        referenced: &[(String, String)],
    ) -> Result<Vec<blanco_core::connection_trait::SchemaTableColumns>> {
        use blanco_core::connection_trait::{SchemaColumn, SchemaTableColumns};

        let sql = schema::schema_columns_sql(schema, referenced);
        let result = self
            .execute_query(&sql, self.initial_database.as_deref(), None)
            .await?;
        let mut tables: Vec<SchemaTableColumns> = Vec::new();
        let mut current: Option<(String, String)> = None;
        for row in result.rows {
            let get = |index: usize| row.get(index).cloned().flatten();
            let (Some(part), Some(position), Some(table)) = (get(0), get(1), get(2)) else {
                continue;
            };
            let referenced_schema = if part == "1" {
                let Some((table_schema, _)) = position
                    .parse::<usize>()
                    .ok()
                    .and_then(|position| referenced.get(position.checked_sub(1)?))
                else {
                    anyhow::bail!("SQL Server returned an unknown referenced table {table}");
                };
                Some(table_schema.clone())
            } else {
                None
            };
            let column = get(3).map(|name| SchemaColumn {
                name,
                data_type: get(4).unwrap_or_default(),
                is_primary_key: get(5).is_some_and(|flag| flag == "1"),
                comment: get(7).filter(|comment| !comment.is_empty()),
            });
            let entry = (part, position);
            if current.as_ref() != Some(&entry) {
                current = Some(entry);
                // A referenced table without columns does not exist, while
                // a listed one is kept as the per table read keeps it.
                if referenced_schema.is_some() && column.is_none() {
                    continue;
                }
                tables.push(SchemaTableColumns {
                    schema: referenced_schema,
                    table,
                    comment: get(6).filter(|comment| !comment.is_empty()),
                    columns: Vec::new(),
                });
            }
            if let (Some(column), Some(last)) = (column, tables.last_mut()) {
                last.columns.push(column);
            }
        }
        Ok(tables)
    }

    async fn get_indexes_for_table(
        &self,
        table_name: &str,
        schema: Option<&str>,
    ) -> Result<Vec<IndexInfo>> {
        let sql = schema::indexes_for_table_sql(table_name, schema);
        let result = self
            .execute_query(&sql, self.initial_database.as_deref(), None)
            .await?;
        Ok(result
            .rows
            .into_iter()
            .map(|row| {
                let get = |i: usize| -> Option<String> { row.get(i).cloned().flatten() };
                let name = get(0).unwrap_or_default();
                let algorithm = get(1).unwrap_or_else(|| "BTREE".into());
                let is_unique = get(2).map(|v| v == "1").unwrap_or(false);
                let column_names_str = get(3).unwrap_or_default();
                IndexInfo {
                    name,
                    algorithm,
                    is_unique,
                    column_names: if column_names_str.is_empty() {
                        Vec::new()
                    } else {
                        column_names_str.split(',').map(String::from).collect()
                    },
                    condition: get(4).filter(|condition| !condition.is_empty()),
                    comment: None,
                    nulls_not_distinct: false,
                }
            })
            .collect())
    }

    async fn get_database_schema_paginated(
        &self,
        database_name: Option<&str>,
        table_names: Option<&str>,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<DatabaseSchemaResult> {
        let limit = limit.unwrap_or(100);
        let offset = offset.unwrap_or(0);

        let sql = schema::database_schema_paginated_sql(table_names, limit, offset);
        let result = self.execute_query(&sql, database_name, None).await?;

        let has_more = result.rows.len() > limit as usize;
        let table_rows: Vec<_> = if has_more {
            result.rows.into_iter().take(limit as usize).collect()
        } else {
            result.rows
        };

        let mut tables = Vec::new();
        for row in table_rows {
            let get = |i: usize| row.get(i).cloned().flatten();
            let name = get(0).unwrap_or_default();
            let schema_name = get(1).unwrap_or_else(|| "dbo".into());
            let object_type = get(2).unwrap_or_else(|| "TABLE".into());

            let columns = self
                .get_columns_for_table(&name, Some(&schema_name))
                .await?;
            let column_count = columns.len();
            tables.push(TableSchemaInfo {
                name,
                schema: schema_name,
                object_type,
                columns,
                column_count,
                referenced_by: Vec::new(),
            });
        }

        if !tables.is_empty() {
            let inbound = self
                .fetch_inbound_foreign_keys(database_name, &tables)
                .await?;
            for table in &mut tables {
                if let Some(list) = inbound.get(&(table.schema.clone(), table.name.clone())) {
                    table.referenced_by = list.clone();
                }
            }
        }

        Ok(DatabaseSchemaResult {
            connection_type: "SQL Server".to_string(),
            display_name: self.display_name.clone(),
            tables,
            pagination: PaginationInfo {
                limit: Some(limit),
                offset: Some(offset),
                has_more,
            },
        })
    }

    async fn list_procedures(&self, schema: Option<&str>) -> Result<Vec<String>> {
        self.list_schema_names(schema, |schema| {
            format!(
                "SELECT ROUTINE_NAME FROM INFORMATION_SCHEMA.ROUTINES \
                 WHERE ROUTINE_TYPE = 'PROCEDURE' AND ROUTINE_SCHEMA = {schema} \
                 ORDER BY ROUTINE_NAME"
            )
        })
        .await
    }

    async fn list_functions(&self, schema: Option<&str>) -> Result<Vec<String>> {
        self.list_schema_names(schema, |schema| {
            format!(
                "SELECT ROUTINE_NAME FROM INFORMATION_SCHEMA.ROUTINES \
                 WHERE ROUTINE_TYPE = 'FUNCTION' AND ROUTINE_SCHEMA = {schema} \
                 ORDER BY ROUTINE_NAME"
            )
        })
        .await
    }

    async fn list_function_signatures(
        &self,
        schema: Option<&str>,
    ) -> Result<Vec<FunctionSignatureInfo>> {
        let schema_name = schema.unwrap_or("dbo");
        let schema_filter = schema_name.replace('\'', "''");
        // parameter_id 0 is the return value of a scalar function; table-valued
        // functions have no such row.
        let sql = format!(
            "SELECT o.name, p.parameter_id, p.name, TYPE_NAME(p.user_type_id), o.type \
             FROM sys.objects o \
             JOIN sys.schemas s ON s.schema_id = o.schema_id \
             LEFT JOIN sys.parameters p ON p.object_id = o.object_id \
             WHERE o.type IN ('FN', 'IF', 'TF') AND s.name = '{schema_filter}' \
             ORDER BY o.name, p.parameter_id"
        );
        let result = self
            .execute_query(&sql, self.initial_database.as_deref(), None)
            .await?;
        let mut functions: Vec<FunctionSignatureInfo> = Vec::new();
        for row in result.rows {
            let mut cells = row.into_iter();
            let Some(name) = cells.next().flatten() else {
                continue;
            };
            let parameter_id = cells.next().flatten();
            let parameter_name = cells.next().flatten();
            let parameter_type = cells.next().flatten();
            let object_type = cells.next().flatten();
            if functions.last().is_none_or(|last| last.name != name) {
                let return_type = match object_type.as_deref().map(str::trim) {
                    Some("IF") | Some("TF") => Some("table".to_string()),
                    _ => None,
                };
                functions.push(FunctionSignatureInfo {
                    schema: Some(schema_name.to_string()),
                    name,
                    parameters: Vec::new(),
                    return_type,
                    comment: None,
                });
            }
            let Some(function) = functions.last_mut() else {
                continue;
            };
            match parameter_id.as_deref() {
                Some("0") => function.return_type = parameter_type,
                Some(_) => {
                    let parameter = match (parameter_name, parameter_type) {
                        (Some(name), Some(kind)) if !name.is_empty() => format!("{name} {kind}"),
                        (Some(name), None) if !name.is_empty() => name,
                        (_, Some(kind)) => kind,
                        (_, None) => continue,
                    };
                    function.parameters.push(parameter);
                }
                None => {}
            }
        }
        Ok(functions)
    }

    async fn list_triggers(&self, schema: Option<&str>) -> Result<Vec<String>> {
        // DML triggers belong to a parent table/view; resolve the parent's
        // schema. `is_ms_shipped` filters out system triggers.
        self.list_schema_names(schema, |schema| {
            format!(
                "SELECT tr.name \
                 FROM sys.triggers tr \
                 JOIN sys.objects o ON o.object_id = tr.parent_id \
                 JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 WHERE s.name = {schema} AND tr.is_ms_shipped = 0 \
                 ORDER BY tr.name"
            )
        })
        .await
    }

    async fn object_ddl(
        &self,
        kind: ObjectKind,
        schema: Option<&str>,
        name: &str,
    ) -> Result<String> {
        // `OBJECT_DEFINITION` returns the original CREATE text for procedures,
        // functions and triggers alike, so one query covers every kind.
        let schema_name = schema.unwrap_or("dbo");
        let qualified = format!(
            "[{}].[{}]",
            schema_name.replace(']', "]]"),
            name.replace(']', "]]")
        );
        let sql = format!(
            "SELECT OBJECT_DEFINITION(OBJECT_ID('{}'))",
            qualified.replace('\'', "''")
        );
        let result = self
            .execute_query(&sql, self.initial_database.as_deref(), None)
            .await?;
        result
            .rows
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next().flatten())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{} '{}.{}' not found",
                    kind.display_name(),
                    schema_name,
                    name
                )
            })
    }

    async fn foreign_key_lookup(
        &self,
        table_name: &str,
        column_name: &str,
        reference_value: &str,
    ) -> Result<QueryResult> {
        let sql = self.database_type().dialect().foreign_key_lookup_query(
            table_name,
            column_name,
            reference_value,
            false,
            Some(100),
        );
        self.execute_query(&sql, None, None).await
    }
}

/// A DECIMAL's digits with the point placed by its scale, as SQL Server
/// writes it: `-0.0500` for -500 at scale 4.
/// Text for a value whose column type says nothing of what it holds: a
/// `sql_variant` brings each value as its own base type, and a CLR type such
/// as `geography` or `hierarchyid` as its bytes.
fn column_data_text(data: &tiberius::ColumnData<'static>) -> Option<String> {
    use tiberius::{ColumnData, FromSql as _};
    match data {
        ColumnData::U8(value) => value.map(|value| value.to_string()),
        ColumnData::I16(value) => value.map(|value| value.to_string()),
        ColumnData::I32(value) => value.map(|value| value.to_string()),
        ColumnData::I64(value) => value.map(|value| value.to_string()),
        ColumnData::F32(value) => value.map(|value| value.to_string()),
        ColumnData::F64(value) => value.map(|value| value.to_string()),
        ColumnData::Bit(value) => value.map(|value| value.to_string()),
        ColumnData::String(value) => value.as_ref().map(|value| value.to_string()),
        ColumnData::Guid(value) => value.map(|value| value.to_string()),
        ColumnData::Binary(value) => value.as_deref().map(blanco_core::binary::encode),
        ColumnData::Numeric(value) => value.map(|value| numeric_text(value.value(), value.scale())),
        ColumnData::Xml(value) => value.as_ref().map(|value| value.to_string()),
        ColumnData::DateTime(_) | ColumnData::SmallDateTime(_) | ColumnData::DateTime2(_) => {
            chrono::NaiveDateTime::from_sql(data)
                .ok()
                .flatten()
                .map(|value| value.to_string())
        }
        ColumnData::Date(_) => chrono::NaiveDate::from_sql(data)
            .ok()
            .flatten()
            .map(|value| value.to_string()),
        ColumnData::Time(_) => chrono::NaiveTime::from_sql(data)
            .ok()
            .flatten()
            .map(|value| value.to_string()),
        ColumnData::DateTimeOffset(_) => chrono::DateTime::<chrono::FixedOffset>::from_sql(data)
            .ok()
            .flatten()
            .map(|value| value.to_string()),
    }
}

fn numeric_text(value: i128, scale: u8) -> String {
    let digits = value.unsigned_abs().to_string();
    let scale = usize::from(scale);
    let (integer, fraction) = if digits.len() > scale {
        let (integer, fraction) = digits.split_at(digits.len() - scale);
        (integer.to_string(), fraction.to_string())
    } else {
        ("0".to_string(), format!("{digits:0>scale$}"))
    };
    let sign = if value < 0 { "-" } else { "" };
    if fraction.is_empty() {
        format!("{sign}{integer}")
    } else {
        format!("{sign}{integer}.{fraction}")
    }
}

#[cfg(test)]
mod numeric_text_tests {
    use super::numeric_text;

    #[test]
    fn places_the_point_by_the_scale() {
        assert_eq!(numeric_text(1234567, 2), "12345.67");
        assert_eq!(numeric_text(-500, 4), "-0.0500");
        assert_eq!(numeric_text(5, 3), "0.005");
        assert_eq!(numeric_text(42, 0), "42");
        assert_eq!(numeric_text(0, 2), "0.00");
        assert_eq!(
            numeric_text(99_999_999_999_999_999_999_999_999_999_999_999_999, 37),
            "9.9999999999999999999999999999999999999"
        );
    }
}
