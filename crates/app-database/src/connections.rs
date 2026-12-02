use sqlx::Row;

use crate::{AppDatabase, ConnectionData, EnvironmentType};
use database::{DatabaseType, RedisTopology, SecretKind};

/// The secrets a connection asks for, as stored: their keys separated by
/// commas, or NULL when there are none.
fn ask_secrets_column(kinds: &[SecretKind]) -> Option<String> {
    (!kinds.is_empty()).then(|| {
        kinds
            .iter()
            .map(|kind| kind.key())
            .collect::<Vec<_>>()
            .join(",")
    })
}

/// The stored form of a Redis topology, `None` for a standalone server.
fn redis_topology_column(topology: &RedisTopology) -> Option<String> {
    match topology {
        RedisTopology::Standalone => None,
        topology => serde_json::to_string(topology)
            .map_err(|error| tracing::error!("Failed to store a Redis topology: {error}"))
            .ok(),
    }
}

fn parse_redis_topology(stored: Option<String>) -> RedisTopology {
    let Some(stored) = stored.filter(|stored| !stored.is_empty()) else {
        return RedisTopology::Standalone;
    };
    serde_json::from_str(&stored).unwrap_or_else(|error| {
        tracing::warn!("Unreadable Redis topology {stored:?}, connecting to one server: {error}");
        RedisTopology::Standalone
    })
}

fn parse_ask_secrets(stored: Option<String>) -> Vec<SecretKind> {
    stored
        .unwrap_or_default()
        .split(',')
        .filter_map(|key| SecretKind::from_key(key.trim()))
        .collect()
}

#[derive(Debug)]
pub struct LegacyConnectionCredentials {
    pub connection_id: i64,
    pub password: Option<String>,
    pub ssh_password: Option<String>,
    pub ssh_private_key_password: Option<String>,
}

impl AppDatabase {
    pub async fn save_connection(&self, conn: &ConnectionData) -> Result<i64, sqlx::Error> {
        let now = chrono::Utc::now().timestamp();
        let pool = self.pool();
        let conn = conn.clone();
        self.run(async move {
            let db_type_str = conn.db_type.as_str();
            if let Some(id) = conn.id {
                // Update existing connection
                sqlx::query(
                    r#"
                    UPDATE connections
                    SET name = ?, db_type = ?, host = ?, port = ?, database_name = ?,
                        username = ?, database_path = ?, last_used_at = ?,
                        is_active = ?, environment_type = ?,
                        ssh_host = ?, ssh_port = ?, ssh_user = ?,
                        ssh_private_key_path = ?,
                        ssl_mode = ?, ssl_key_path = ?, ssl_cert_path = ?, ssl_ca_cert_path = ?,
                        trust_server_certificate = ?, read_only = ?,
                        only_configured_database = ?, idle_timeout_minutes = ?, ask_secrets = ?, ssh_jump_hosts = ?,
                        open_default_schema = ?, client_name = ?, redis_topology = ?
                    WHERE id = ?
                    "#,
                )
                .bind(&conn.name)
                .bind(db_type_str)
                .bind(&conn.host)
                .bind(conn.port)
                .bind(&conn.database_name)
                .bind(&conn.username)
                .bind(&conn.database_path)
                .bind(now)
                .bind(conn.is_active.map(|b| if b { 1 } else { 0 }))
                .bind(conn.environment_type.to_i32())
                .bind(&conn.ssh_host)
                .bind(conn.ssh_port)
                .bind(&conn.ssh_user)
                .bind(&conn.ssh_private_key_path)
                .bind(&conn.ssl_mode)
                .bind(&conn.ssl_key_path)
                .bind(&conn.ssl_cert_path)
                .bind(&conn.ssl_ca_cert_path)
                .bind(if conn.trust_server_certificate { 1 } else { 0 })
                .bind(if conn.read_only { 1 } else { 0 })
                .bind(if conn.only_configured_database { 1 } else { 0 })
                .bind(conn.idle_timeout_minutes.map(i64::from))
                .bind(ask_secrets_column(&conn.ask_secrets))
                .bind(&conn.ssh_jump_hosts)
                .bind(if conn.open_default_schema { 1 } else { 0 })
                .bind(&conn.client_name)
                .bind(redis_topology_column(&conn.redis_topology))
                .bind(id)
                .execute(&pool)
                .await?;
                Ok(id)
            } else {
                // Insert new connection
                let result = sqlx::query(
                    r#"
                    INSERT INTO connections (name, db_type, host, port, database_name, username, database_path, last_used_at, created_at, is_active, environment_type, ssh_host, ssh_port, ssh_user, ssh_private_key_path, ssl_mode, ssl_key_path, ssl_cert_path, ssl_ca_cert_path, trust_server_certificate, read_only, only_configured_database, idle_timeout_minutes, ask_secrets, ssh_jump_hosts, open_default_schema, client_name, redis_topology)
                    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                    "#,
                )
                .bind(&conn.name)
                .bind(db_type_str)
                .bind(&conn.host)
                .bind(conn.port)
                .bind(&conn.database_name)
                .bind(&conn.username)
                .bind(&conn.database_path)
                .bind(now)
                .bind(now)
                .bind(conn.is_active.map(|b| if b { 1 } else { 0 }))
                .bind(conn.environment_type.to_i32())
                .bind(&conn.ssh_host)
                .bind(conn.ssh_port)
                .bind(&conn.ssh_user)
                .bind(&conn.ssh_private_key_path)
                .bind(&conn.ssl_mode)
                .bind(&conn.ssl_key_path)
                .bind(&conn.ssl_cert_path)
                .bind(&conn.ssl_ca_cert_path)
                .bind(if conn.trust_server_certificate { 1 } else { 0 })
                .bind(if conn.read_only { 1 } else { 0 })
                .bind(if conn.only_configured_database { 1 } else { 0 })
                .bind(conn.idle_timeout_minutes.map(i64::from))
                .bind(ask_secrets_column(&conn.ask_secrets))
                .bind(&conn.ssh_jump_hosts)
                .bind(if conn.open_default_schema { 1 } else { 0 })
                .bind(&conn.client_name)
                .bind(redis_topology_column(&conn.redis_topology))
                .execute(&pool)
                .await?;

                Ok(result.last_insert_rowid())
            }
        })
        .await
    }

    /// Load all connections from the database
    pub async fn load_connections(&self) -> Result<Vec<ConnectionData>, sqlx::Error> {
        let pool = self.pool();
        let mut connections = self
            .run(async move {
            let rows = sqlx::query(
                r#"
                SELECT id, name, db_type, host, port, database_name, username, database_path, last_used_at, is_active, environment_type, ssh_host, ssh_port, ssh_user, ssh_private_key_path, ssl_mode, ssl_key_path, ssl_cert_path, ssl_ca_cert_path, trust_server_certificate, read_only, only_configured_database, idle_timeout_minutes, ask_secrets, ssh_jump_hosts, open_default_schema, client_name, redis_topology
                FROM connections
                ORDER BY name
                "#,
            )
            .fetch_all(&pool)
            .await?;

            let connections: Vec<ConnectionData> = rows
                .iter()
                .map(|row| {
                    let db_type_str: String = row.get("db_type");
                    let db_type = DatabaseType::from_db_type_str(&db_type_str)
                        .unwrap_or(DatabaseType::PostgreSQL);

                    ConnectionData {
                        id: Some(row.get("id")),
                        name: row.get("name"),
                        db_type,
                        host: row.get("host"),
                        port: row.get("port"),
                        database_name: row.get("database_name"),
                        username: row.get("username"),
                        password: None,
                        database_path: row.get("database_path"),
                        last_used_at: row.get("last_used_at"),
                        is_active: row.get::<Option<i32>, _>("is_active").map(|i| i == 1),
                        environment_type: EnvironmentType::from_i32(
                            row.get::<i64, _>("environment_type") as i32,
                        ),
                        ssh_host: row.get("ssh_host"),
                        ssh_port: row.get("ssh_port"),
                        ssh_user: row.get("ssh_user"),
                        ssh_password: None,
                        ssh_private_key_path: row.get("ssh_private_key_path"),
                        ssh_private_key_password: None,
                        ssh_jump_hosts: row.get("ssh_jump_hosts"),
                        ssl_mode: row.get("ssl_mode"),
                        ssl_key_path: row.get("ssl_key_path"),
                        ssl_cert_path: row.get("ssl_cert_path"),
                        ssl_ca_cert_path: row.get("ssl_ca_cert_path"),
                        trust_server_certificate: row
                            .get::<i64, _>("trust_server_certificate")
                            != 0,
                        read_only: row.get::<i64, _>("read_only") != 0,
                        only_configured_database: row
                            .get::<i64, _>("only_configured_database")
                            != 0,
                        idle_timeout_minutes: row
                            .get::<Option<i64>, _>("idle_timeout_minutes")
                            .and_then(|minutes| u32::try_from(minutes).ok()),
                        ask_secrets: parse_ask_secrets(row.get("ask_secrets")),
                        open_default_schema: row.get::<i64, _>("open_default_schema") != 0,
                        client_name: row.get::<Option<String>, _>("client_name"),
                        redis_topology: parse_redis_topology(row.get("redis_topology")),
                    }
                })
                .collect();

            Ok(connections)
        })
        .await?;

        let legacy_credentials = self.load_legacy_connection_credentials().await?;
        for credentials in legacy_credentials {
            if let Some(connection) = connections
                .iter_mut()
                .find(|connection| connection.id == Some(credentials.connection_id))
            {
                connection.password = credentials.password;
                connection.ssh_password = credentials.ssh_password;
                connection.ssh_private_key_password = credentials.ssh_private_key_password;
            }
        }
        Ok(connections)
    }

    /// Delete a connection by ID
    pub async fn delete_connection(&self, connection_id: i64) -> Result<(), sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            sqlx::query("DELETE FROM connections WHERE id = ?")
                .bind(connection_id)
                .execute(&pool)
                .await?;
            Ok(())
        })
        .await
    }

    pub async fn load_legacy_connection_credentials(
        &self,
    ) -> Result<Vec<LegacyConnectionCredentials>, sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            let columns = sqlx::query("PRAGMA table_info(connections)")
                .fetch_all(&pool)
                .await?
                .into_iter()
                .map(|row| row.get::<String, _>("name"))
                .collect::<std::collections::HashSet<_>>();

            let legacy_columns = ["password", "ssh_password", "ssh_private_key_password"];
            if !legacy_columns
                .iter()
                .any(|column| columns.contains(*column))
            {
                return Ok(Vec::new());
            }

            let select_column = |column: &str| {
                if columns.contains(column) {
                    column.to_string()
                } else {
                    format!("NULL AS {column}")
                }
            };
            let query = format!(
                "SELECT id, {}, {}, {} FROM connections",
                select_column("password"),
                select_column("ssh_password"),
                select_column("ssh_private_key_password")
            );
            let rows = sqlx::query(sqlx::AssertSqlSafe(query.as_str()))
                .fetch_all(&pool)
                .await?;
            Ok(rows
                .into_iter()
                .map(|row| LegacyConnectionCredentials {
                    connection_id: row.get("id"),
                    password: row.get("password"),
                    ssh_password: row.get("ssh_password"),
                    ssh_private_key_password: row.get("ssh_private_key_password"),
                })
                .collect())
        })
        .await
    }

    pub async fn drop_legacy_connection_credential_columns(&self) -> Result<(), sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            let columns = sqlx::query("PRAGMA table_info(connections)")
                .fetch_all(&pool)
                .await?
                .into_iter()
                .map(|row| row.get::<String, _>("name"))
                .collect::<std::collections::HashSet<_>>();
            let mut transaction = pool.begin().await?;
            sqlx::query("PRAGMA secure_delete = ON")
                .execute(&mut *transaction)
                .await?;
            for column in ["password", "ssh_password", "ssh_private_key_password"] {
                if columns.contains(column) {
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "ALTER TABLE connections DROP COLUMN {column}"
                    )))
                    .execute(&mut *transaction)
                    .await?;
                }
            }
            transaction.commit().await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_save_and_load_postgres_with_ssh_and_ssl_disabled() {
        test_save_and_load_postgres_with_ssh_and_ssl_disabled_inner().await;
    }

    async fn test_save_and_load_postgres_with_ssh_and_ssl_disabled_inner() {
        let db = AppDatabase::new_in_memory(tokio::runtime::Handle::current())
            .await
            .expect("Failed to create in-memory database");

        let mut connection = ConnectionData::new_postgres(
            "Test PG SSH".to_string(),
            "db.example.com".to_string(),
            5432,
            "mydb".to_string(),
            "admin".to_string(),
            "secret123".to_string(),
        )
        .with_ssh(
            "bastion.example.com".to_string(),
            22,
            "ssh_user".to_string(),
            Some("ssh_pass".to_string()),
            Some("/home/user/.ssh/id_rsa".to_string()),
            Some("key_pass".to_string()),
        );
        connection.ssl_mode = Some("disabled".to_string());
        connection.environment_type = EnvironmentType::PROD;
        connection.idle_timeout_minutes = Some(15);
        connection.client_name = Some("reports".to_string());
        connection.redis_topology = RedisTopology::Sentinel {
            service_name: "main".to_string(),
            nodes: vec!["sentinel-2:26379".to_string()],
        };

        let saved_id = db
            .save_connection(&connection)
            .await
            .expect("Failed to save connection");
        assert!(saved_id > 0);

        let loaded = db
            .load_connections()
            .await
            .expect("Failed to load connections");
        assert_eq!(loaded.len(), 1);

        let loaded = &loaded[0];
        assert_eq!(loaded.id, Some(saved_id));
        assert_eq!(loaded.name, "Test PG SSH");
        assert_eq!(loaded.db_type, DatabaseType::PostgreSQL);
        assert_eq!(loaded.host.as_deref(), Some("db.example.com"));
        assert_eq!(loaded.port, Some(5432));
        assert_eq!(loaded.database_name.as_deref(), Some("mydb"));
        assert_eq!(loaded.username.as_deref(), Some("admin"));
        assert_eq!(loaded.password, None);
        assert_eq!(loaded.environment_type, EnvironmentType::PROD);
        assert_eq!(loaded.idle_timeout_minutes, Some(15));
        assert_eq!(loaded.client_name.as_deref(), Some("reports"));
        assert_eq!(loaded.redis_topology, connection.redis_topology);

        // SSH fields
        assert_eq!(loaded.ssh_host.as_deref(), Some("bastion.example.com"));
        assert_eq!(loaded.ssh_port, Some(22));
        assert_eq!(loaded.ssh_user.as_deref(), Some("ssh_user"));
        assert_eq!(loaded.ssh_password, None);
        assert_eq!(
            loaded.ssh_private_key_path.as_deref(),
            Some("/home/user/.ssh/id_rsa")
        );
        assert_eq!(loaded.ssh_private_key_password, None);

        // SSL fields
        assert_eq!(loaded.ssl_mode.as_deref(), Some("disabled"));
        assert_eq!(loaded.ssl_key_path, None);
        assert_eq!(loaded.ssl_cert_path, None);
        assert_eq!(loaded.ssl_ca_cert_path, None);
    }

    #[tokio::test]
    async fn ask_secrets_round_trip_into_the_connection_config() {
        let database = AppDatabase::new_in_memory(tokio::runtime::Handle::current())
            .await
            .expect("Failed to create in-memory database");
        let mut connection = ConnectionData::new_postgres(
            "pg".to_string(),
            "localhost".to_string(),
            5432,
            "app".to_string(),
            "postgres".to_string(),
            String::new(),
        );
        connection.ask_secrets = vec![SecretKind::Password, SecretKind::SshPrivateKeyPassword];
        let id = database
            .save_connection(&connection)
            .await
            .expect("Failed to save connection");

        let loaded = database.load_connections().await.expect("load");
        assert_eq!(loaded[0].ask_secrets, connection.ask_secrets);
        let config = loaded[0].to_connection_config().expect("config");
        assert!(config.asks_for(SecretKind::Password));
        assert!(!config.asks_for(SecretKind::SshPassword));

        let mut cleared = loaded[0].clone();
        cleared.id = Some(id);
        cleared.ask_secrets.clear();
        database.save_connection(&cleared).await.expect("update");
        let loaded = database.load_connections().await.expect("load");
        assert!(loaded[0].ask_secrets.is_empty());
    }

    #[tokio::test]
    async fn mssql_trust_server_certificate_round_trips() {
        let database = AppDatabase::new_in_memory(tokio::runtime::Handle::current())
            .await
            .expect("Failed to create in-memory database");
        let mut connection = ConnectionData::new_mssql(
            "SQL Server".to_string(),
            "localhost".to_string(),
            1433,
            "master".to_string(),
            "sa".to_string(),
            "password".to_string(),
        );
        connection.trust_server_certificate = true;

        database
            .save_connection(&connection)
            .await
            .expect("Failed to save connection");
        let loaded = database
            .load_connections()
            .await
            .expect("Failed to load connections");

        assert_eq!(loaded.len(), 1);
        assert!(
            loaded
                .first()
                .is_some_and(|connection| connection.trust_server_certificate)
        );
    }

    #[tokio::test]
    async fn ssh_jump_hosts_round_trip() {
        let database = AppDatabase::new_in_memory(tokio::runtime::Handle::current())
            .await
            .expect("Failed to create in-memory database");
        let mut connection = ConnectionData::new_postgres(
            "pg".to_string(),
            "db.internal".to_string(),
            5432,
            "app".to_string(),
            "postgres".to_string(),
            String::new(),
        )
        .with_ssh("prod".to_string(), 22, String::new(), None, None, None);
        connection.ssh_jump_hosts = Some("alice@bastion:2222".to_string());
        database.save_connection(&connection).await.expect("save");

        let loaded = database.load_connections().await.expect("load");
        assert_eq!(
            loaded[0].ssh_jump_hosts.as_deref(),
            Some("alice@bastion:2222")
        );
        let config = loaded[0].to_connection_config().expect("config");
        let tunnel = config
            .ssh_tunnel_config("db.internal", 5432, 40000)
            .expect("tunnel config");
        assert_eq!(tunnel.jump_hosts.as_deref(), Some("alice@bastion:2222"));
        // An empty SSH user is resolved from ~/.ssh/config when connecting.
        assert_eq!(tunnel.ssh_user, "");
    }

    #[tokio::test]
    async fn legacy_credentials_can_be_read_before_columns_are_dropped() {
        let database = AppDatabase::new_in_memory(tokio::runtime::Handle::current())
            .await
            .expect("Failed to create in-memory database");
        let connection = ConnectionData::new_postgres(
            "Postgres".to_string(),
            "localhost".to_string(),
            5432,
            "postgres".to_string(),
            "user".to_string(),
            "database password".to_string(),
        );
        let connection_id = database
            .save_connection(&connection)
            .await
            .expect("Failed to save connection");
        let pool = database.pool();
        database
            .run(async move {
                sqlx::query("ALTER TABLE connections ADD COLUMN password TEXT")
                    .execute(&pool)
                    .await?;
                sqlx::query("ALTER TABLE connections ADD COLUMN ssh_password TEXT")
                    .execute(&pool)
                    .await?;
                sqlx::query(
                    "ALTER TABLE connections ADD COLUMN ssh_private_key_password TEXT",
                )
                .execute(&pool)
                .await?;
                sqlx::query(
                    "UPDATE connections SET password = ?, ssh_password = ?, ssh_private_key_password = ? WHERE id = ?",
                )
                .bind("database password")
                .bind("ssh password")
                .bind("key password")
                .bind(connection_id)
                .execute(&pool)
                .await?;
                Ok(())
            })
            .await
            .expect("Failed to create legacy columns");

        let legacy = database
            .load_legacy_connection_credentials()
            .await
            .expect("Failed to read legacy credentials");
        let credentials = legacy.first().expect("legacy credential row");
        assert_eq!(credentials.password.as_deref(), Some("database password"));
        assert_eq!(credentials.ssh_password.as_deref(), Some("ssh password"));
        assert_eq!(
            credentials.ssh_private_key_password.as_deref(),
            Some("key password")
        );

        database
            .drop_legacy_connection_credential_columns()
            .await
            .expect("Failed to drop legacy columns");
        let columns = sqlx::query("PRAGMA table_info(connections)")
            .fetch_all(&database.pool())
            .await
            .expect("Failed to inspect connection columns")
            .into_iter()
            .map(|row| row.get::<String, _>("name"))
            .collect::<std::collections::HashSet<_>>();
        assert!(!columns.contains("password"));
        assert!(!columns.contains("ssh_password"));
        assert!(!columns.contains("ssh_private_key_password"));
    }

    #[test]
    fn connection_debug_output_redacts_credentials() {
        let connection = ConnectionData::new_postgres(
            "Postgres".to_string(),
            "localhost".to_string(),
            5432,
            "postgres".to_string(),
            "user".to_string(),
            "database-secret".to_string(),
        )
        .with_ssh(
            "bastion".to_string(),
            22,
            "ssh-user".to_string(),
            Some("ssh-secret".to_string()),
            None,
            Some("key-secret".to_string()),
        );

        let debug = format!("{connection:?}");
        assert!(!debug.contains("database-secret"));
        assert!(!debug.contains("ssh-secret"));
        assert!(!debug.contains("key-secret"));
        assert!(debug.contains("[REDACTED]"));
    }
}
