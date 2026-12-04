use database::{ConnectionConfig, DatabaseType};

pub use blanco_core::EnvironmentType;

/// What an editor buffer holds: statements for the connection's own dialect, or
/// a JavaScript program that drives the connection through the injected `db`
/// object. Persisted in `query_tabs.tab_kind` and `snippets.kind`; anything
/// unrecognised (an older or newer profile) reads back as [`EditorKind::Query`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EditorKind {
    #[default]
    Query,
    Script,
}

impl EditorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EditorKind::Query => "query",
            EditorKind::Script => "script",
        }
    }

    pub fn from_stored(value: &str) -> Self {
        match value {
            "script" => EditorKind::Script,
            _ => EditorKind::Query,
        }
    }

    /// Highlighter language for a buffer with no connection behind it (a
    /// snippet). Connection-backed tabs use `DatabaseType::editor_language()`
    /// instead, which distinguishes SQL from line-oriented backends.
    pub fn standalone_language(self) -> &'static str {
        match self {
            EditorKind::Query => "sql",
            EditorKind::Script => "javascript",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            EditorKind::Query => "Query",
            EditorKind::Script => "Script",
        }
    }
}

/// Data for a query tab stored in the database
#[derive(Debug, Clone)]
pub struct QueryTabData {
    pub id: Option<i64>,
    pub title: String,
    pub content: String,
    pub position: i32,
    pub connection_id: Option<i64>,
    pub connection_type: Option<String>,
    pub connection_name: Option<String>,
    pub database_name: Option<String>,
    pub schema_name: Option<String>,
    pub environment_type: Option<EnvironmentType>,
    pub tab_kind: EditorKind,
    /// Unix seconds of the last query/script run in this tab.
    pub last_run_at: Option<i64>,
    /// The `.sql` file the tab was opened from or saved to.
    pub file_path: Option<String>,
    /// The `windows` row of the window showing the tab.
    pub window_id: Option<i64>,
    /// How the tab's result was shown, as JSON the app reads, applied to the
    /// first result after the tab is restored. Written on its own by
    /// [`crate::AppDatabase::set_query_tab_result_view`].
    pub result_view: Option<String>,
}

/// A window's size and place, in the coordinates GPUI reports for the
/// display it is on. The place is best effort: some platforms, such as
/// Wayland, ignore the position a window asks for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowGeometry {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

/// A window stored in the `windows` table, restored on the next start.
#[derive(Debug, Clone)]
pub struct WindowData {
    pub id: i64,
    /// `None` until the window first reports its bounds.
    pub geometry: Option<WindowGeometry>,
    /// The display the window was on, as GPUI's display UUID.
    pub display_uuid: Option<String>,
    pub active_tab_id: Option<i64>,
}

/// A single recorded query execution, stored in the `query_history` table.
#[derive(Debug, Clone)]
pub struct QueryHistoryData {
    pub id: Option<i64>,
    pub query_text: String,
    /// Unix timestamp (seconds) of when the query finished executing.
    pub executed_at: i64,
    /// The whole run, from pressing run until the result was in.
    pub duration_ms: Option<i64>,
    /// Until the first row arrived, summed over the statements of a script.
    pub execution_us: Option<i64>,
    /// From the first row to the last, summed. `None` when no rows came back.
    pub fetch_us: Option<i64>,
    pub rows_affected: Option<i64>,
    pub row_count: Option<i64>,
    pub success: bool,
    pub error_message: Option<String>,
    pub connection_id: Option<i64>,
    pub connection_name: Option<String>,
    pub database_name: Option<String>,
}

/// Data for a code snippet
#[derive(Debug, Clone)]
pub struct SnippetData {
    pub id: Option<i64>,
    pub name: String,
    pub content: String,
    /// Groups are containers and carry no content, so their kind is unused and
    /// stored as the default.
    pub kind: EditorKind,
    pub parent_id: Option<i64>,
    pub is_group: bool,
    pub position: i32,
    /// A word that offers the snippet in completion. Snippet text may hold
    /// tab stops (`$1`, `${1:default}`, `$0`) for where the caret lands.
    pub trigger: Option<String>,
    /// The database types whose tabs offer the trigger, every one when empty.
    pub trigger_database_types: Vec<DatabaseType>,
}

/// Data for a database connection
#[derive(Clone, PartialEq)]
pub struct ConnectionData {
    pub id: Option<i64>,
    pub name: String,
    pub db_type: DatabaseType,
    pub host: Option<String>,
    pub port: Option<i32>,
    pub database_name: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub database_path: Option<String>,
    pub last_used_at: Option<i64>,
    pub is_active: Option<bool>,
    pub environment_type: EnvironmentType,
    // SSH tunnel configuration
    pub ssh_host: Option<String>,
    pub ssh_port: Option<i32>,
    pub ssh_user: Option<String>,
    pub ssh_password: Option<String>,
    pub ssh_private_key_path: Option<String>,
    pub ssh_private_key_password: Option<String>,
    /// Jump hosts in `ProxyJump` form, or `None` to use `~/.ssh/config`.
    pub ssh_jump_hosts: Option<String>,
    // SSL/TLS configuration
    pub ssl_mode: Option<String>,
    pub ssl_key_path: Option<String>,
    pub ssl_cert_path: Option<String>,
    pub ssl_ca_cert_path: Option<String>,
    pub trust_server_certificate: bool,
    /// When set, every statement the classifier does not recognise as a read
    /// is rejected before it reaches the server.
    pub read_only: bool,
    /// Show only `database_name` in the tree and the command palette instead
    /// of every database on the server.
    pub only_configured_database: bool,
    /// Expand the configured database and its default schema in the tree
    /// when the connection is opened.
    pub open_default_schema: bool,
    /// Minutes without activity after which the connection is closed. `None`
    /// follows the global setting, `Some(0)` keeps it open.
    pub idle_timeout_minutes: Option<u32>,
    /// Secrets asked for each time the connection opens instead of stored.
    pub ask_secrets: Vec<database::SecretKind>,
    /// The name Redis connections give themselves with `CLIENT SETNAME`.
    /// `None` uses `Blanco`.
    pub client_name: Option<String>,
    /// How a Redis connection's servers are laid out.
    pub redis_topology: database::RedisTopology,
}

impl std::fmt::Debug for ConnectionData {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConnectionData")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("db_type", &self.db_type)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database_name", &self.database_name)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("database_path", &self.database_path)
            .field("last_used_at", &self.last_used_at)
            .field("is_active", &self.is_active)
            .field("environment_type", &self.environment_type)
            .field("ssh_host", &self.ssh_host)
            .field("ssh_port", &self.ssh_port)
            .field("ssh_user", &self.ssh_user)
            .field(
                "ssh_password",
                &self.ssh_password.as_ref().map(|_| "[REDACTED]"),
            )
            .field("ssh_private_key_path", &self.ssh_private_key_path)
            .field(
                "ssh_private_key_password",
                &self.ssh_private_key_password.as_ref().map(|_| "[REDACTED]"),
            )
            .field("ssl_mode", &self.ssl_mode)
            .field("ssl_key_path", &self.ssl_key_path)
            .field("ssl_cert_path", &self.ssl_cert_path)
            .field("ssl_ca_cert_path", &self.ssl_ca_cert_path)
            .field("trust_server_certificate", &self.trust_server_certificate)
            .field("read_only", &self.read_only)
            .field("only_configured_database", &self.only_configured_database)
            .field("open_default_schema", &self.open_default_schema)
            .field("idle_timeout_minutes", &self.idle_timeout_minutes)
            .field("ask_secrets", &self.ask_secrets)
            .field("client_name", &self.client_name)
            .field("redis_topology", &self.redis_topology)
            .finish()
    }
}

impl ConnectionData {
    pub fn display_name(&self) -> String {
        self.name.clone()
    }

    /// Opened for this session only and not saved, see
    /// `ConnectionContext::is_temporary`. Temporary connections use negative
    /// ids so they never collide with saved ones.
    pub fn is_temporary(&self) -> bool {
        self.id.is_some_and(|id| id < 0)
    }

    /// The one database to list for this connection, when it is restricted to
    /// the database it was configured with. `None` lists everything on the
    /// server, which is also what an empty database name falls back to.
    pub fn pinned_database(&self) -> Option<&str> {
        if !self.only_configured_database {
            return None;
        }
        self.database_name
            .as_deref()
            .filter(|database| !database.is_empty())
    }

    /// An unsaved connection with this one's settings under `name`. Secrets
    /// are left out, so a copy never silently reuses another connection's
    /// credentials.
    pub fn duplicate(&self, name: String) -> Self {
        Self {
            id: None,
            name,
            password: None,
            ssh_password: None,
            ssh_private_key_password: None,
            last_used_at: None,
            ..self.clone()
        }
    }

    pub fn new_sqlite(name: String, database_path: String) -> Self {
        Self::new_file(DatabaseType::SQLite, name, database_path)
    }

    /// A connection to the database file at `database_path`, for a
    /// file-based backend (SQLite, DuckDB).
    pub fn new_file(db_type: DatabaseType, name: String, database_path: String) -> Self {
        Self {
            id: None,
            name,
            db_type,
            host: None,
            port: None,
            database_name: None,
            username: None,
            password: None,
            database_path: Some(database_path),
            is_active: Some(true),
            environment_type: EnvironmentType::default(),
            last_used_at: None,
            ssh_host: None,
            ssh_port: None,
            ssh_user: None,
            ssh_password: None,
            ssh_private_key_path: None,
            ssh_private_key_password: None,
            ssh_jump_hosts: None,
            ssl_mode: None,
            ssl_key_path: None,
            ssl_cert_path: None,
            ssl_ca_cert_path: None,
            trust_server_certificate: false,
            read_only: false,
            only_configured_database: false,
            open_default_schema: true,
            idle_timeout_minutes: None,
            ask_secrets: Vec::new(),
            client_name: None,
            redis_topology: database::RedisTopology::Standalone,
        }
    }

    /// A host/port/user/password connection of any server backend. The
    /// backend specific constructors below delegate here.
    pub fn new_server(
        db_type: DatabaseType,
        name: String,
        host: String,
        port: i32,
        database: String,
        username: String,
        password: String,
    ) -> Self {
        Self {
            id: None,
            name,
            db_type,
            host: Some(host),
            port: Some(port),
            database_name: Some(database),
            username: Some(username),
            password: Some(password),
            database_path: None,
            is_active: Some(true),
            environment_type: EnvironmentType::default(),
            last_used_at: None,
            ssh_host: None,
            ssh_port: None,
            ssh_user: None,
            ssh_password: None,
            ssh_private_key_path: None,
            ssh_private_key_password: None,
            ssh_jump_hosts: None,
            ssl_mode: None,
            ssl_key_path: None,
            ssl_cert_path: None,
            ssl_ca_cert_path: None,
            trust_server_certificate: false,
            read_only: false,
            only_configured_database: false,
            open_default_schema: true,
            idle_timeout_minutes: None,
            ask_secrets: Vec::new(),
            client_name: None,
            redis_topology: database::RedisTopology::Standalone,
        }
    }

    pub fn with_ssh(
        mut self,
        ssh_host: String,
        ssh_port: i32,
        ssh_user: String,
        ssh_password: Option<String>,
        ssh_private_key_path: Option<String>,
        ssh_private_key_password: Option<String>,
    ) -> Self {
        self.ssh_host = Some(ssh_host);
        self.ssh_port = Some(ssh_port);
        self.ssh_user = Some(ssh_user);
        self.ssh_password = ssh_password;
        self.ssh_private_key_path = ssh_private_key_path;
        self.ssh_private_key_password = ssh_private_key_password;
        self
    }

    pub fn new_mssql(
        name: String,
        host: String,
        port: i32,
        database: String,
        username: String,
        password: String,
    ) -> Self {
        Self::new_server(
            DatabaseType::MsSql,
            name,
            host,
            port,
            database,
            username,
            password,
        )
    }

    pub fn new_redis(
        name: String,
        host: String,
        port: i32,
        database: String,
        username: String,
        password: String,
    ) -> Self {
        Self::new_server(
            DatabaseType::Redis,
            name,
            host,
            port,
            database,
            username,
            password,
        )
    }

    #[cfg(test)]
    pub fn new_postgres(
        name: String,
        host: String,
        port: i32,
        database: String,
        username: String,
        password: String,
    ) -> Self {
        Self::new_server(
            DatabaseType::PostgreSQL,
            name,
            host,
            port,
            database,
            username,
            password,
        )
    }

    /// Check if this connection uses SSH tunnel
    pub fn uses_ssh_tunnel(&self) -> bool {
        self.ssh_host.as_ref().is_some_and(|h| !h.trim().is_empty())
    }

    /// Convert to a ConnectionConfig for use with the database service.
    /// Returns None if the connection has no ID.
    pub fn to_connection_config(&self) -> Option<ConnectionConfig> {
        let connection_id = self.id?;

        let config = match self.db_type {
            DatabaseType::SQLite => ConnectionConfig::new_sqlite(
                connection_id,
                self.name.clone(),
                self.database_path
                    .clone()
                    .unwrap_or_else(|| format!("{}.db", self.name)),
            ),
            // A DuckDB connection without a file is an in-memory database.
            DatabaseType::DuckDb => ConnectionConfig::new_duckdb(
                connection_id,
                self.name.clone(),
                self.database_path
                    .clone()
                    .filter(|path| !path.is_empty())
                    .unwrap_or_else(|| database::MEMORY_PATH.to_string()),
            ),
            _ => {
                let default_port = i32::from(self.db_type.dialect().default_port());

                let mut config = ConnectionConfig::new(
                    connection_id,
                    self.name.clone(),
                    self.db_type,
                    self.host.clone().unwrap_or_else(|| "localhost".to_string()),
                    self.port.unwrap_or(default_port) as u16,
                    self.database_name.clone().unwrap_or_default(),
                    self.username.clone().unwrap_or_default(),
                    self.password.clone(),
                );

                if let (Some(ssh_host), Some(ssh_user)) = (&self.ssh_host, &self.ssh_user) {
                    config = config.with_ssh_config(
                        ssh_host.clone(),
                        ssh_user.clone(),
                        self.ssh_password.clone(),
                        self.ssh_private_key_path.clone(),
                        self.ssh_private_key_password.clone(),
                        self.ssh_port,
                    );
                }

                config = config.with_ssh_jump_hosts(self.ssh_jump_hosts.clone());
                config = config.with_ssl_config(
                    self.ssl_mode.clone(),
                    self.ssl_key_path.clone(),
                    self.ssl_cert_path.clone(),
                    self.ssl_ca_cert_path.clone(),
                );
                config = config.with_trust_server_certificate(self.trust_server_certificate);

                config
            }
        };

        Some(
            config
                .with_read_only(self.read_only)
                .with_idle_timeout_minutes(self.idle_timeout_minutes)
                .with_ask_secrets(self.ask_secrets.clone())
                .with_client_name(self.client_name.clone())
                .with_redis_topology(self.redis_topology.clone()),
        )
    }
}
