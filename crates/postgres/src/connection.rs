mod connection_impl;
mod decode;
mod execute;
mod types;

pub use types::{PgConnectionKey, PgServerKey, PostgresSshConfig, QueryParam};

use blanco_core::sqlx_cancel::SessionId;
use execute::DatabasePool;

use anyhow::Result;
use blanco_core::{Connection, DatabaseType, SchemaObjects};
use smol::lock::RwLock;
use sqlx::postgres::PgPoolOptions;
use std::collections::HashMap;
use std::sync::Arc;

/// PostgreSQL connection implementation of the Connection trait
/// This uses SQLX directly to provide a unified interface with database-specific connection pools
pub struct PostgresConnection {
    /// PostgreSQL, or a server speaking its protocol (CockroachDB), whose
    /// catalog differs in places.
    database_type: DatabaseType,
    pools: Arc<RwLock<HashMap<String, DatabasePool>>>, // database_name -> connection pool
    server_key: PgServerKey,                           // Server-level connection key (no database)
    display_name: String,
    server_connection_string: String, // Connection string without database
    initial_database: Option<String>, // Original database from connection string
    ssh_config: Option<PostgresSshConfig>, // SSH tunnel configuration
    local_tunnel_port: Option<u16>,   // Local port for SSH tunnel (if configured)
}

impl PostgresConnection {
    /// The schema of the table an unqualified `table_name` refers to: the
    /// first one on the session's search path that has it, as for the
    /// statements the grid writes. `public` when none does.
    pub(crate) async fn schema_on_search_path(&self, table_name: &str) -> Result<String> {
        let result = self
            .execute_query(
                "SELECT n.nspname::text FROM pg_class c \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.oid = to_regclass(quote_ident($1))",
                self.initial_database.as_deref(),
                Some(&[table_name.to_string()]),
            )
            .await?;
        Ok(result
            .rows
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next().flatten())
            .unwrap_or_else(|| "public".to_string()))
    }

    /// Create a new PostgreSQL connection from a connection string
    pub fn from_connection_string(connection_string: &str) -> Result<Self> {
        let connection_key = PgConnectionKey::from_connection_string(connection_string)?;
        let server_key = connection_key.to_server_key();
        let display_name =
            Self::generate_server_display_name(DatabaseType::PostgreSQL, &server_key);

        Ok(Self {
            database_type: DatabaseType::PostgreSQL,
            pools: Arc::new(RwLock::new(HashMap::new())),
            server_key,
            display_name,
            server_connection_string: connection_string.to_string(),
            initial_database: Some(connection_key.database),
            ssh_config: None,
            local_tunnel_port: None,
        })
    }

    /// Create a new server-level PostgreSQL connection (preferred method for multi-database support)
    pub fn from_server_key(server_key: PgServerKey) -> Self {
        let display_name =
            Self::generate_server_display_name(DatabaseType::PostgreSQL, &server_key);

        Self {
            database_type: DatabaseType::PostgreSQL,
            pools: Arc::new(RwLock::new(HashMap::new())),
            server_key,
            display_name,
            server_connection_string: String::new(), // Will be set during connect
            initial_database: None,
            ssh_config: None,
            local_tunnel_port: None,
        }
    }

    /// Create a new PostgreSQL connection with SSH tunnel support
    pub fn from_key_with_ssh(
        connection_key: PgConnectionKey,
        ssh_config: PostgresSshConfig,
    ) -> Self {
        let server_key = connection_key.to_server_key();
        let display_name = Self::generate_server_display_name_with_ssh(
            DatabaseType::PostgreSQL,
            &server_key,
            &ssh_config,
        );

        Self {
            database_type: DatabaseType::PostgreSQL,
            pools: Arc::new(RwLock::new(HashMap::new())),
            server_key,
            display_name,
            server_connection_string: String::new(), // Will be set during connect
            initial_database: Some(connection_key.database),
            ssh_config: Some(ssh_config),
            local_tunnel_port: None,
        }
    }

    /// Create a new server-level PostgreSQL connection with SSH tunnel support
    pub fn from_server_key_with_ssh(
        server_key: PgServerKey,
        ssh_config: PostgresSshConfig,
    ) -> Self {
        let display_name = Self::generate_server_display_name_with_ssh(
            DatabaseType::PostgreSQL,
            &server_key,
            &ssh_config,
        );

        Self {
            database_type: DatabaseType::PostgreSQL,
            pools: Arc::new(RwLock::new(HashMap::new())),
            server_key,
            display_name,
            server_connection_string: String::new(), // Will be set during connect
            initial_database: None,
            ssh_config: Some(ssh_config),
            local_tunnel_port: None,
        }
    }

    /// Talk to `database_type`, a server speaking PostgreSQL's protocol, in
    /// place of PostgreSQL itself.
    pub fn with_database_type(mut self, database_type: DatabaseType) -> Self {
        self.database_type = database_type;
        self.display_name = match &self.ssh_config {
            Some(ssh_config) => Self::generate_server_display_name_with_ssh(
                database_type,
                &self.server_key,
                ssh_config,
            ),
            None => Self::generate_server_display_name(database_type, &self.server_key),
        };
        self
    }

    /// The backend's name for messages.
    pub(crate) fn backend_name(&self) -> &'static str {
        self.database_type.as_str()
    }

    /// Generate a human-readable display name for server-level connections
    fn generate_server_display_name(
        database_type: DatabaseType,
        server_key: &PgServerKey,
    ) -> String {
        format!(
            "{} - {}@{}:{}",
            database_type.as_str(),
            server_key.username,
            server_key.host,
            server_key.port
        )
    }

    /// Generate a human-readable display name for SSH connections
    fn generate_server_display_name_with_ssh(
        database_type: DatabaseType,
        server_key: &PgServerKey,
        ssh_config: &PostgresSshConfig,
    ) -> String {
        format!(
            "{} (via SSH) - {}@{}:{} → {}@{}:{}",
            database_type.as_str(),
            ssh_config.ssh_user,
            ssh_config.ssh_host,
            ssh_config.ssh_port,
            server_key.username,
            server_key.host,
            server_key.port
        )
    }

    /// Build a connection string for a specific database by replacing the database
    /// path component in the stored server connection string.
    fn connection_string_for_database(&self, database: &str) -> Result<String> {
        let mut parsed = url::Url::parse(&self.server_connection_string)
            .map_err(|e| anyhow::anyhow!(t!("postgres.invalid_connection_string", error = e)))?;
        parsed.set_path(&format!("/{}", database));
        Ok(parsed.to_string())
    }

    /// The driver options for `connection_string`, with the driver's own
    /// password file lookup switched off. `DatabaseService` has already done
    /// that lookup, against the configured host rather than an SSH tunnel's
    /// local end, and the driver's would read `~/.pgpass` whatever
    /// `PGPASSFILE` says. The driver sends an absent password as an empty
    /// one, so setting it empty changes nothing but that lookup.
    pub(crate) fn connect_options(
        connection_string: &str,
    ) -> Result<sqlx::postgres::PgConnectOptions> {
        use std::str::FromStr as _;

        let options = sqlx::postgres::PgConnectOptions::from_str(connection_string)
            .map_err(|e| anyhow::anyhow!(t!("postgres.invalid_connection_string", error = e)))?;
        let has_password = url::Url::parse(connection_string)
            .is_ok_and(|url| url.password().is_some_and(|password| !password.is_empty()));
        Ok(if has_password {
            options
        } else {
            options.password("")
        })
    }

    /// Get or create a connection pool for a specific database
    pub(crate) async fn get_or_create_pool(&self, database: &str) -> Result<sqlx::PgPool> {
        Ok(self.get_or_create_database_pool(database).await?.pool)
    }

    pub(crate) async fn get_or_create_database_pool(&self, database: &str) -> Result<DatabasePool> {
        let mut pools = self.pools.write().await;

        if let Some(pool) = pools.get(database) {
            return Ok(pool.clone());
        }

        let database_connection_string = self.connection_string_for_database(database)?;
        let session = SessionId::default();
        let session_id_query = self.database_type.dialect().own_session_id_query();
        let pool = PgPoolOptions::new()
            // One connection, so the session id the last one to connect
            // recorded is the id of the connection a run acquires.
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
                        session.set(read_session_id(connection, session_id_query).await);
                        Ok(())
                    })
                }
            })
            .connect_with(Self::connect_options(&database_connection_string)?)
            .await
            .map_err(|e| {
                blanco_core::tag_sqlx(e)
                    .context(t!("postgres.connect_database_failed", database = database))
            })?;

        let pool = DatabasePool {
            pool,
            session,
            database_type: self.database_type,
        };
        pools.insert(database.to_string(), pool.clone());

        Ok(pool)
    }

    /// Get connection details (server-level)
    pub fn get_connection_details(&self) -> (&str, u16, &str) {
        (
            &self.server_key.host,
            self.server_key.port,
            &self.server_key.username,
        )
    }

    /// Get the server key
    pub fn get_server_key(&self) -> &PgServerKey {
        &self.server_key
    }

    /// The names `query` lists for the schema bound as `$1`, `public` when
    /// none is given.
    /// Every object of `schema` in one query, see [`connection_impl::SCHEMA_OBJECTS_QUERY`].
    /// Hypertables take one more query, only where TimescaleDB is installed.
    pub(crate) async fn read_schema_objects(&self, schema: Option<&str>) -> Result<SchemaObjects> {
        let result = self
            .execute_query(
                connection_impl::SCHEMA_OBJECTS_QUERY,
                self.initial_database.as_deref(),
                Some(&[schema.unwrap_or("public").to_string()]),
            )
            .await?;
        let (mut objects, timescaledb) = connection_impl::schema_objects_from_rows(result.rows);
        if timescaledb {
            objects.hypertables = self
                .list_schema_names(
                    "SELECT hypertable_name FROM timescaledb_information.hypertables \
                     WHERE hypertable_schema = $1",
                    schema,
                )
                .await?
                .into_iter()
                .collect();
        }
        Ok(objects)
    }

    pub(crate) async fn list_schema_names(
        &self,
        query: &str,
        schema: Option<&str>,
    ) -> Result<Vec<String>> {
        let schema = schema.unwrap_or("public");
        Ok(self
            .execute_query(
                query,
                self.initial_database.as_deref(),
                Some(&[schema.to_string()]),
            )
            .await?
            .into_first_column())
    }
}

/// The id of the session `connection` is, which a run cancelled from another
/// connection is found by. `None` leaves runs on it uncancellable, which is
/// logged rather than failing the connection.
async fn read_session_id(
    connection: &mut sqlx::PgConnection,
    query: Option<&'static str>,
) -> Option<String> {
    let query = query?;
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
