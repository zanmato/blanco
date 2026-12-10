use sqlx::sqlite::SqlitePool;
use std::path::PathBuf;

/// Schema version stored in SQLite's `PRAGMA user_version`. Bump it and append
/// a step to [`MIGRATIONS`] for every schema change.
pub const SCHEMA_VERSION: i64 = 18;

/// The complete schema for a fresh database, at [`SCHEMA_VERSION`]. Keep it in
/// sync with the migrations: a database created from this must be identical
/// to one migrated step by step.
const BASELINE: &[&str] = &[
    WINDOWS_TABLE,
    r#"
    CREATE TABLE connections (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL UNIQUE,
        db_type TEXT NOT NULL,
        host TEXT,
        port INTEGER,
        database_name TEXT,
        username TEXT,
        database_path TEXT,
        last_used_at INTEGER,
        created_at INTEGER NOT NULL,
        is_active INTEGER DEFAULT 1,
        ssh_host TEXT,
        ssh_port INTEGER,
        ssh_user TEXT,
        ssh_private_key_path TEXT,
        environment_type INTEGER NOT NULL DEFAULT 1,
        ssl_mode TEXT,
        ssl_key_path TEXT,
        ssl_cert_path TEXT,
        ssl_ca_cert_path TEXT,
        trust_server_certificate INTEGER NOT NULL DEFAULT 0,
        read_only INTEGER NOT NULL DEFAULT 0,
        only_configured_database INTEGER NOT NULL DEFAULT 0,
        idle_timeout_minutes INTEGER,
        ask_secrets TEXT,
        ssh_jump_hosts TEXT,
        open_default_schema INTEGER NOT NULL DEFAULT 1,
        client_name TEXT,
        redis_topology TEXT
    )
    "#,
    r#"
    CREATE TABLE query_tabs (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        title TEXT NOT NULL,
        content TEXT NOT NULL,
        position INTEGER NOT NULL,
        connection_id INTEGER,
        connection_type TEXT,
        database_name TEXT NOT NULL DEFAULT 'default',
        schema_name TEXT,
        tab_kind TEXT NOT NULL DEFAULT 'query',
        last_run_at INTEGER,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        file_path TEXT,
        window_id INTEGER REFERENCES windows(id) ON DELETE CASCADE,
        result_view TEXT,
        FOREIGN KEY (connection_id) REFERENCES connections(id) ON DELETE SET NULL
    )
    "#,
    r#"
    CREATE TABLE query_history (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        query_text TEXT NOT NULL,
        executed_at INTEGER NOT NULL,
        duration_ms INTEGER,
        rows_affected INTEGER,
        row_count INTEGER,
        success INTEGER NOT NULL,
        error_message TEXT,
        connection_id INTEGER,
        connection_name TEXT,
        database_name TEXT,
        execution_us INTEGER,
        fetch_us INTEGER
    )
    "#,
    "CREATE INDEX idx_query_history_executed_at ON query_history (executed_at DESC)",
    r#"
    CREATE TABLE snippets (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        content TEXT NOT NULL,
        kind TEXT NOT NULL DEFAULT 'query',
        parent_id INTEGER,
        is_group INTEGER NOT NULL DEFAULT 0,
        position INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        trigger_word TEXT,
        trigger_database_types TEXT,
        FOREIGN KEY (parent_id) REFERENCES snippets(id) ON DELETE CASCADE
    )
    "#,
    r#"
    CREATE TABLE environment_tags (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL UNIQUE,
        color TEXT NOT NULL,
        confirm_writes INTEGER NOT NULL DEFAULT 0
    )
    "#,
    r#"
    CREATE TABLE settings (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL,
        is_secret INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    )
    "#,
    VIRTUAL_FOREIGN_KEYS_TABLE,
    DASHBOARDS_TABLE,
    DASHBOARD_PANELS_TABLE,
    WINDOW_DASHBOARDS_TABLE,
    INDEXED_OBJECTS_TABLE,
    INDEXED_CONNECTIONS_TABLE,
    MCP_ACCESS_KEYS_TABLE,
    MCP_ACCESS_KEY_CONNECTIONS_TABLE,
];

/// The dashboards a window has open as tabs, after its query tabs.
const WINDOW_DASHBOARDS_TABLE: &str = r#"
    CREATE TABLE window_dashboards (
        window_id INTEGER NOT NULL REFERENCES windows(id) ON DELETE CASCADE,
        dashboard_id INTEGER NOT NULL REFERENCES dashboards(id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        active INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (window_id, dashboard_id)
    )
    "#;

/// Dashboards of panels, each panel a query on a connection of its own. A
/// panel whose connection is deleted stays, without one.
const DASHBOARDS_TABLE: &str = r#"
    CREATE TABLE dashboards (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        default_connection_id INTEGER REFERENCES connections(id) ON DELETE SET NULL,
        refresh_seconds INTEGER,
        time_range TEXT NOT NULL DEFAULT '7d',
        variables TEXT NOT NULL DEFAULT '[]',
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    )
    "#;

const DASHBOARD_PANELS_TABLE: &str = r#"
    CREATE TABLE dashboard_panels (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        dashboard_id INTEGER NOT NULL REFERENCES dashboards(id) ON DELETE CASCADE,
        title TEXT NOT NULL,
        connection_id INTEGER REFERENCES connections(id) ON DELETE SET NULL,
        database_name TEXT NOT NULL,
        schema_name TEXT,
        query TEXT NOT NULL,
        view TEXT NOT NULL,
        position INTEGER NOT NULL,
        width INTEGER NOT NULL,
        height INTEGER NOT NULL,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    )
    "#;

/// Foreign keys declared in Blanco only. Column lists are JSON arrays, and a
/// table without a schema stores an empty one so the unique key holds.
const VIRTUAL_FOREIGN_KEYS_TABLE: &str = r#"
    CREATE TABLE virtual_foreign_keys (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        connection_id INTEGER NOT NULL REFERENCES connections(id) ON DELETE CASCADE,
        database_name TEXT NOT NULL,
        schema_name TEXT NOT NULL DEFAULT '',
        table_name TEXT NOT NULL,
        name TEXT NOT NULL,
        columns TEXT NOT NULL,
        referenced_schema TEXT NOT NULL DEFAULT '',
        referenced_table TEXT NOT NULL,
        referenced_columns TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        UNIQUE (connection_id, database_name, schema_name, table_name, name)
    )
    "#;

/// The tables and views of a connection's databases, as Blanco last listed
/// them, for searching by name without asking the server. A table without a
/// schema stores an empty one so the key holds.
const INDEXED_OBJECTS_TABLE: &str = r#"
    CREATE TABLE indexed_objects (
        connection_id INTEGER NOT NULL REFERENCES connections(id) ON DELETE CASCADE,
        database_name TEXT NOT NULL,
        schema_name TEXT NOT NULL DEFAULT '',
        name TEXT NOT NULL,
        kind TEXT NOT NULL,
        seen_at INTEGER NOT NULL,
        PRIMARY KEY (connection_id, database_name, schema_name, name)
    )
    "#;

/// When every database of a connection was last listed into
/// `indexed_objects`.
const INDEXED_CONNECTIONS_TABLE: &str = r#"
    CREATE TABLE indexed_connections (
        connection_id INTEGER PRIMARY KEY REFERENCES connections(id) ON DELETE CASCADE,
        indexed_at INTEGER NOT NULL
    )
    "#;

/// The keys agents present to Blanco's MCP server. Only a hash of a key is
/// kept. The built in terminal key has none, since every terminal is given a
/// key of its own that lives only in memory.
const MCP_ACCESS_KEYS_TABLE: &str = r#"
    CREATE TABLE mcp_access_keys (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        built_in INTEGER NOT NULL DEFAULT 0,
        token_hash TEXT UNIQUE,
        token_hint TEXT,
        all_connections INTEGER NOT NULL DEFAULT 1,
        ask_for_more INTEGER NOT NULL DEFAULT 0,
        writes TEXT NOT NULL DEFAULT 'ask',
        tabs TEXT NOT NULL DEFAULT 'all',
        created_at INTEGER NOT NULL,
        last_used_at INTEGER,
        revoked_at INTEGER
    )
    "#;

/// The connections a key with `all_connections` off reaches.
const MCP_ACCESS_KEY_CONNECTIONS_TABLE: &str = r#"
    CREATE TABLE mcp_access_key_connections (
        key_id INTEGER NOT NULL REFERENCES mcp_access_keys(id) ON DELETE CASCADE,
        connection_id INTEGER NOT NULL REFERENCES connections(id) ON DELETE CASCADE,
        PRIMARY KEY (key_id, connection_id)
    )
    "#;

const WINDOWS_TABLE: &str = r#"
    CREATE TABLE windows (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        x REAL,
        y REAL,
        width REAL,
        height REAL,
        maximized INTEGER NOT NULL DEFAULT 0,
        display_uuid TEXT,
        active_tab_id INTEGER,
        last_active_at INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    )
    "#;

/// Migration steps. `MIGRATIONS[n]` upgrades a database from version `n` to
/// `n + 1`. Step 0 brings the unversioned, pre-`user_version` layout (which
/// accumulated columns through `ADD COLUMN IF MISSING` calls) up to the
/// baseline; its column list must stay in sync with [`BASELINE`].
type Migration = fn(&SqlitePool) -> futures::future::BoxFuture<'_, Result<(), sqlx::Error>>;

const MIGRATIONS: &[Migration] = &[
    |pool| Box::pin(migrate_unversioned_to_v1(pool)),
    |pool| Box::pin(migrate_v1_to_v2(pool)),
    |pool| Box::pin(migrate_v2_to_v3(pool)),
    |pool| Box::pin(migrate_v3_to_v4(pool)),
    |pool| Box::pin(migrate_v4_to_v5(pool)),
    |pool| Box::pin(migrate_v5_to_v6(pool)),
    |pool| Box::pin(migrate_v6_to_v7(pool)),
    |pool| Box::pin(migrate_v7_to_v8(pool)),
    |pool| Box::pin(migrate_v8_to_v9(pool)),
    |pool| Box::pin(migrate_v9_to_v10(pool)),
    |pool| Box::pin(migrate_v10_to_v11(pool)),
    |pool| Box::pin(migrate_v11_to_v12(pool)),
    |pool| Box::pin(migrate_v12_to_v13(pool)),
    |pool| Box::pin(migrate_v13_to_v14(pool)),
    |pool| Box::pin(migrate_v14_to_v15(pool)),
    |pool| Box::pin(migrate_v15_to_v16(pool)),
    |pool| Box::pin(migrate_v16_to_v17(pool)),
    |pool| Box::pin(migrate_v17_to_v18(pool)),
];

/// Columns that may be missing from an unversioned database, per table, in the
/// form accepted by `ALTER TABLE ... ADD COLUMN`.
const UNVERSIONED_COLUMNS: &[(&str, &[&str])] = &[
    (
        "connections",
        &[
            "ssh_host TEXT",
            "ssh_port INTEGER",
            "ssh_user TEXT",
            "ssh_private_key_path TEXT",
            "environment_type INTEGER NOT NULL DEFAULT 1",
            "ssl_mode TEXT",
            "ssl_key_path TEXT",
            "ssl_cert_path TEXT",
            "ssl_ca_cert_path TEXT",
            "trust_server_certificate INTEGER NOT NULL DEFAULT 0",
            "read_only INTEGER NOT NULL DEFAULT 0",
        ],
    ),
    (
        "query_tabs",
        &[
            "connection_id INTEGER",
            "connection_type TEXT",
            "database_name TEXT NOT NULL DEFAULT 'default'",
            "schema_name TEXT",
            "tab_kind TEXT NOT NULL DEFAULT 'query'",
            "last_run_at INTEGER",
        ],
    ),
    (
        "query_history",
        &[
            "connection_id INTEGER",
            "connection_name TEXT",
            "database_name TEXT",
        ],
    ),
    ("snippets", &["kind TEXT NOT NULL DEFAULT 'query'"]),
];

async fn migrate_unversioned_to_v1(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    for (table, columns) in UNVERSIONED_COLUMNS {
        let existing = existing_columns(pool, table).await?;
        for column in *columns {
            let name = column.split_whitespace().next().unwrap_or_default();
            if !existing.iter().any(|existing| existing == name) {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "ALTER TABLE {table} ADD COLUMN {column}"
                )))
                .execute(pool)
                .await?;
            }
        }
    }
    Ok(())
}

async fn migrate_v1_to_v2(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "ALTER TABLE connections ADD COLUMN only_configured_database INTEGER NOT NULL DEFAULT 0",
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn migrate_v2_to_v3(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("ALTER TABLE connections ADD COLUMN idle_timeout_minutes INTEGER")
        .execute(pool)
        .await?;
    Ok(())
}

async fn migrate_v3_to_v4(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("ALTER TABLE query_tabs ADD COLUMN file_path TEXT")
        .execute(pool)
        .await?;
    Ok(())
}

async fn migrate_v4_to_v5(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("ALTER TABLE connections ADD COLUMN ask_secrets TEXT")
        .execute(pool)
        .await?;
    Ok(())
}

async fn migrate_v5_to_v6(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("ALTER TABLE snippets ADD COLUMN trigger_word TEXT")
        .execute(pool)
        .await?;
    Ok(())
}

async fn migrate_v6_to_v7(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("ALTER TABLE connections ADD COLUMN ssh_jump_hosts TEXT")
        .execute(pool)
        .await?;
    Ok(())
}

async fn migrate_v7_to_v8(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE environment_tags (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, color TEXT NOT NULL, confirm_writes INTEGER NOT NULL DEFAULT 0)",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// The single window's geometry and active tab move from the `window.*` and
/// `session.active_tab` settings into a `windows` row that owns every tab.
async fn migrate_v8_to_v9(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut transaction = pool.begin().await?;
    sqlx::query(WINDOWS_TABLE)
        .execute(&mut *transaction)
        .await?;
    sqlx::query(
        "ALTER TABLE query_tabs ADD COLUMN window_id INTEGER REFERENCES windows(id) ON DELETE CASCADE",
    )
    .execute(&mut *transaction)
    .await?;
    let now = chrono::Utc::now().timestamp();
    let window_id = sqlx::query(
        r#"
        INSERT INTO windows (x, y, width, height, maximized, active_tab_id, created_at, updated_at)
        VALUES (
            (SELECT CAST(value AS REAL) FROM settings WHERE key = 'window.x'),
            (SELECT CAST(value AS REAL) FROM settings WHERE key = 'window.y'),
            (SELECT CAST(value AS REAL) FROM settings WHERE key = 'window.width'),
            (SELECT CAST(value AS REAL) FROM settings WHERE key = 'window.height'),
            COALESCE((SELECT value = 'true' FROM settings WHERE key = 'window.maximized'), 0),
            (SELECT CAST(value AS INTEGER) FROM settings WHERE key = 'session.active_tab'),
            ?, ?
        )
        "#,
    )
    .bind(now)
    .bind(now)
    .execute(&mut *transaction)
    .await?
    .last_insert_rowid();
    sqlx::query("UPDATE query_tabs SET window_id = ?")
        .bind(window_id)
        .execute(&mut *transaction)
        .await?;
    sqlx::query(
        "DELETE FROM settings WHERE key IN ('window.x', 'window.y', 'window.width', 'window.height', 'window.maximized', 'session.active_tab')",
    )
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await
}

/// History keeps the server's execution time and the time spent fetching rows
/// apart, in microseconds since most statements finish in under a
/// millisecond. `duration_ms` stays the whole run as the user waited for it.
async fn migrate_v9_to_v10(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut transaction = pool.begin().await?;
    sqlx::query("ALTER TABLE query_history ADD COLUMN execution_us INTEGER")
        .execute(&mut *transaction)
        .await?;
    sqlx::query("ALTER TABLE query_history ADD COLUMN fetch_us INTEGER")
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await
}

async fn migrate_v10_to_v11(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "ALTER TABLE connections ADD COLUMN open_default_schema INTEGER NOT NULL DEFAULT 1",
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn migrate_v11_to_v12(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(VIRTUAL_FOREIGN_KEYS_TABLE)
        .execute(pool)
        .await?;
    Ok(())
}

async fn migrate_v12_to_v13(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("ALTER TABLE connections ADD COLUMN client_name TEXT")
        .execute(pool)
        .await?;
    Ok(())
}

async fn migrate_v13_to_v14(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut transaction = pool.begin().await?;
    sqlx::query(DASHBOARDS_TABLE)
        .execute(&mut *transaction)
        .await?;
    sqlx::query(DASHBOARD_PANELS_TABLE)
        .execute(&mut *transaction)
        .await?;
    sqlx::query(WINDOW_DASHBOARDS_TABLE)
        .execute(&mut *transaction)
        .await?;
    sqlx::query("ALTER TABLE query_tabs ADD COLUMN result_view TEXT")
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await
}

async fn migrate_v14_to_v15(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("ALTER TABLE connections ADD COLUMN redis_topology TEXT")
        .execute(pool)
        .await?;
    Ok(())
}

async fn migrate_v15_to_v16(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut transaction = pool.begin().await?;
    sqlx::query(INDEXED_OBJECTS_TABLE)
        .execute(&mut *transaction)
        .await?;
    sqlx::query(INDEXED_CONNECTIONS_TABLE)
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await
}

async fn migrate_v16_to_v17(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("ALTER TABLE snippets ADD COLUMN trigger_database_types TEXT")
        .execute(pool)
        .await?;
    Ok(())
}

async fn migrate_v17_to_v18(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut transaction = pool.begin().await?;
    sqlx::query(MCP_ACCESS_KEYS_TABLE)
        .execute(&mut *transaction)
        .await?;
    sqlx::query(MCP_ACCESS_KEY_CONNECTIONS_TABLE)
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await
}

async fn existing_columns(pool: &SqlitePool, table: &str) -> Result<Vec<String>, sqlx::Error> {
    use sqlx::Row as _;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!("PRAGMA table_info({table})")))
        .fetch_all(pool)
        .await?;
    Ok(rows
        .iter()
        .map(|row| row.get::<String, _>("name"))
        .collect())
}

async fn user_version(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    use sqlx::Row as _;
    let row = sqlx::query("PRAGMA user_version").fetch_one(pool).await?;
    row.try_get::<i64, _>(0)
}

async fn set_user_version(pool: &SqlitePool, version: i64) -> Result<(), sqlx::Error> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "PRAGMA user_version = {version}"
    )))
    .execute(pool)
    .await?;
    Ok(())
}

async fn has_tables(pool: &SqlitePool) -> Result<bool, sqlx::Error> {
    use sqlx::Row as _;
    let row = sqlx::query(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'connections'",
    )
    .fetch_one(pool)
    .await?;
    Ok(row.try_get::<i64, _>(0)? > 0)
}

/// Create or upgrade the application schema. A fresh database gets the
/// baseline directly; an existing one is walked through [`MIGRATIONS`] from
/// its recorded version. Refuses to open a database written by a newer build.
pub async fn init_schema(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let version = user_version(pool).await?;
    if version > SCHEMA_VERSION {
        return Err(sqlx::Error::Configuration(
            format!(
                "app database is at schema version {version}, newer than this build supports ({SCHEMA_VERSION})"
            )
            .into(),
        ));
    }

    if version == 0 && !has_tables(pool).await? {
        for statement in BASELINE {
            sqlx::query(*statement).execute(pool).await?;
        }
        set_user_version(pool, SCHEMA_VERSION).await?;
        return Ok(());
    }

    for (index, migration) in MIGRATIONS.iter().enumerate() {
        let from = index as i64;
        if from < version {
            continue;
        }
        migration(pool).await?;
        set_user_version(pool, from + 1).await?;
        tracing::info!("Migrated app database schema to version {}", from + 1);
    }
    Ok(())
}

/// Get the path to the application database file
pub fn app_db_path() -> PathBuf {
    let mut path = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
    path.push("blanco");
    if let Err(error) = std::fs::create_dir_all(&path) {
        tracing::error!(
            "Failed to create app data directory {}: {error}",
            path.display()
        );
    }
    path.push("blanco.db");
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Row as _;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn pool() -> SqlitePool {
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory pool")
    }

    async fn columns(pool: &SqlitePool, table: &str) -> Vec<String> {
        let mut columns = existing_columns(pool, table).await.expect("table info");
        columns.sort();
        columns
    }

    #[tokio::test]
    async fn fresh_database_gets_baseline_and_version() {
        let pool = pool().await;
        init_schema(&pool).await.expect("init");
        assert_eq!(user_version(&pool).await.expect("version"), SCHEMA_VERSION);
        init_schema(&pool).await.expect("second init is a no-op");
    }

    #[tokio::test]
    async fn unversioned_database_is_migrated_to_the_baseline_shape() {
        let pool = pool().await;
        // The oldest layout: tables exist with only their original columns.
        for statement in [
            "CREATE TABLE connections (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE, db_type TEXT NOT NULL, host TEXT, port INTEGER, database_name TEXT, username TEXT, database_path TEXT, last_used_at INTEGER, created_at INTEGER NOT NULL, is_active INTEGER DEFAULT 1)",
            "CREATE TABLE query_tabs (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL, content TEXT NOT NULL, position INTEGER NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL)",
            "CREATE TABLE query_history (id INTEGER PRIMARY KEY AUTOINCREMENT, query_text TEXT NOT NULL, executed_at INTEGER NOT NULL, duration_ms INTEGER, rows_affected INTEGER, row_count INTEGER, success INTEGER NOT NULL, error_message TEXT)",
            "CREATE TABLE snippets (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, content TEXT NOT NULL, parent_id INTEGER, is_group INTEGER NOT NULL DEFAULT 0, position INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL)",
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL, is_secret INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL)",
            "INSERT INTO connections (name, db_type, created_at) VALUES ('old', 'SQLite', 0)",
        ] {
            sqlx::query(statement)
                .execute(&pool)
                .await
                .expect("legacy ddl");
        }

        init_schema(&pool).await.expect("migrate");
        assert_eq!(user_version(&pool).await.expect("version"), SCHEMA_VERSION);

        let fresh = self::pool().await;
        init_schema(&fresh).await.expect("fresh init");
        for table in [
            "windows",
            "connections",
            "query_tabs",
            "query_history",
            "snippets",
            "settings",
            "environment_tags",
            "dashboards",
            "dashboard_panels",
            "window_dashboards",
            "indexed_objects",
            "indexed_connections",
        ] {
            assert_eq!(
                columns(&pool, table).await,
                columns(&fresh, table).await,
                "{table} columns differ between migrated and fresh databases"
            );
        }

        let row = sqlx::query(
            "SELECT read_only, only_configured_database FROM connections WHERE name = 'old'",
        )
        .fetch_one(&pool)
        .await
        .expect("migrated row");
        assert_eq!(row.get::<i64, _>(0), 0);
        assert_eq!(row.get::<i64, _>(1), 0);
    }

    #[tokio::test]
    async fn single_window_settings_become_a_window_owning_every_tab() {
        let pool = pool().await;
        for statement in [
            "CREATE TABLE connections (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE, db_type TEXT NOT NULL, host TEXT, port INTEGER, database_name TEXT, username TEXT, database_path TEXT, last_used_at INTEGER, created_at INTEGER NOT NULL, is_active INTEGER DEFAULT 1)",
            "CREATE TABLE query_tabs (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL, content TEXT NOT NULL, position INTEGER NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL)",
            "CREATE TABLE query_history (id INTEGER PRIMARY KEY AUTOINCREMENT, query_text TEXT NOT NULL, executed_at INTEGER NOT NULL, duration_ms INTEGER, rows_affected INTEGER, row_count INTEGER, success INTEGER NOT NULL, error_message TEXT)",
            "CREATE TABLE snippets (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, content TEXT NOT NULL, parent_id INTEGER, is_group INTEGER NOT NULL DEFAULT 0, position INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL)",
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL, is_secret INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL)",
            "INSERT INTO query_tabs (title, content, position, created_at, updated_at) VALUES ('a', '', 0, 0, 0), ('b', '', 1, 0, 0)",
            "INSERT INTO settings (key, value, created_at, updated_at) VALUES ('window.x', '12.5', 0, 0), ('window.y', '40', 0, 0), ('window.width', '1600', 0, 0), ('window.height', '1000', 0, 0), ('window.maximized', 'true', 0, 0), ('session.active_tab', '2', 0, 0), ('general.check_for_updates', 'true', 0, 0)",
        ] {
            sqlx::query(statement)
                .execute(&pool)
                .await
                .expect("legacy ddl");
        }

        init_schema(&pool).await.expect("migrate");

        let window =
            sqlx::query("SELECT id, x, y, width, height, maximized, active_tab_id FROM windows")
                .fetch_one(&pool)
                .await
                .expect("one window");
        assert_eq!(window.get::<f64, _>(1), 12.5);
        assert_eq!(window.get::<f64, _>(2), 40.0);
        assert_eq!(window.get::<f64, _>(3), 1600.0);
        assert_eq!(window.get::<f64, _>(4), 1000.0);
        assert_eq!(window.get::<i64, _>(5), 1);
        assert_eq!(window.get::<i64, _>(6), 2);

        let owners: Vec<Option<i64>> = sqlx::query("SELECT window_id FROM query_tabs")
            .fetch_all(&pool)
            .await
            .expect("tabs")
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(owners, vec![Some(window.get::<i64, _>(0)); 2]);

        let keys: Vec<String> = sqlx::query("SELECT key FROM settings")
            .fetch_all(&pool)
            .await
            .expect("settings")
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(keys, vec!["general.check_for_updates".to_string()]);
    }

    #[tokio::test]
    async fn newer_database_is_refused() {
        let pool = pool().await;
        set_user_version(&pool, SCHEMA_VERSION + 1)
            .await
            .expect("stamp");
        assert!(init_schema(&pool).await.is_err());
    }
}
