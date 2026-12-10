//! The keys agents present to Blanco's MCP server and what each one reaches.
//! A key is stored as a hash, so a lost database gives nobody a working key.

use sqlx::Row;

use crate::AppDatabase;

/// What a key may do with statements that modify data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessKeyWrites {
    ReadOnly,
    /// Every write waits for the user to accept it.
    Ask,
    /// Writes run without asking, except where Blanco always asks.
    Allowed,
}

impl AccessKeyWrites {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Ask => "ask",
            Self::Allowed => "allowed",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "read_only" => Self::ReadOnly,
            "allowed" => Self::Allowed,
            _ => Self::Ask,
        }
    }
}

/// Which of the user's tabs a key sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessKeyTabs {
    All,
    /// Tabs on the connections the key reaches.
    OwnConnections,
    None,
}

impl AccessKeyTabs {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::OwnConnections => "own_connections",
            Self::None => "none",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "own_connections" => Self::OwnConnections,
            "none" => Self::None,
            _ => Self::All,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpAccessKey {
    /// The row id, 0 for a key not saved yet.
    pub id: i64,
    pub name: String,
    /// The terminal key, which every Blanco terminal gets a copy of.
    pub built_in: bool,
    /// Hex SHA-256 of the key, `None` for the terminal key.
    pub token_hash: Option<String>,
    /// The key's last characters, to tell keys apart in the list.
    pub token_hint: Option<String>,
    pub all_connections: bool,
    /// The connections the key reaches when `all_connections` is off.
    pub connection_ids: Vec<i64>,
    /// Ask the user when an agent wants a connection the key does not reach.
    pub ask_for_more: bool,
    pub writes: AccessKeyWrites,
    pub tabs: AccessKeyTabs,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

impl McpAccessKey {
    pub fn is_revoked(&self) -> bool {
        self.revoked_at.is_some()
    }
}

impl AppDatabase {
    /// Every access key, the terminal key first, then by creation.
    pub async fn load_mcp_access_keys(&self) -> Result<Vec<McpAccessKey>, sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            let rows = sqlx::query(
                "SELECT id, name, built_in, token_hash, token_hint, all_connections, ask_for_more,
                        writes, tabs, created_at, last_used_at, revoked_at
                 FROM mcp_access_keys
                 ORDER BY built_in DESC, created_at, id",
            )
            .fetch_all(&pool)
            .await?;
            let connections = sqlx::query(
                "SELECT key_id, connection_id FROM mcp_access_key_connections ORDER BY connection_id",
            )
            .fetch_all(&pool)
            .await?;
            Ok(rows
                .into_iter()
                .map(|row| {
                    let id: i64 = row.get(0);
                    McpAccessKey {
                        id,
                        name: row.get(1),
                        built_in: row.get(2),
                        token_hash: row.get(3),
                        token_hint: row.get(4),
                        all_connections: row.get(5),
                        connection_ids: connections
                            .iter()
                            .filter(|connection| connection.get::<i64, _>(0) == id)
                            .map(|connection| connection.get(1))
                            .collect(),
                        ask_for_more: row.get(6),
                        writes: AccessKeyWrites::parse(&row.get::<String, _>(7)),
                        tabs: AccessKeyTabs::parse(&row.get::<String, _>(8)),
                        created_at: row.get(9),
                        last_used_at: row.get(10),
                        revoked_at: row.get(11),
                    }
                })
                .collect())
        })
        .await
    }

    /// Save a key, new when its id is 0, and return its id. An existing key
    /// keeps its hash, creation time and use: only its name and what it
    /// reaches change.
    pub async fn save_mcp_access_key(&self, key: &McpAccessKey) -> Result<i64, sqlx::Error> {
        let pool = self.pool();
        let key = key.clone();
        self.run(async move {
            let mut transaction = pool.begin().await?;
            let id = if key.id == 0 {
                sqlx::query(
                    "INSERT INTO mcp_access_keys
                     (name, built_in, token_hash, token_hint, all_connections, ask_for_more,
                      writes, tabs, created_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&key.name)
                .bind(key.built_in)
                .bind(&key.token_hash)
                .bind(&key.token_hint)
                .bind(key.all_connections)
                .bind(key.ask_for_more)
                .bind(key.writes.as_str())
                .bind(key.tabs.as_str())
                .bind(key.created_at)
                .execute(&mut *transaction)
                .await?
                .last_insert_rowid()
            } else {
                sqlx::query(
                    "UPDATE mcp_access_keys
                     SET name = ?, all_connections = ?, ask_for_more = ?, writes = ?, tabs = ?
                     WHERE id = ?",
                )
                .bind(&key.name)
                .bind(key.all_connections)
                .bind(key.ask_for_more)
                .bind(key.writes.as_str())
                .bind(key.tabs.as_str())
                .bind(key.id)
                .execute(&mut *transaction)
                .await?;
                sqlx::query("DELETE FROM mcp_access_key_connections WHERE key_id = ?")
                    .bind(key.id)
                    .execute(&mut *transaction)
                    .await?;
                key.id
            };
            // A connection deleted since the key was read is left out rather
            // than failing the save.
            for connection_id in &key.connection_ids {
                sqlx::query(
                    "INSERT OR IGNORE INTO mcp_access_key_connections (key_id, connection_id)
                     SELECT ?, id FROM connections WHERE id = ?",
                )
                .bind(id)
                .bind(connection_id)
                .execute(&mut *transaction)
                .await?;
            }
            transaction.commit().await?;
            Ok(id)
        })
        .await
    }

    /// Stop a key from working. It stays listed, so the user sees what it was.
    pub async fn revoke_mcp_access_key(&self, id: i64, at: i64) -> Result<(), sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            sqlx::query(
                "UPDATE mcp_access_keys SET revoked_at = ? WHERE id = ? AND built_in = 0 AND revoked_at IS NULL",
            )
            .bind(at)
            .bind(id)
            .execute(&pool)
            .await?;
            Ok(())
        })
        .await
    }

    /// Delete a key. The terminal key cannot be deleted.
    pub async fn delete_mcp_access_key(&self, id: i64) -> Result<(), sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            sqlx::query("DELETE FROM mcp_access_keys WHERE id = ? AND built_in = 0")
                .bind(id)
                .execute(&pool)
                .await?;
            Ok(())
        })
        .await
    }

    pub async fn touch_mcp_access_key(&self, id: i64, at: i64) -> Result<(), sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            sqlx::query("UPDATE mcp_access_keys SET last_used_at = ? WHERE id = ?")
                .bind(at)
                .bind(id)
                .execute(&pool)
                .await?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn database() -> AppDatabase {
        AppDatabase::new_in_memory(tokio::runtime::Handle::current())
            .await
            .expect("in-memory database")
    }

    async fn add_connection(database: &AppDatabase, name: &str) -> i64 {
        let pool = database.pool();
        sqlx::query("INSERT INTO connections (name, db_type, created_at) VALUES (?, 'sqlite', 0)")
            .bind(name)
            .execute(&pool)
            .await
            .expect("insert connection")
            .last_insert_rowid()
    }

    fn key(name: &str, connection_ids: Vec<i64>) -> McpAccessKey {
        McpAccessKey {
            id: 0,
            name: name.to_string(),
            built_in: false,
            token_hash: Some(format!("hash-of-{name}")),
            token_hint: Some("abcd".to_string()),
            all_connections: connection_ids.is_empty(),
            connection_ids,
            ask_for_more: true,
            writes: AccessKeyWrites::ReadOnly,
            tabs: AccessKeyTabs::OwnConnections,
            created_at: 100,
            last_used_at: None,
            revoked_at: None,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn keys_round_trip_and_lose_deleted_connections() {
        let database = database().await;
        let shop = add_connection(&database, "shop").await;
        let analytics = add_connection(&database, "analytics").await;

        let id = database
            .save_mcp_access_key(&key("laptop", vec![shop, analytics]))
            .await
            .expect("save");
        let mut terminal = key("Terminal", Vec::new());
        terminal.built_in = true;
        terminal.token_hash = None;
        terminal.created_at = 200;
        database
            .save_mcp_access_key(&terminal)
            .await
            .expect("save terminal");

        let keys = database.load_mcp_access_keys().await.expect("load");
        assert_eq!(keys.len(), 2);
        assert!(keys[0].built_in, "the terminal key comes first");
        assert_eq!(keys[1].id, id);
        assert_eq!(keys[1].connection_ids, [shop, analytics]);
        assert_eq!(keys[1].writes, AccessKeyWrites::ReadOnly);
        assert_eq!(keys[1].tabs, AccessKeyTabs::OwnConnections);
        assert_eq!(keys[1].token_hash.as_deref(), Some("hash-of-laptop"));

        sqlx::query("DELETE FROM connections WHERE id = ?")
            .bind(shop)
            .execute(&database.pool())
            .await
            .expect("delete connection");
        let keys = database.load_mcp_access_keys().await.expect("load");
        assert_eq!(keys[1].connection_ids, [analytics]);

        let mut edited = keys[1].clone();
        edited.name = "work laptop".to_string();
        edited.writes = AccessKeyWrites::Allowed;
        edited.connection_ids = vec![analytics, shop];
        edited.token_hash = Some("ignored".to_string());
        database.save_mcp_access_key(&edited).await.expect("edit");
        database.touch_mcp_access_key(id, 300).await.expect("touch");
        let keys = database.load_mcp_access_keys().await.expect("load");
        assert_eq!(keys[1].name, "work laptop");
        assert_eq!(keys[1].writes, AccessKeyWrites::Allowed);
        assert_eq!(keys[1].connection_ids, [analytics]);
        assert_eq!(keys[1].token_hash.as_deref(), Some("hash-of-laptop"));
        assert_eq!(keys[1].last_used_at, Some(300));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_terminal_key_is_never_revoked_or_deleted() {
        let database = database().await;
        let mut terminal = key("Terminal", Vec::new());
        terminal.built_in = true;
        let terminal_id = database.save_mcp_access_key(&terminal).await.expect("save");
        let other_id = database
            .save_mcp_access_key(&key("other", Vec::new()))
            .await
            .expect("save");

        for id in [terminal_id, other_id] {
            database
                .revoke_mcp_access_key(id, 50)
                .await
                .expect("revoke");
        }
        let keys = database.load_mcp_access_keys().await.expect("load");
        assert_eq!(keys[0].revoked_at, None);
        assert_eq!(keys[1].revoked_at, Some(50));

        for id in [terminal_id, other_id] {
            database.delete_mcp_access_key(id).await.expect("delete");
        }
        let keys = database.load_mcp_access_keys().await.expect("load");
        assert_eq!(keys.len(), 1);
        assert!(keys[0].built_in);
    }
}
