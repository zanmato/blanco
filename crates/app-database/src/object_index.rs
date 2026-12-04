//! The tables and views of each connection's databases as Blanco last listed
//! them, which the command palette searches by name without asking the
//! servers. Listings replace what an earlier one stored, so a dropped table
//! goes the next time its schema is listed.

use std::collections::HashMap;

use blanco_core::EntityType;
use sqlx::Row;

use crate::AppDatabase;

/// Index writes come from tasks that run beside each other and beside the
/// app's own writes. A deferred transaction that reads before it writes gets
/// `SQLITE_BUSY` at once, without the busy timeout, when another write got
/// there first, so these take the write lock when they begin.
const WRITE_TRANSACTION: &str = "BEGIN IMMEDIATE";

/// One table or view of the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedObject {
    pub connection_id: i64,
    pub database_name: String,
    /// `None` on backends without schemas.
    pub schema_name: Option<String>,
    pub name: String,
    pub kind: EntityType,
    /// When it was listed, in seconds since the epoch.
    pub seen_at: i64,
}

/// The tables and views of one schema, as a listing found them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedSchema {
    pub schema_name: Option<String>,
    pub objects: Vec<(String, EntityType)>,
}

fn kind_text(kind: EntityType) -> &'static str {
    match kind {
        EntityType::Table => "table",
        EntityType::View => "view",
        EntityType::MaterializedView => "materialized_view",
    }
}

fn kind_from_text(text: &str) -> Result<EntityType, sqlx::Error> {
    match text {
        "table" => Ok(EntityType::Table),
        "view" => Ok(EntityType::View),
        "materialized_view" => Ok(EntityType::MaterializedView),
        other => Err(sqlx::Error::Decode(
            format!("unknown indexed object kind {other}").into(),
        )),
    }
}

async fn insert_schema(
    transaction: &mut sqlx::SqliteConnection,
    connection_id: i64,
    database_name: &str,
    schema: &IndexedSchema,
    seen_at: i64,
) -> Result<(), sqlx::Error> {
    let schema_name = schema.schema_name.as_deref().unwrap_or_default();
    for (name, kind) in &schema.objects {
        sqlx::query(
            "INSERT OR REPLACE INTO indexed_objects
             (connection_id, database_name, schema_name, name, kind, seen_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(connection_id)
        .bind(database_name)
        .bind(schema_name)
        .bind(name)
        .bind(kind_text(*kind))
        .bind(seen_at)
        .execute(&mut *transaction)
        .await?;
    }
    Ok(())
}

impl AppDatabase {
    /// Every indexed table and view.
    pub async fn load_indexed_objects(&self) -> Result<Vec<IndexedObject>, sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            let rows = sqlx::query(
                "SELECT connection_id, database_name, schema_name, name, kind, seen_at
                 FROM indexed_objects",
            )
            .fetch_all(&pool)
            .await?;
            rows.into_iter()
                .map(|row| {
                    let schema_name: String = row.get(2);
                    Ok(IndexedObject {
                        connection_id: row.get(0),
                        database_name: row.get(1),
                        schema_name: (!schema_name.is_empty()).then_some(schema_name),
                        name: row.get(3),
                        kind: kind_from_text(&row.get::<String, _>(4))?,
                        seen_at: row.get(5),
                    })
                })
                .collect()
        })
        .await
    }

    /// Store the tables and views of one schema in place of what the index
    /// held for it.
    pub async fn replace_indexed_schema(
        &self,
        connection_id: i64,
        database_name: &str,
        schema: IndexedSchema,
        seen_at: i64,
    ) -> Result<(), sqlx::Error> {
        let pool = self.pool();
        let database_name = database_name.to_string();
        self.run(async move {
            let mut transaction = pool.begin_with(WRITE_TRANSACTION).await?;
            sqlx::query(
                "DELETE FROM indexed_objects
                 WHERE connection_id = ? AND database_name = ? AND schema_name = ?",
            )
            .bind(connection_id)
            .bind(&database_name)
            .bind(schema.schema_name.as_deref().unwrap_or_default())
            .execute(&mut *transaction)
            .await?;
            insert_schema(
                &mut transaction,
                connection_id,
                &database_name,
                &schema,
                seen_at,
            )
            .await?;
            transaction.commit().await
        })
        .await
    }

    /// Store every schema of a database in place of what the index held for
    /// the database, so schemas that are gone go too.
    pub async fn replace_indexed_database(
        &self,
        connection_id: i64,
        database_name: &str,
        schemas: Vec<IndexedSchema>,
        seen_at: i64,
    ) -> Result<(), sqlx::Error> {
        let pool = self.pool();
        let database_name = database_name.to_string();
        self.run(async move {
            let mut transaction = pool.begin_with(WRITE_TRANSACTION).await?;
            sqlx::query(
                "DELETE FROM indexed_objects WHERE connection_id = ? AND database_name = ?",
            )
            .bind(connection_id)
            .bind(&database_name)
            .execute(&mut *transaction)
            .await?;
            for schema in &schemas {
                insert_schema(
                    &mut transaction,
                    connection_id,
                    &database_name,
                    schema,
                    seen_at,
                )
                .await?;
            }
            transaction.commit().await
        })
        .await
    }

    /// Finish indexing a whole connection: drop the databases it no longer
    /// has and remember when it was indexed.
    pub async fn finish_connection_index(
        &self,
        connection_id: i64,
        databases: Vec<String>,
        indexed_at: i64,
    ) -> Result<(), sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            let mut transaction = pool.begin_with(WRITE_TRANSACTION).await?;
            let stored: Vec<String> = sqlx::query_scalar(
                "SELECT DISTINCT database_name FROM indexed_objects WHERE connection_id = ?",
            )
            .bind(connection_id)
            .fetch_all(&mut *transaction)
            .await?;
            for database_name in stored {
                if databases.contains(&database_name) {
                    continue;
                }
                sqlx::query(
                    "DELETE FROM indexed_objects WHERE connection_id = ? AND database_name = ?",
                )
                .bind(connection_id)
                .bind(&database_name)
                .execute(&mut *transaction)
                .await?;
            }
            sqlx::query(
                "INSERT OR REPLACE INTO indexed_connections (connection_id, indexed_at)
                 VALUES (?, ?)",
            )
            .bind(connection_id)
            .bind(indexed_at)
            .execute(&mut *transaction)
            .await?;
            transaction.commit().await
        })
        .await
    }

    /// When each connection was last indexed whole, in seconds since the epoch.
    pub async fn load_connection_index_times(&self) -> Result<HashMap<i64, i64>, sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            let rows = sqlx::query("SELECT connection_id, indexed_at FROM indexed_connections")
                .fetch_all(&pool)
                .await?;
            Ok(rows
                .into_iter()
                .map(|row| (row.get(0), row.get(1)))
                .collect())
        })
        .await
    }

    /// Forget everything indexed for a connection, as when it now points at
    /// another server.
    pub async fn clear_connection_index(&self, connection_id: i64) -> Result<(), sqlx::Error> {
        let pool = self.pool();
        self.run(async move {
            let mut transaction = pool.begin_with(WRITE_TRANSACTION).await?;
            sqlx::query("DELETE FROM indexed_objects WHERE connection_id = ?")
                .bind(connection_id)
                .execute(&mut *transaction)
                .await?;
            sqlx::query("DELETE FROM indexed_connections WHERE connection_id = ?")
                .bind(connection_id)
                .execute(&mut *transaction)
                .await?;
            transaction.commit().await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ConnectionData;

    fn schema(name: Option<&str>, objects: &[(&str, EntityType)]) -> IndexedSchema {
        IndexedSchema {
            schema_name: name.map(str::to_string),
            objects: objects
                .iter()
                .map(|(name, kind)| (name.to_string(), *kind))
                .collect(),
        }
    }

    fn names(objects: &[IndexedObject]) -> Vec<String> {
        let mut names: Vec<String> = objects
            .iter()
            .map(|object| {
                format!(
                    "{}.{}.{}",
                    object.database_name,
                    object.schema_name.as_deref().unwrap_or("-"),
                    object.name
                )
            })
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn listings_replace_what_the_index_held_and_go_with_their_connection() {
        let db = AppDatabase::new_in_memory(tokio::runtime::Handle::current())
            .await
            .expect("in-memory database");
        let connection_id = db
            .save_connection(&ConnectionData::new_sqlite(
                "shop".into(),
                "/tmp/shop.db".into(),
            ))
            .await
            .expect("connection");

        db.replace_indexed_database(
            connection_id,
            "shop",
            vec![
                schema(
                    Some("public"),
                    &[
                        ("products", EntityType::Table),
                        ("product_reviews", EntityType::Table),
                    ],
                ),
                schema(Some("report"), &[("sales", EntityType::View)]),
            ],
            10,
        )
        .await
        .expect("index database");
        db.replace_indexed_database(
            connection_id,
            "archive",
            vec![schema(None, &[("orders", EntityType::Table)])],
            10,
        )
        .await
        .expect("index database");

        // A later listing of one schema replaces that schema only.
        db.replace_indexed_schema(
            connection_id,
            "shop",
            schema(Some("public"), &[("products", EntityType::Table)]),
            20,
        )
        .await
        .expect("index schema");
        let objects = db.load_indexed_objects().await.expect("load");
        assert_eq!(
            names(&objects),
            [
                "archive.-.orders",
                "shop.public.products",
                "shop.report.sales"
            ]
        );
        let sales = objects
            .iter()
            .find(|object| object.name == "sales")
            .expect("sales");
        assert_eq!(sales.kind, EntityType::View);
        assert_eq!(sales.seen_at, 10);

        // Finishing a whole index drops the databases it did not find.
        db.finish_connection_index(connection_id, vec!["shop".to_string()], 30)
            .await
            .expect("finish");
        assert_eq!(
            names(&db.load_indexed_objects().await.expect("load")),
            ["shop.public.products", "shop.report.sales"]
        );
        assert_eq!(
            db.load_connection_index_times().await.expect("times"),
            HashMap::from([(connection_id, 30)])
        );

        db.delete_connection(connection_id).await.expect("delete");
        assert!(db.load_indexed_objects().await.expect("load").is_empty());
        assert!(
            db.load_connection_index_times()
                .await
                .expect("times")
                .is_empty()
        );
    }
}
